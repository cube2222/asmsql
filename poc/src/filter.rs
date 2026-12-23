//! Integer filter and aggregate, with a cheap and an expensive set of aggregates:
//!
//! ```sql
//! SELECT sum(v), count(*) FROM ints WHERE a < :limit                                       -- narrow
//! SELECT sum(v), sum(b::bigint * k), min(v), max(b), count(*) FROM ints WHERE a < :limit   -- wide
//! ```

use crate::{decode::Delta, par, parquet::{Encoding, Page, ParquetFile}};
use std::arch::aarch64::*;

const MORSEL: usize = 128 * 1024;
/// Row groups per morsel, so that pages of the same column can be decompressed together.
pub const ROW_GROUPS: usize = 3;

pub struct Ints {
    pub a: Vec<i32>,
    pub b: Vec<i32>,
    pub v: Vec<i64>,
    pub k: Vec<i32>,
}

pub enum Source {
    Memory(Ints),
    Parquet(ParquetFile),
}

#[derive(Clone, Copy, Debug)]
pub enum Plan {
    /// One loop. Computes on all rows and masks out the ones that fail. The step is in rows.
    Fused { step: usize },
    /// Two loops per batch: collect the indexes of surviving rows, then aggregate only those.
    Split,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aggregates {
    pub sum_v: i64,
    pub sum_bk: i64,
    pub min_v: i64,
    pub max_b: i32,
    pub count: i64,
}

impl Aggregates {
    const EMPTY: Self = Aggregates { sum_v: 0, sum_bk: 0, min_v: i64::MAX, max_b: i32::MIN, count: 0 };

    fn merge(self, o: Self) -> Self {
        Aggregates {
            sum_v: self.sum_v + o.sum_v,
            sum_bk: self.sum_bk + o.sum_bk,
            min_v: self.min_v.min(o.min_v),
            max_b: self.max_b.max(o.max_b),
            count: self.count + o.count,
        }
    }
}

/// Column pointers for one batch. Plain Parquet pages give unaligned ones.
#[derive(Clone, Copy)]
struct Batch {
    a: *const i32,
    b: *const i32,
    v: *const i64,
    k: *const i32,
}

impl Batch {
    unsafe fn skip(self, n: usize) -> Batch {
        unsafe { Batch { a: self.a.byte_add(n * 4), b: self.b.byte_add(n * 4), v: self.v.byte_add(n * 8), k: self.k.byte_add(n * 4) } }
    }
}

type Kernel = unsafe fn(Batch, usize, i32, &mut Aggregates);

fn kernel(plan: Plan, wide: bool) -> Kernel {
    match (plan, wide) {
        (Plan::Fused { step: 4 }, false) => fused::<1, false>,
        (Plan::Fused { step: 8 }, false) => fused::<2, false>,
        (Plan::Fused { step: 16 }, false) => fused::<4, false>,
        (Plan::Fused { step: 4 }, true) => fused::<1, true>,
        (Plan::Fused { step: 8 }, true) => fused::<2, true>,
        (Plan::Fused { step: 16 }, true) => fused::<4, true>,
        (Plan::Split, false) => split::<false>,
        (Plan::Split, true) => split::<true>,
        (Plan::Fused { step }, _) => panic!("no kernel for step {step}"),
    }
}

/// `G` groups of 4 rows per iteration.
unsafe fn fused<const G: usize, const WIDE: bool>(x: Batch, n: usize, limit: i32, out: &mut Aggregates) {
    unsafe {
        let limit_v = vdupq_n_s32(limit);
        let (max_i64, min_i32) = (vdupq_n_s64(i64::MAX), vdupq_n_s32(i32::MIN));
        let mut count = [vdupq_n_s32(0); G];
        let mut sum_v = [[vdupq_n_s64(0); 2]; G];
        let mut sum_bk = [[vdupq_n_s64(0); 2]; G];
        let mut min_v = [[max_i64; 2]; G];
        let mut max_b = [min_i32; G];

        let vector_rows = n / (4 * G) * (4 * G);
        for i in (0..vector_rows).step_by(4 * G) {
            for g in 0..G {
                let at = x.skip(i + 4 * g);
                let mask = vcltq_s32(vld1q_s32(at.a), limit_v);
                let mask_s = vreinterpretq_s32_u32(mask);
                count[g] = vsubq_s32(count[g], mask_s);
                let (b, k) = if WIDE { (vld1q_s32(at.b), vld1q_s32(at.k)) } else { (min_i32, min_i32) };
                if WIDE {
                    max_b[g] = vmaxq_s32(max_b[g], vbslq_s32(mask, b, min_i32));
                }
                let halves = [
                    (vmovl_s32(vget_low_s32(mask_s)), vmull_s32(vget_low_s32(b), vget_low_s32(k))),
                    (vmovl_high_s32(mask_s), vmull_high_s32(b, k)),
                ];
                for (h, (mask, product)) in halves.into_iter().enumerate() {
                    let v = vld1q_s64(at.v.byte_add(h * 16));
                    sum_v[g][h] = vaddq_s64(sum_v[g][h], vandq_s64(v, mask));
                    if WIDE {
                        sum_bk[g][h] = vaddq_s64(sum_bk[g][h], vandq_s64(product, mask));
                        let v = vbslq_s64(vreinterpretq_u64_s64(mask), v, max_i64);
                        min_v[g][h] = vbslq_s64(vcgtq_s64(min_v[g][h], v), v, min_v[g][h]);
                    }
                }
            }
        }

        for g in 0..G {
            out.count += vaddlvq_s32(count[g]);
            out.max_b = out.max_b.max(vmaxvq_s32(max_b[g]));
            for h in 0..2 {
                out.sum_v += vaddvq_s64(sum_v[g][h]);
                out.sum_bk += vaddvq_s64(sum_bk[g][h]);
                let m = min_v[g][h];
                out.min_v = out.min_v.min(vgetq_lane_s64::<0>(m)).min(vgetq_lane_s64::<1>(m));
            }
        }
        for i in vector_rows..n {
            if x.skip(i).a.read_unaligned() < limit {
                add_row::<WIDE>(x, i, out);
            }
        }
    }
}

#[inline(always)]
unsafe fn add_row<const WIDE: bool>(x: Batch, i: usize, out: &mut Aggregates) {
    unsafe {
        let at = x.skip(i);
        let v = at.v.read_unaligned();
        out.sum_v += v;
        out.count += 1;
        if WIDE {
            let b = at.b.read_unaligned();
            out.sum_bk += b as i64 * at.k.read_unaligned() as i64;
            out.min_v = out.min_v.min(v);
            out.max_b = out.max_b.max(b);
        }
    }
}

/// For each 8-bit mask, the positions of its set bits.
static SET_BITS: [[u16; 8]; 256] = {
    let mut table = [[0; 8]; 256];
    let mut mask = 0;
    while mask < 256 {
        let (mut bit, mut n) = (0, 0);
        while bit < 8 {
            if mask >> bit & 1 == 1 {
                table[mask][n] = bit;
                n += 1;
            }
            bit += 1;
        }
        mask += 1;
    }
    table
};

pub const MAX_BATCH: usize = 16 * 1024;

unsafe fn split<const WIDE: bool>(x: Batch, n: usize, limit: i32, out: &mut Aggregates) {
    unsafe {
        assert!(n <= MAX_BATCH);
        let mut selected = [const { std::mem::MaybeUninit::<u16>::uninit() }; MAX_BATCH + 8];
        let selected = selected.as_mut_ptr() as *mut u16;
        let mut found = 0;

        let limit_v = vdupq_n_s32(limit);
        let bits = vld1q_u16([1u16, 2, 4, 8, 16, 32, 64, 128].as_ptr());
        for i in (0..n / 8 * 8).step_by(8) {
            let a = x.skip(i).a;
            let lo = vcltq_s32(vld1q_s32(a), limit_v);
            let hi = vcltq_s32(vld1q_s32(a.byte_add(16)), limit_v);
            let mask = vaddvq_u16(vandq_u16(vuzp1q_u16(vreinterpretq_u16_u32(lo), vreinterpretq_u16_u32(hi)), bits));
            let positions = vld1q_u16(SET_BITS[mask as usize].as_ptr());
            vst1q_u16(selected.add(found), vaddq_u16(positions, vdupq_n_u16(i as u16)));
            found += mask.count_ones() as usize;
        }
        for i in n / 8 * 8..n {
            *selected.add(found) = i as u16;
            found += (x.skip(i).a.read_unaligned() < limit) as usize;
        }

        let mut sums = *out;
        for s in 0..found {
            add_row::<WIDE>(x, *selected.add(s) as usize, &mut sums);
        }
        *out = sums;
    }
}

pub fn run(source: &Source, limit: i32, wide: bool, plan: Plan, batch: usize, threads: usize) -> Aggregates {
    let kernel = kernel(plan, wide);
    let batch = if matches!(plan, Plan::Split) { batch.min(MAX_BATCH) } else { batch };
    let partial = match source {
        Source::Memory(ints) => par::run(threads, ints.a.len().div_ceil(MORSEL), |queue| {
            let mut out = Aggregates::EMPTY;
            while let Some(m) = queue.next() {
                let end = ((m + 1) * MORSEL).min(ints.a.len());
                for start in (m * MORSEL..end).step_by(batch) {
                    let n = batch.min(end - start);
                    let x = Batch { a: ints.a.as_ptr(), b: ints.b.as_ptr(), v: ints.v.as_ptr(), k: ints.k.as_ptr() };
                    unsafe { kernel(x.skip(start), n, limit, &mut out) };
                }
            }
            out
        }),
        Source::Parquet(file) => {
            let columns = ["a", "v", "b", "k"].map(|c| file.column(c));
            let columns = if wide { &columns[..] } else { &columns[..2] };
            par::run(threads, file.row_groups.len().div_ceil(ROW_GROUPS), |queue| {
                let mut out = Aggregates::EMPTY;
                let mut bufs = vec![];
                let mut decoded = Decoded::new(batch);
                while let Some(m) = queue.next() {
                    let row_groups = m * ROW_GROUPS..file.row_groups.len().min((m + 1) * ROW_GROUPS);
                    let count = row_groups.len();
                    // DuckDB writes one page per column chunk, so pages always line up here.
                    let pages: Vec<Page> = columns
                        .iter()
                        .flat_map(|&column| row_groups.clone().map(move |rg| file.pages(rg, column).next().unwrap()))
                        .collect();
                    let values = Page::values_of(&pages, &mut bufs);
                    for (i, rg) in row_groups.enumerate() {
                        let rows = file.row_groups[rg].rows;
                        let mut inputs: [&[u8]; 4] = [&[]; 4];
                        for (c, input) in inputs[..columns.len()].iter_mut().enumerate() {
                            assert_eq!(pages[c * count + i].rows, rows);
                            *input = values[c * count + i];
                        }
                        unsafe {
                            match pages[i].encoding {
                                Encoding::Plain => plain(inputs, rows, limit, batch, kernel, &mut out),
                                Encoding::Delta => decoded.run(inputs, rows, limit, wide, batch, kernel, &mut out),
                                Encoding::Dictionary => panic!("dictionary encoding is not supported here"),
                            }
                        }
                    }
                }
                out
            })
        }
    };
    partial.into_iter().fold(Aggregates::EMPTY, Aggregates::merge)
}

/// Plain pages are already arrays, so the kernel runs on the page itself.
unsafe fn plain([a, v, b, k]: [&[u8]; 4], rows: usize, limit: i32, batch: usize, kernel: Kernel, out: &mut Aggregates) {
    let x = Batch { a: a.as_ptr().cast(), b: b.as_ptr().cast(), v: v.as_ptr().cast(), k: k.as_ptr().cast() };
    for start in (0..rows).step_by(batch) {
        unsafe { kernel(x.skip(start), batch.min(rows - start), limit, out) };
    }
}

struct Decoded {
    a: Vec<i32>,
    b: Vec<i32>,
    v: Vec<i64>,
    k: Vec<i32>,
}

impl Decoded {
    fn new(batch: usize) -> Self {
        let n = batch.next_multiple_of(32);
        Decoded { a: vec![0; n], b: vec![0; n], v: vec![0; n], k: vec![0; n] }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn run(&mut self, [a, v, b, k]: [&[u8]; 4], rows: usize, limit: i32, wide: bool, batch: usize, kernel: Kernel, out: &mut Aggregates) {
        assert_eq!(batch % 32, 0);
        let (mut a, mut v) = (Delta::<i32>::new(a), Delta::<i64>::new(v));
        let mut bk = wide.then(|| (Delta::<i32>::new(b), Delta::<i32>::new(k)));
        for start in (0..rows).step_by(batch) {
            let n = batch.min(rows - start);
            a.read(&mut self.a, n);
            v.read(&mut self.v, n);
            if let Some((b, k)) = &mut bk {
                b.read(&mut self.b, n);
                k.read(&mut self.k, n);
            }
            let x = Batch { a: self.a.as_ptr(), b: self.b.as_ptr(), v: self.v.as_ptr(), k: self.k.as_ptr() };
            unsafe { kernel(x, n, limit, out) };
        }
    }
}

/// Reads whole columns into memory.
pub fn load(file: &ParquetFile) -> Ints {
    let mut bufs = vec![];
    let mut read = |name: &str| -> Vec<u8> {
        let column = file.column(name);
        let mut out = Vec::new();
        for rg in 0..file.row_groups.len() {
            for page in file.pages(rg, column) {
                assert_eq!(page.encoding, Encoding::Plain);
                out.extend_from_slice(Page::values_of(&[page], &mut bufs)[0]);
            }
        }
        out
    };
    let i32s = |bytes: Vec<u8>| bytes.as_chunks::<4>().0.iter().map(|b| i32::from_le_bytes(*b)).collect();
    Ints {
        a: i32s(read("a")),
        b: i32s(read("b")),
        k: i32s(read("k")),
        v: read("v").as_chunks::<8>().0.iter().map(|b| i64::from_le_bytes(*b)).collect(),
    }
}
