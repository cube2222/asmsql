//! Integer grouping, wrapped so the result is small:
//!
//! ```sql
//! SELECT count(*), max(s), min(s), sum(s * n)
//! FROM (SELECT k, sum(v) AS s, count(*) AS n FROM ints GROUP BY k)
//! ```

use crate::{decode::Delta, filter::ROW_GROUPS, par, parquet::{Encoding, Page, ParquetFile}};
use std::{arch::asm, sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed}};

const MORSEL: usize = 128 * 1024;
const BATCH: usize = 1024;

pub enum Source<'a> {
    Memory { keys: &'a [i32], values: &'a [i64] },
    /// Groups column `k` and sums column `v`.
    Parquet(&'a ParquetFile),
}

#[derive(Clone, Copy, Debug)]
pub enum Strategy {
    /// Split all rows by hash, then aggregate each partition in its own small table.
    Partition { bits: u32 },
    /// As in HyPer: aggregate into a small fixed-size table per thread, and flush it to the
    /// partitions whenever it's full. Then aggregate each partition.
    PreAggregate { bits: u32, slots: usize },
    /// Starts like `PreAggregate`. A thread whose first full table shows that few rows share a
    /// group sends its remaining rows straight to the partitions.
    Adaptive { bits: u32, slots: usize },
    /// One table for all threads, updated with atomics. The number of groups must be known.
    Shared { groups: usize },
}

#[derive(Clone, Copy, Debug)]
pub enum Probe {
    /// Hash, look up and update in one loop.
    Fused,
    /// Hash a batch, then look up and update it.
    Split,
    /// Like `Split`, but also prefetch each slot while hashing.
    SplitPrefetch,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Summary {
    pub groups: i64,
    pub max_sum: i64,
    pub min_sum: i64,
    pub sum_products: i128,
}

impl Summary {
    const EMPTY: Self = Summary { groups: 0, max_sum: i64::MIN, min_sum: i64::MAX, sum_products: 0 };

    fn add(&mut self, count: u32, sum: i64) {
        self.groups += 1;
        self.max_sum = self.max_sum.max(sum);
        self.min_sum = self.min_sum.min(sum);
        self.sum_products += sum as i128 * count as i128;
    }

    fn merge(self, o: Self) -> Self {
        Summary {
            groups: self.groups + o.groups,
            max_sum: self.max_sum.max(o.max_sum),
            min_sum: self.min_sum.min(o.min_sum),
            sum_products: self.sum_products + o.sum_products,
        }
    }
}

/// The low bits choose a slot, the high bits a partition.
#[inline(always)]
fn hash(k: i32) -> u64 {
    let h = (k as u32 as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h ^ h >> 32).wrapping_mul(0xD6E8_FEB8_6659_FD93)
}

/// Calls `update(row, slot)` for a batch of up to `BATCH` keys, in the way that `probe` says.
#[inline(always)]
fn probe_batch<S>(probe: Probe, keys: &[i32], slots: *const S, mask: usize, mut update: impl FnMut(usize, usize)) {
    if let Probe::Fused = probe {
        for (row, &k) in keys.iter().enumerate() {
            update(row, hash(k) as usize & mask);
        }
        return;
    }
    let mut index = [0u32; BATCH];
    for (&k, i) in keys.iter().zip(&mut index) {
        let slot = hash(k) as usize & mask;
        *i = slot as u32;
        if let Probe::SplitPrefetch = probe {
            unsafe { asm!("prfm pstl1keep, [{}]", in(reg) slots.add(slot), options(nostack, preserves_flags)) };
        }
    }
    for (row, &i) in index[..keys.len()].iter().enumerate() {
        update(row, i as usize);
    }
}

/// A group, or an empty slot if `count` is 0.
#[derive(Clone, Copy, Default)]
struct Group {
    key: i32,
    count: u32,
    sum: i64,
}

pub struct Table {
    slots: Vec<Group>,
    used: usize,
}

impl Table {
    /// Room for `groups` groups at a load of at most one half.
    pub fn new(groups: usize) -> Self {
        Table { slots: vec![Group::default(); (groups * 2).next_power_of_two().max(4 * BATCH)], used: 0 }
    }

    /// Keeps the current size, as the next partition probably needs about the same.
    fn clear(&mut self) {
        self.slots.fill(Group::default());
        self.used = 0;
    }

    /// Whether a batch of only new groups would still leave half of the slots empty.
    fn fits_batch(&self) -> bool {
        (self.used + BATCH) * 2 <= self.slots.len()
    }

    fn groups(&self) -> impl Iterator<Item = &Group> {
        self.slots.iter().filter(|g| g.count != 0)
    }

    #[cold]
    fn grow(&mut self) {
        let mut bigger = Table::new(self.slots.len());
        for &g in self.groups() {
            unsafe { bigger.add(hash(g.key) as usize & (bigger.slots.len() - 1), g) };
        }
        *self = bigger;
    }

    #[inline(always)]
    unsafe fn add(&mut self, mut i: usize, g: Group) {
        unsafe {
            loop {
                let slot = self.slots.get_unchecked_mut(i);
                if slot.count == 0 {
                    *slot = g;
                    self.used += 1;
                    return;
                }
                if slot.key == g.key {
                    slot.count += g.count;
                    slot.sum += g.sum;
                    return;
                }
                i = (i + 1) & (self.slots.len() - 1);
            }
        }
    }

    /// Adds a batch of rows. The caller makes sure that it fits.
    #[inline(always)]
    fn add_batch(&mut self, keys: &[i32], values: &[i64], probe: Probe) {
        let (slots, mask) = (self.slots.as_ptr(), self.slots.len() - 1);
        probe_batch(probe, keys, slots, mask, |row, slot| unsafe {
            self.add(slot, Group { key: *keys.get_unchecked(row), count: 1, sum: *values.get_unchecked(row) })
        });
    }

    /// Adds rows, growing if needed.
    pub fn add_rows(&mut self, keys: &[i32], values: &[i64], probe: Probe) {
        for (keys, values) in keys.chunks(BATCH).zip(values.chunks(BATCH)) {
            if !self.fits_batch() {
                self.grow();
            }
            self.add_batch(keys, values, probe);
        }
    }

    pub fn summary(&self) -> Summary {
        let mut out = Summary::EMPTY;
        self.groups().for_each(|g| out.add(g.count, g.sum));
        out
    }
}

/// What a thread does with its input rows. It gets them in batches of up to `BATCH`.
trait Consumer: Send {
    fn batch(&mut self, keys: &[i32], values: &[i64]);
    fn finish(&mut self) {}
}

/// Runs a consumer per thread over all input rows.
fn scan<C: Consumer>(source: &Source, threads: usize, consumer: impl Fn() -> C + Sync) -> Vec<C> {
    match source {
        Source::Memory { keys, values } => par::run(threads, keys.len().div_ceil(MORSEL), |queue| {
            let mut consumer = consumer();
            while let Some(m) = queue.next() {
                let range = m * MORSEL..((m + 1) * MORSEL).min(keys.len());
                for (k, v) in keys[range.clone()].chunks(BATCH).zip(values[range].chunks(BATCH)) {
                    consumer.batch(k, v);
                }
            }
            consumer.finish();
            consumer
        }),
        Source::Parquet(file) => {
            let columns = [file.column("k"), file.column("v")];
            par::run(threads, file.row_groups.len().div_ceil(ROW_GROUPS), |queue| {
                let mut consumer = consumer();
                let mut bufs = vec![];
                let (mut k_batch, mut v_batch) = ([0i32; BATCH], [0i64; BATCH]);
                while let Some(m) = queue.next() {
                    let row_groups = m * ROW_GROUPS..file.row_groups.len().min((m + 1) * ROW_GROUPS);
                    let pages: Vec<Page> =
                        columns.iter().flat_map(|&c| row_groups.clone().map(move |rg| file.pages(rg, c).next().unwrap())).collect();
                    let values = Page::values_of(&pages, &mut bufs);
                    for (i, rg) in row_groups.clone().enumerate() {
                        let rows = file.row_groups[rg].rows;
                        let (k, v) = (values[i], values[i + row_groups.len()]);
                        assert!(pages[i].rows == rows && pages[i + row_groups.len()].rows == rows);
                        let encoding = pages[i].encoding;
                        let mut delta = (encoding == Encoding::Delta).then(|| (Delta::<i32>::new(k), Delta::<i64>::new(v)));
                        for start in (0..rows).step_by(BATCH) {
                            let n = BATCH.min(rows - start);
                            match &mut delta {
                                Some((k, v)) => {
                                    k.read(&mut k_batch, n);
                                    v.read(&mut v_batch, n);
                                }
                                // Copying aligns the values, and is cheap at this batch size.
                                None => unsafe {
                                    std::ptr::copy_nonoverlapping(k[start * 4..][..n * 4].as_ptr(), k_batch.as_mut_ptr().cast(), n * 4);
                                    std::ptr::copy_nonoverlapping(v[start * 8..][..n * 8].as_ptr(), v_batch.as_mut_ptr().cast(), n * 8);
                                },
                            }
                            consumer.batch(&k_batch[..n], &v_batch[..n]);
                        }
                    }
                }
                consumer.finish();
                consumer
            })
        }
    }
}

fn rows(source: &Source) -> usize {
    match source {
        Source::Memory { keys, .. } => keys.len(),
        Source::Parquet(file) => file.row_groups.iter().map(|rg| rg.rows).sum(),
    }
}

pub fn run(source: &Source, strategy: Strategy, probe: Probe, threads: usize) -> Summary {
    match strategy {
        Strategy::Partition { bits } => {
            // Slack for uneven threads and partitions. Memory that isn't touched costs nothing.
            let capacity = (rows(source) / threads >> bits) * 3 / 2 + BATCH;
            let locals = scan(source, threads, || RowPartitions::new(bits, capacity));
            merge_partitions(threads, 1 << bits, |p, table| {
                for local in &locals {
                    table.add_rows(&local.parts[p].0, &local.parts[p].1, probe);
                }
            })
        }
        Strategy::PreAggregate { bits, slots } | Strategy::Adaptive { bits, slots } => {
            let locals = scan(source, threads, || PreAggregation {
                table: Table::new(slots / 2),
                parts: (0..1 << bits).map(|_| Vec::new()).collect(),
                rows: RowPartitions::new(bits, 0),
                shift: 64 - bits,
                probe,
                rows_seen: 0,
                mode: if matches!(strategy, Strategy::Adaptive { .. }) { Mode::Undecided } else { Mode::Aggregate },
            });
            merge_partitions(threads, 1 << bits, |p, table| {
                for local in &locals {
                    table.add_rows(&local.rows.parts[p].0, &local.rows.parts[p].1, probe);
                }
                for groups in locals.iter().flat_map(|l| l.parts[p].chunks(BATCH)) {
                    if !table.fits_batch() {
                        table.grow();
                    }
                    let mask = table.slots.len() - 1;
                    for &g in groups {
                        unsafe { table.add(hash(g.key) as usize & mask, g) };
                    }
                }
            })
        }
        Strategy::Shared { groups } => {
            let table = SharedTable::new(groups);
            scan(source, threads, || SharedConsumer { table: &table, probe });
            table.summary(threads)
        }
    }
}

/// Aggregates partitions in parallel. Each result is consumed while it's still in cache.
fn merge_partitions(threads: usize, partitions: usize, fill: impl Fn(usize, &mut Table) + Sync) -> Summary {
    let summaries = par::run(threads, partitions, |queue| {
        let (mut total, mut table) = (Summary::EMPTY, Table::new(0));
        while let Some(p) = queue.next() {
            table.clear();
            fill(p, &mut table);
            total = total.merge(table.summary());
        }
        total
    });
    summaries.into_iter().fold(Summary::EMPTY, Summary::merge)
}

struct RowPartitions {
    parts: Vec<(Vec<i32>, Vec<i64>)>,
    shift: u32,
}

impl RowPartitions {
    fn new(bits: u32, capacity: usize) -> Self {
        let part = || (Vec::with_capacity(capacity), Vec::with_capacity(capacity));
        RowPartitions { parts: (0..1 << bits).map(|_| part()).collect(), shift: 64 - bits }
    }
}

impl Consumer for RowPartitions {
    fn batch(&mut self, keys: &[i32], values: &[i64]) {
        for (&k, &v) in keys.iter().zip(values) {
            let part = unsafe { self.parts.get_unchecked_mut((hash(k) >> self.shift) as usize) };
            part.0.push(k);
            part.1.push(v);
        }
    }
}

#[derive(PartialEq)]
enum Mode {
    Undecided,
    Aggregate,
    PassThrough,
}

struct PreAggregation {
    table: Table,
    parts: Vec<Vec<Group>>,
    /// Only used in `PassThrough` mode.
    rows: RowPartitions,
    rows_seen: usize,
    mode: Mode,
    shift: u32,
    probe: Probe,
}

impl Consumer for PreAggregation {
    fn batch(&mut self, keys: &[i32], values: &[i64]) {
        if self.mode == Mode::PassThrough {
            return self.rows.batch(keys, values);
        }
        if !self.table.fits_batch() {
            if self.mode == Mode::Undecided {
                let worth_it = self.table.used * 10 < self.rows_seen * 7;
                self.mode = if worth_it { Mode::Aggregate } else { Mode::PassThrough };
            }
            self.finish();
        }
        self.rows_seen += keys.len();
        self.table.add_batch(keys, values, self.probe);
    }

    fn finish(&mut self) {
        for &g in self.table.groups() {
            self.parts[(hash(g.key) >> self.shift) as usize].push(g);
        }
        self.table.clear();
    }
}

/// `tag` holds the key in its low 32 bits, then a bit saying that the slot is used, then the
/// row count. So one atomic load checks the key, and one atomic add counts a row.
struct SharedSlot {
    tag: AtomicU64,
    sum: AtomicI64,
}

const USED: u64 = 1 << 32;
const ONE_ROW: u64 = 1 << 33;

struct SharedTable {
    slots: Vec<SharedSlot>,
}

impl SharedTable {
    fn new(groups: usize) -> Self {
        let n = (groups * 2).next_power_of_two();
        // Zeroed by the OS on first touch, so the threads share that work.
        let slots = std::mem::ManuallyDrop::new(vec![0u128; n]);
        assert_eq!(size_of::<SharedSlot>(), size_of::<u128>());
        // The allocation is given back with the alignment of `u128`, which macOS `free` ignores.
        SharedTable { slots: unsafe { Vec::from_raw_parts(slots.as_ptr() as *mut SharedSlot, n, n) } }
    }

    fn summary(&self, threads: usize) -> Summary {
        let parts: Vec<_> = self.slots.chunks(MORSEL).collect();
        let summaries = par::run(threads, parts.len(), |queue| {
            let mut out = Summary::EMPTY;
            while let Some(p) = queue.next() {
                for slot in parts[p] {
                    let tag = slot.tag.load(Relaxed);
                    if tag != 0 {
                        out.add((tag >> 33) as u32, slot.sum.load(Relaxed));
                    }
                }
            }
            out
        });
        summaries.into_iter().fold(Summary::EMPTY, Summary::merge)
    }
}

struct SharedConsumer<'a> {
    table: &'a SharedTable,
    probe: Probe,
}

impl Consumer for SharedConsumer<'_> {
    fn batch(&mut self, keys: &[i32], values: &[i64]) {
        let slots = &self.table.slots;
        let mask = slots.len() - 1;
        probe_batch(self.probe, keys, slots.as_ptr(), mask, |row, mut i| unsafe {
            let wanted = *keys.get_unchecked(row) as u32 as u64 | USED;
            loop {
                let slot = slots.get_unchecked(i);
                let mut tag = slot.tag.load(Relaxed);
                if tag == 0 {
                    tag = slot.tag.compare_exchange(0, wanted, Relaxed, Relaxed).map_or_else(|other| other, |_| wanted);
                }
                if tag & (ONE_ROW - 1) == wanted {
                    slot.tag.fetch_add(ONE_ROW, Relaxed);
                    slot.sum.fetch_add(*values.get_unchecked(row), Relaxed);
                    return;
                }
                i = (i + 1) & mask;
            }
        });
    }
}

/// Key distributions for the in-memory runs. `gen_data.sh` has the same ones in SQL.
pub const KEY_SHAPES: [&str; 4] = ["low", "high", "hot", "uniq"];

pub fn shape_keys(shape: &str, k: &[i32], v: &[i64]) -> Vec<i32> {
    let n = k.len();
    match shape {
        "low" => k.iter().map(|k| k % 1000).collect(),
        "high" => k.to_vec(),
        "hot" => k.iter().zip(v).map(|(&k, v)| if v % 2 == 0 { 7 } else { k }).collect(),
        "uniq" => (0..n).map(|i| (i * 48271 % n) as i32).collect(),
        _ => panic!("unknown key shape {shape}"),
    }
}
