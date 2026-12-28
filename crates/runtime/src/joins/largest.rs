//! A pyramid over numbers in any order, which finds all of them in a range that are large enough:
//!
//! ```text
//! 2                                                   25  ...
//! 1        9                       25                      14  ...        for every 8 numbers, the largest one
//! list     9 2 7 3 5 1 6 4         8 25 11 10 12 9 13 15   ...
//! ```
//!
//! It's for joins with two inequalities, such as `s.started < i.ended AND i.started < s.ended`. The rows of the stored table with the same key are sorted by when they start, so those
//! that pass the first condition are a range. The list has their ends. A search goes down only where something passes the second condition, and compares 8 numbers at once. So it takes
//! a few steps for each match, however many rows are in the range, and one very long period doesn't make it slower for all others.

use super::{building::{Building, List}, pyramid::{BITS, Line, SLACK, WIDTH, lines, sizes}};
use crate::{Result, limit::{QueryMemory, Reservation}, pieces::prefetch, sink::BATCH};
use std::{
    arch::{aarch64::{int64x2_t, vaddvq_u16, vaddw_high_u16, vaddw_u16, vandq_u16, vcgeq_s64, vcombine_u16, vdupq_n_s64, vdupq_n_u32, vget_low_u16, vld1_u8, vld1q_u16, vmovl_u8, vmovn_u32, vreinterpretq_u32_u64, vst1q_u32, vuzp1q_u32}, asm},
    mem::ManuallyDrop,
    sync::atomic::{AtomicI64, Ordering::Relaxed},
};

pub struct Largest<'m> {
    /// Any thread can [take out](Self::remove) numbers while others search.
    list: Vec<AtomicI64>,
    /// How many more numbers come before them, and how many of them there are, without [`SLACK`].
    before: usize,
    len: usize,
    /// From the level right above the list to the highest one, which has a single line.
    levels: Vec<Vec<AtomicLine>>,
    /// How many numbers the list would need before its first one to start with a cache line.
    offset: usize,
    _reservations: Vec<Reservation<'m>>,
}

/// Numbers that share a cache line.
#[repr(align(64))]
struct AtomicLine([AtomicI64; WIDTH]);

const _: () = assert!(size_of::<AtomicLine>() == size_of::<Line>() && align_of::<AtomicLine>() == align_of::<Line>());

/// The same values with another type, which has to have the same size, alignment and content.
unsafe fn converted<A, B>(values: Vec<A>) -> Vec<B> {
    let mut values = ManuallyDrop::new(values);
    unsafe { Vec::from_raw_parts(values.as_mut_ptr().cast(), values.len(), values.capacity()) }
}

impl<'m> Largest<'m> {
    /// The list has [`SLACK`] more numbers at its end, and all of them were written.
    pub fn new(building: &Building<'_, 'm>, list: List<'m, i64>) -> Result<Self> {
        let len = list.len() - SLACK;
        assert!(len > 0 && list.len() <= u32::MAX as usize - SLACK);
        let (list, reservation) = unsafe { list.finish() };
        let (offset, mut reservations) = (list.as_ptr().addr() / size_of::<i64>() % WIDTH, vec![reservation]);
        let mut levels: Vec<Vec<Line>> = vec![];
        for size in sizes(len + offset) {
            let of_block = |block: usize| {
                let numbers = match levels.last() {
                    None => {
                        let [start, end] = [block, block + 1].map(|block| (block * WIDTH).saturating_sub(offset).min(len));
                        &list[start..end]
                    }
                    Some(below) => below.get(block).map_or(&[][..], |line| &line.0),
                };
                numbers.iter().copied().max().unwrap_or(i64::MIN)
            };
            let level = building.list::<Line>(lines(size))?;
            building.each_range(lines(size), |_, range| {
                for (line, number) in unsafe { level.part(range.clone()) }.iter_mut().zip(range) {
                    *line = Line(std::array::from_fn(|at| of_block(number * WIDTH + at)));
                }
            })?;
            let (level, reservation) = unsafe { level.finish() };
            reservations.push(reservation);
            levels.push(level);
        }
        let levels = levels.into_iter().map(|level| unsafe { converted(level) }).collect();
        Ok(Largest { list: unsafe { converted(list) }, before: 0, len, levels, offset, _reservations: reservations })
    }

    /// The same numbers, to take some of them out.
    pub fn copied(&self, memory: &'m QueryMemory) -> Result<Self> {
        let reservation = memory.reserve(size_of_val(&self.list[..]) + WIDTH * size_of::<i64>() + self.levels.iter().map(|level| size_of_val(&level[..])).sum::<usize>())?;
        let copied = |number: &AtomicI64| AtomicI64::new(number.load(Relaxed));
        // The new list may start at another place in a cache line. So a few numbers before it bring it to the same one.
        let mut list: Vec<AtomicI64> = Vec::with_capacity(self.list.len() + WIDTH);
        let before = (self.offset + WIDTH - list.as_ptr().addr() / size_of::<i64>() % WIDTH) % WIDTH;
        list.extend((0..before).map(|_| AtomicI64::new(0)).chain(self.list.iter().map(copied)));
        let levels = self.levels.iter().map(|level| level.iter().map(|line| AtomicLine(std::array::from_fn(|at| copied(&line.0[at])))).collect()).collect();
        Ok(Largest { list, before, len: self.len, levels, offset: self.offset, _reservations: vec![reservation] })
    }

    /// One of the numbers.
    pub fn number(&self, row: usize) -> i64 {
        self.list[self.before + row].load(Relaxed)
    }

    /// Replaces a number by the smallest one, so that hardly any search finds it anymore. Numbers only become smaller, and what's above them is calculated after that. So even if several
    /// threads do this at the same time, no number is smaller than the largest one below it, and nothing gets lost. At worst, a search goes down for nothing.
    pub fn remove(&self, row: usize) {
        self.list[self.before + row].store(i64::MIN, Relaxed);
        let mut place = row + self.offset;
        for level in 0..self.levels.len() {
            let largest = if level == 0 {
                let [start, end] = [place / WIDTH, place / WIDTH + 1].map(|block| self.before + (block * WIDTH).saturating_sub(self.offset).min(self.len));
                self.list[start..end].iter().map(|number| number.load(Relaxed)).max()
            } else {
                self.levels[level - 1][place / WIDTH].0.iter().map(|number| number.load(Relaxed)).max()
            };
            place /= WIDTH;
            let above = &self.levels[level][place / WIDTH].0[place % WIDTH];
            let largest = largest.expect("a block has at least one number");
            if above.load(Relaxed) == largest {
                break;
            }
            above.store(largest, Relaxed);
        }
    }

    /// The numbers of a level, counted from the start of a cache line. The list itself is level 0.
    fn values(&self, level: usize) -> *const i64 {
        if level == 0 { self.list.as_ptr().cast::<i64>().wrapping_add(self.before).wrapping_sub(self.offset) } else { self.levels[level - 1].as_ptr().cast() }
    }

    /// Whether a range has a number that's at least this large.
    pub fn has_any(&self, start: u32, end: u32, least: i64) -> bool {
        if start >= end {
            return false;
        }
        assert!(end as usize <= self.len);
        let (mut from, mut to) = (start as usize + self.offset, end as usize + self.offset);
        for level in 0..=self.levels.len() {
            let has = |from: usize, to: usize| unsafe { at_least(self.values(level).wrapping_add(from), least) } & ((1 << (to - from)) - 1) != 0;
            if to - from <= WIDTH {
                return has(from, to);
            }
            // The level above only knows about whole lines. The last rows are the most likely ones, such as periods that started a short time ago.
            let (first, last) = (from.next_multiple_of(WIDTH), to / WIDTH * WIDTH);
            if last < to && has(last, to) || from < first && has(from, first) {
                return true;
            }
            (from, to) = (first / WIDTH, last / WIDTH);
            if from >= to {
                return false;
            }
        }
        unreachable!("the highest level has a single line")
    }
}

/// How many nodes of a level are looked at together. Each of them can have 8 below it.
const AT_ONCE: usize = BATCH / WIDTH;

/// How many of them before a node is needed, its numbers are asked for. Smaller lists than [`LARGE`] are in the cache anyway.
const AHEAD: usize = 12;
const LARGE: usize = 1 << 15;

/// If there's less room than this for more matches, it's better to go on with those that are there.
const LEAST_ROOM: usize = BATCH / 4;

/// Goes through all matches of some rows, in their order, and a batch at a time.
#[derive(Default)]
pub struct Search {
    /// For each level, what's left to look at. The list itself is level 0, so that's what was found.
    levels: Vec<Nodes>,
    /// The first row that wasn't looked at.
    next: usize,
}

/// Places on a level, and which row each of them is for. Both lists have room for a batch, and for what's written after its end.
#[derive(Default)]
struct Nodes {
    owners: Vec<u32>,
    nodes: Vec<u32>,
    len: usize,
    /// How many are done.
    done: usize,
}

impl Search {
    pub fn start(&mut self) {
        self.next = 0;
        self.levels.iter_mut().for_each(Nodes::clear);
    }

    /// Finds the next matches. For each of them, `owners` gets which row it's for, and `rows` the place in the list. Returns false if there are none left. `range` says where the
    /// matches of a row can be, and `least` how large they have to be. Rows for which `is_done` is true don't need more matches.
    ///
    /// # Safety
    /// The ranges have to be in the list, unless they are empty.
    pub unsafe fn next(&mut self, largest: &Largest, least: &[i64], range: impl Fn(usize) -> (u32, u32), is_done: impl Fn(usize) -> bool, owners: &mut Vec<u32>, rows: &mut Vec<u32>) -> bool {
        self.levels.resize_with(largest.levels.len() + 1, Nodes::default);
        self.levels[0].clear();
        let (offset, is_large) = (largest.offset as u32, largest.len >= LARGE);
        while BATCH - self.levels[0].len >= LEAST_ROOM {
            let room = ((BATCH - self.levels[0].len) / WIDTH).min(AT_ONCE);
            if let Some(level) = (1..self.levels.len()).find(|level| self.levels[*level].done < self.levels[*level].len) {
                let (to, from) = self.levels.split_at_mut(level);
                let (to, from) = (&mut to[level - 1], &mut from[0]);
                if level > 1 {
                    to.clear();
                }
                let some = from.done..(from.done + room).min(from.len);
                from.done = some.end;
                let (shift, values) = (((level - 1) * BITS) as u32, largest.values(level - 1));
                // Several nodes are often for the same row.
                let (mut last_owner, mut places, mut least_of_owner) = (u32::MAX, (0, 0), 0);
                let nodes = &from.nodes[some.clone()];
                for (i, (owner, node)) in from.owners[some].iter().zip(nodes).enumerate() {
                    if is_large && let Some(next) = nodes.get(i + AHEAD) {
                        prefetch(values.wrapping_add((*next << BITS) as usize).cast());
                    }
                    if is_done(*owner as usize) {
                        continue;
                    }
                    if *owner != last_owner {
                        let (start, end) = range(*owner as usize);
                        (last_owner, places, least_of_owner) = (*owner, ((start + offset) >> shift, (end - 1 + offset) >> shift), least[*owner as usize]);
                    }
                    // The first and the last place of the range on this level, counted from the first one below the node.
                    let below = node << BITS;
                    let (first, last) = (places.0.saturating_sub(below), (places.1 - below).min(WIDTH as u32 - 1));
                    let is_inside = 0xff << first & 0xff >> (WIDTH as u32 - 1 - last);
                    // The first line can start before the list does, and nothing may be read from there.
                    let missing = if level == 1 { offset.saturating_sub(below) } else { 0 };
                    let passes = unsafe { at_least(values.wrapping_add((below + missing) as usize), least_of_owner) } << missing;
                    unsafe { to.add(*owner, below, passes & is_inside) };
                }
            } else if self.next < least.len() {
                let some = self.next..(self.next + room).min(least.len());
                self.next = some.end;
                let mut ranges = [(0, 0); AT_ONCE];
                some.clone().zip(&mut ranges).for_each(|(owner, of_owner)| *of_owner = range(owner));
                // All of them start on the same level, so that they stay in order. There, each range has at most 8 places.
                let longest = ranges[..some.len()].iter().map(|(start, end)| end.saturating_sub(*start)).max().unwrap_or(0).saturating_sub(1);
                let level = (0..largest.levels.len()).find(|level| longest >> (level * BITS) < WIDTH as u32 - 1).unwrap_or(largest.levels.len());
                let (shift, values, to) = ((level * BITS) as u32, largest.values(level), &mut self.levels[level]);
                if level > 0 {
                    to.clear();
                }
                for (i, owner) in some.enumerate() {
                    if is_large && let Some((next, _)) = ranges.get(i + AHEAD) {
                        prefetch(values.wrapping_add(((next + offset) >> shift) as usize).cast());
                    }
                    let (start, end) = ranges[i];
                    if start >= end || is_done(owner) {
                        continue;
                    }
                    let (first, last) = ((start + offset) >> shift, (end - 1 + offset) >> shift);
                    let is_inside = 0xff >> (WIDTH as u32 - 1 - (last - first));
                    let passes = unsafe { at_least(values.wrapping_add(first as usize), least[owner]) };
                    unsafe { to.add(owner as u32, first, passes & is_inside) };
                }
            } else {
                break;
            }
        }
        let found = &mut self.levels[0];
        found.nodes[..found.len].iter_mut().for_each(|row| *row -= offset);
        for (list, to) in [(&mut found.owners, owners), (&mut found.nodes, rows)] {
            list.truncate(found.len);
            std::mem::swap(list, to);
        }
        found.len > 0
    }
}

/// For each combination of 8 bits, the places of those that are 1.
static PLACES: [[u8; WIDTH]; 256] = {
    let mut all = [[0; WIDTH]; 256];
    let mut bits = 0;
    while bits < 256 {
        let (mut place, mut count) = (0, 0);
        while place < WIDTH {
            if bits >> place & 1 == 1 {
                all[bits][count] = place as u8;
                count += 1;
            }
            place += 1;
        }
        bits += 1;
    }
    all
};

/// How many bits are 1 in each of them.
static COUNTS: [u8; 256] = {
    let mut all = [0; 256];
    let mut bits = 0usize;
    while bits < 256 {
        all[bits] = bits.count_ones() as u8;
        bits += 1;
    }
    all
};

impl Nodes {
    fn clear(&mut self) {
        (self.len, self.done) = (0, 0);
        for list in [&mut self.owners, &mut self.nodes] {
            list.resize(BATCH + WIDTH, 0);
        }
    }

    /// Adds the places after the first one whose bits are 1.
    ///
    /// # Safety
    /// There has to be room for 8 of them.
    #[inline(always)]
    unsafe fn add(&mut self, owner: u32, first: u32, bits: u32) {
        debug_assert!(self.len + WIDTH <= self.nodes.len() && bits < 256);
        unsafe {
            let places = vmovl_u8(vld1_u8(PLACES.get_unchecked(bits as usize).as_ptr()));
            let (owner, first) = (vdupq_n_u32(owner), vdupq_n_u32(first));
            let (owners, nodes) = (self.owners.as_mut_ptr().add(self.len), self.nodes.as_mut_ptr().add(self.len));
            vst1q_u32(nodes, vaddw_u16(first, vget_low_u16(places)));
            vst1q_u32(nodes.add(4), vaddw_high_u16(first, places));
            vst1q_u32(owners, owner);
            vst1q_u32(owners.add(4), owner);
        }
        self.len += COUNTS[bits as usize & 255] as usize;
    }
}

/// A bit for each of the next 8 numbers, which is 1 if it's at least as large as another one.
#[inline(always)]
unsafe fn at_least(values: *const i64, least: i64) -> u32 {
    const BITS: [u16; WIDTH] = [1, 2, 4, 8, 16, 32, 64, 128];
    unsafe {
        let least = vdupq_n_s64(least);
        // Other threads can make them smaller at the same time, and either value is fine then. That's why Rust doesn't get to see these loads.
        let (a, b, c, d): (int64x2_t, int64x2_t, int64x2_t, int64x2_t);
        asm!("ldp {a:q}, {b:q}, [{at}]", "ldp {c:q}, {d:q}, [{at}, 32]", at = in(reg) values, a = out(vreg) a, b = out(vreg) b, c = out(vreg) c, d = out(vreg) d, options(nostack, preserves_flags, readonly));
        let compare = |numbers: int64x2_t| vreinterpretq_u32_u64(vcgeq_s64(numbers, least));
        let halves = [vuzp1q_u32(compare(a), compare(b)), vuzp1q_u32(compare(c), compare(d))].map(|half| vmovn_u32(half));
        vaddvq_u16(vandq_u16(vcombine_u16(halves[0], halves[1]), vld1q_u16(BITS.as_ptr()))) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{limit::QueryMemory, schedule::Cancel};

    /// Of all sizes, compared with looking at all numbers.
    #[test]
    fn finds_all_that_are_large_enough() {
        let mut state = 3u64;
        let mut below = |n: usize| (random::next(&mut state) % n as u64) as usize;
        let (memory, cancel) = (QueryMemory::new(1 << 30), Cancel::default());
        for len in [1, 2, 7, 8, 9, 63, 64, 65, 100, 511, 512, 513, 5000, 40_000] {
            for offset in 0..3 {
                let building = Building::new([].into_iter(), 3, &memory, &cancel);
                let spread = 1 + below(2 * len);
                let list = building.list::<i64>(len + SLACK).unwrap();
                let numbers: Vec<i64> = (0..len + SLACK).map(|_| if below(50) == 0 { [i64::MIN, i64::MAX][below(2)] } else { below(spread) as i64 }).collect();
                unsafe { list.part(0..len + SLACK) }.copy_from_slice(&numbers);
                let largest = Largest::new(&building, list).unwrap();
                // Short and long ranges, some without any row, and with few or many matches.
                let count = 1 + below(if len > 1000 { 60 } else { 600 });
                let ranges: Vec<(u32, u32)> = (0..count).map(|_| {
                    let start = below(len + 1);
                    let most = [20, len][below(2)];
                    (start as u32, (start + below(most + 1)).min(len) as u32)
                }).collect();
                let least: Vec<i64> = (0..count).map(|_| match below(20) { 0 => i64::MIN, 1 => i64::MAX, _ => {
                    let few = spread / (1 + below(8) * offset) + 1;
                    (spread - below(few)) as i64
                } }).collect();
                let expected: Vec<(u32, u32)> = ranges.iter().zip(&least).enumerate().flat_map(|(owner, ((start, end), least))| {
                    (*start..*end).filter(|row| numbers[*row as usize] >= *least).map(move |row| (owner as u32, row)).collect::<Vec<_>>()
                }).collect();
                let (mut search, mut owners, mut rows, mut found) = (Search::default(), vec![], vec![], vec![]);
                search.start();
                while unsafe { search.next(&largest, &least, |i| ranges[i], |_| false, &mut owners, &mut rows) } {
                    assert!(owners.len() == rows.len() && rows.len() <= BATCH);
                    found.extend(owners.iter().copied().zip(rows.iter().copied()));
                }
                assert!(found == expected, "{len}: {} instead of {}", found.len(), expected.len());
                for (owner, ((start, end), least)) in ranges.iter().zip(&least).enumerate() {
                    assert_eq!(largest.has_any(*start, *end, *least), expected.iter().any(|(other, _)| *other == owner as u32), "{start}..{end} of {len}");
                }
                // Those that have found one don't need any more.
                let (mut is_found, mut count) = (vec![false; ranges.len()], 0);
                search.start();
                while unsafe { search.next(&largest, &least, |i| ranges[i], |i| is_found[i], &mut owners, &mut rows) } {
                    count += rows.len();
                    owners.iter().for_each(|owner| is_found[*owner as usize] = true);
                }
                // Once some are taken out of a copy, nothing finds these anymore.
                let copy = largest.copied(&memory).unwrap();
                let gone: Vec<bool> = (0..len).map(|_| below(3) == 0).collect();
                gone.iter().enumerate().filter(|(_, is_gone)| **is_gone).for_each(|(row, _)| copy.remove(row));
                found.clear();
                search.start();
                while unsafe { search.next(&copy, &least, |i| ranges[i], |_| false, &mut owners, &mut rows) } {
                    found.extend(owners.iter().copied().zip(rows.iter().copied()));
                }
                let left: Vec<(u32, u32)> = expected.iter().copied().filter(|(owner, row)| !gone[*row as usize] || least[*owner as usize] == i64::MIN).collect();
                assert!(found == left, "{len}: {} instead of {}", found.len(), left.len());
                assert!((0..ranges.len()).all(|owner| is_found[owner] == expected.iter().any(|(other, _)| *other == owner as u32)) && count <= expected.len());
            }
        }
    }
}
