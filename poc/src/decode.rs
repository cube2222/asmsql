//! Decoding kernels, one per bit width.

use crate::parquet::Reader;
use std::arch::aarch64::*;

/// Unpacks bit-packed values, 8 at a time, for widths up to 25 bits.
///
/// Each group of 4 values fits in one 16-byte load. A table lookup moves each value's bytes
/// into its own lane, then a shift and a mask isolate it.
struct Unpack<const W: usize>;

const fn shuffle(w: usize, first_bit: usize) -> [u8; 16] {
    let mut table = [0; 16];
    let mut i = 0;
    while i < 16 {
        table[i] = ((first_bit + i / 4 * w) / 8 + i % 4) as u8;
        i += 1;
    }
    table
}

const fn shifts(w: usize, first_bit: usize) -> [i32; 4] {
    let mut table = [0; 4];
    let mut i = 0;
    while i < 4 {
        table[i] = -(((first_bit + i * w) % 8) as i32);
        i += 1;
    }
    table
}

impl<const W: usize> Unpack<W> {
    const SHUFFLE: [[u8; 16]; 2] = [shuffle(W, 0), shuffle(W, W * 4 % 8)];
    const SHIFT: [[i32; 4]; 2] = [shifts(W, 0), shifts(W, W * 4 % 8)];

    #[inline(always)]
    unsafe fn eight(p: *const u8) -> [uint32x4_t; 2] {
        unsafe {
            let mask = vdupq_n_u32(((1u64 << W) - 1) as u32);
            let four = |p: *const u8, half: usize| {
                let bytes = vqtbl1q_u8(vld1q_u8(p), vld1q_u8(Self::SHUFFLE[half].as_ptr()));
                let lanes = vshlq_u32(vreinterpretq_u32_u8(bytes), vld1q_s32(Self::SHIFT[half].as_ptr()));
                vandq_u32(lanes, mask)
            };
            [four(p, 0), four(p.add(W * 4 / 8), 1)]
        }
    }
}

macro_rules! per_width {
    ($f:ident) => {
        [
            $f::<0>, $f::<1>, $f::<2>, $f::<3>, $f::<4>, $f::<5>, $f::<6>, $f::<7>, $f::<8>, $f::<9>,
            $f::<10>, $f::<11>, $f::<12>, $f::<13>, $f::<14>, $f::<15>, $f::<16>, $f::<17>, $f::<18>,
            $f::<19>, $f::<20>, $f::<21>, $f::<22>, $f::<23>, $f::<24>, $f::<25>,
        ]
    };
}

// ---- Dictionary codes ----

/// Walks a run-length / bit-packed hybrid stream. `packed` gets the data and value count.
fn for_each_run(data: &[u8], width: usize, rows: usize, mut rle: impl FnMut(u32, usize), mut packed: impl FnMut(&[u8], usize)) {
    let (mut r, mut left) = (Reader::new(data), rows);
    while left > 0 {
        let header = r.varint() as usize;
        if header & 1 == 0 {
            let n = (header >> 1).min(left);
            let value = r.bytes(width.div_ceil(8)).iter().rev().fold(0, |v, b| v << 8 | *b as u32);
            rle(value, n);
            left -= n;
        } else {
            let n = ((header >> 1) * 8).min(left);
            // A final group may be cut short, but the page padding keeps it readable.
            let len = ((header >> 1) * width).min(r.data.len() - r.pos);
            packed(r.bytes(len), n);
            left -= n;
        }
    }
}

unsafe fn sum_lookup<const W: usize>(mut p: *const u8, n: usize, table: *const u8) -> usize {
    unsafe {
        let (mut sum, mut codes) = (0, [0u32; 8]);
        for group in 0..n.div_ceil(8) {
            let [lo, hi] = Unpack::<W>::eight(p);
            vst1q_u32(codes.as_mut_ptr(), lo);
            vst1q_u32(codes.as_mut_ptr().add(4), hi);
            for &c in &codes[..(n - group * 8).min(8)] {
                sum += *table.add(c as usize) as usize;
            }
            p = p.add(W);
        }
        sum
    }
}

unsafe fn histogram<const W: usize>(mut p: *const u8, n: usize, counts: *mut u32) {
    unsafe {
        let mut codes = [0u32; 8];
        for group in 0..n.div_ceil(8) {
            let [lo, hi] = Unpack::<W>::eight(p);
            vst1q_u32(codes.as_mut_ptr(), lo);
            vst1q_u32(codes.as_mut_ptr().add(4), hi);
            for &c in &codes[..(n - group * 8).min(8)] {
                *counts.add(c as usize) += 1;
            }
            p = p.add(W);
        }
    }
}

/// Sums `table[code]` over a dictionary-encoded page. With a 0/1 table, this counts matches.
pub fn dictionary_sum(values: &[u8], rows: usize, table: &[u8]) -> usize {
    const KERNELS: [unsafe fn(*const u8, usize, *const u8) -> usize; 26] = per_width!(sum_lookup);
    let width = values[0] as usize;
    let (mut rle, mut packed) = (0, 0);
    for_each_run(
        &values[1..],
        width,
        rows,
        |code, n| rle += table[code as usize] as usize * n,
        |data, n| packed += unsafe { KERNELS[width](data.as_ptr(), n, table.as_ptr()) },
    );
    rle + packed
}

/// Counts how often each code occurs in a dictionary-encoded page.
pub fn dictionary_histogram(values: &[u8], rows: usize, counts: &mut [u32]) {
    const KERNELS: [unsafe fn(*const u8, usize, *mut u32); 26] = per_width!(histogram);
    let width = values[0] as usize;
    let counts = counts.as_mut_ptr();
    for_each_run(
        &values[1..],
        width,
        rows,
        |code, n| unsafe { *counts.add(code as usize) += n as u32 },
        |data, n| unsafe { KERNELS[width](data.as_ptr(), n, counts) },
    );
}

// ---- Delta-packed integers ----

/// Streams a DELTA_BINARY_PACKED page. Values come out in multiples of 32.
pub struct Delta<'a, T: DeltaInt> {
    reader: Reader<'a>,
    miniblock_len: usize,
    miniblocks: usize,
    /// The next value to produce.
    current: T,
    min_delta: T,
    widths: &'a [u8],
    miniblock: usize,
    /// Rows left in the current miniblock, and where its next bits are.
    left: usize,
    bits: *const u8,
    width: usize,
}

pub trait DeltaInt: Copy + Default {
    /// Each writes `n` values starting with the given one, and returns the value after them.
    const KERNELS: [unsafe fn(*const u8, usize, Self, Self, *mut Self) -> Self; 26];
    fn from_i64(v: i64) -> Self;
}

impl DeltaInt for i32 {
    const KERNELS: [unsafe fn(*const u8, usize, i32, i32, *mut i32) -> i32; 26] = per_width!(delta_i32);
    fn from_i64(v: i64) -> i32 {
        v as i32
    }
}

impl DeltaInt for i64 {
    const KERNELS: [unsafe fn(*const u8, usize, i64, i64, *mut i64) -> i64; 26] = per_width!(delta_i64);
    fn from_i64(v: i64) -> i64 {
        v
    }
}

unsafe fn delta_i32<const W: usize>(mut p: *const u8, n: usize, first: i32, min: i32, mut out: *mut i32) -> i32 {
    unsafe {
        let (zero, min) = (vdupq_n_s32(0), vdupq_n_s32(min));
        let mut current = vdupq_n_s32(first);
        for _ in 0..n / 8 {
            for packed in Unpack::<W>::eight(p) {
                let d = vaddq_s32(vreinterpretq_s32_u32(packed), min);
                let d = vaddq_s32(d, vextq_s32::<3>(zero, d));
                let d = vaddq_s32(d, vextq_s32::<2>(zero, d));
                // Values are written before their delta is added, so shift the sums by one lane.
                vst1q_s32(out, vaddq_s32(current, vextq_s32::<3>(zero, d)));
                current = vaddq_s32(current, vdupq_laneq_s32::<3>(d));
                out = out.add(4);
            }
            p = p.add(W);
        }
        vgetq_lane_s32::<0>(current)
    }
}

unsafe fn delta_i64<const W: usize>(mut p: *const u8, n: usize, first: i64, min: i64, mut out: *mut i64) -> i64 {
    unsafe {
        let (zero, min) = (vdupq_n_s64(0), vdupq_n_s64(min));
        let mut current = vdupq_n_s64(first);
        for _ in 0..n / 8 {
            for packed in Unpack::<W>::eight(p) {
                for d in [vmovl_u32(vget_low_u32(packed)), vmovl_high_u32(packed)] {
                    let d = vaddq_s64(vreinterpretq_s64_u64(d), min);
                    let shifted = vextq_s64::<1>(zero, d);
                    vst1q_s64(out, vaddq_s64(current, shifted));
                    current = vaddq_s64(current, vdupq_laneq_s64::<1>(vaddq_s64(d, shifted)));
                    out = out.add(2);
                }
            }
            p = p.add(W);
        }
        vgetq_lane_s64::<0>(current)
    }
}

impl<'a, T: DeltaInt> Delta<'a, T> {
    pub fn new(values: &'a [u8]) -> Self {
        let mut reader = Reader::new(values);
        let block_len = reader.varint() as usize;
        let miniblocks = reader.varint() as usize;
        let _rows = reader.varint();
        let current = T::from_i64(reader.zigzag());
        Delta {
            miniblock_len: block_len / miniblocks,
            miniblocks,
            current,
            min_delta: T::default(),
            widths: &[],
            miniblock: miniblocks,
            left: 0,
            bits: std::ptr::null(),
            width: 0,
            reader,
        }
    }

    /// Fills `out[..n]`. `out` needs room for `n` rounded up to a multiple of 32.
    pub fn read(&mut self, out: &mut [T], n: usize) {
        assert!(out.len() >= n.next_multiple_of(32));
        let mut done = 0;
        while done < n {
            if self.left == 0 && !self.next_miniblock() {
                // The last value has no delta after it, so its miniblock may not exist.
                assert_eq!(done + 1, n);
                out[done] = self.current;
                return;
            }
            let take = (n - done).next_multiple_of(32).min(self.left);
            unsafe {
                self.current =
                    T::KERNELS[self.width](self.bits, take, self.current, self.min_delta, out.as_mut_ptr().add(done));
                self.bits = self.bits.add(take / 8 * self.width);
            }
            self.left -= take;
            done += take;
        }
    }

    fn next_miniblock(&mut self) -> bool {
        if self.miniblock == self.miniblocks {
            if self.reader.pos >= self.reader.data.len() {
                return false;
            }
            self.min_delta = T::from_i64(self.reader.zigzag());
            self.widths = self.reader.bytes(self.miniblocks);
            self.miniblock = 0;
        }
        if self.reader.pos >= self.reader.data.len() && self.widths[self.miniblock] != 0 {
            return false;
        }
        self.width = self.widths[self.miniblock] as usize;
        assert!(self.width <= 25, "delta width {} is not supported", self.width);
        self.bits = self.reader.data[self.reader.pos..].as_ptr();
        self.reader.pos += self.miniblock_len / 8 * self.width;
        self.left = self.miniblock_len;
        self.miniblock += 1;
        true
    }
}

unsafe fn visit_codes<const W: usize>(mut p: *const u8, n: usize, f: &mut dyn FnMut(u32)) {
    unsafe {
        let mut codes = [0u32; 8];
        for group in 0..n.div_ceil(8) {
            let [lo, hi] = Unpack::<W>::eight(p);
            vst1q_u32(codes.as_mut_ptr(), lo);
            vst1q_u32(codes.as_mut_ptr().add(4), hi);
            codes[..(n - group * 8).min(8)].iter().for_each(|&c| f(c));
            p = p.add(W);
        }
    }
}

/// Calls `f` for every code. Slow, only for loading data.
pub fn dictionary_codes(values: &[u8], rows: usize, f: impl FnMut(u32)) {
    const KERNELS: [unsafe fn(*const u8, usize, &mut dyn FnMut(u32)); 26] = per_width!(visit_codes);
    let width = values[0] as usize;
    let f = std::cell::RefCell::new(f);
    for_each_run(
        &values[1..],
        width,
        rows,
        |code, n| (0..n).for_each(|_| f.borrow_mut()(code)),
        |data, n| unsafe { KERNELS[width](data.as_ptr(), n, &mut *f.borrow_mut()) },
    );
}
