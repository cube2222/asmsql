//! A pyramid over a long list of numbers, so that something in it is found with only a few steps:
//!
//! ```text
//! 2                                                    19  ...
//! 1        7                       15                      19  ...        for every 8 numbers, the last one
//! list     1 2 2 3 5 5 6 7         8 9 11 11 12 13 13 15   ...
//! ```
//!
//! A search goes down from the level where at most 8 numbers are possible, and compares 8 at once on each. These share a cache line. With 10 million numbers, that's 8 steps, and
//! only the last two or three of them have to wait for memory. Splitting the list in half each time takes 24, and 8 of these have to wait. It takes a seventh of the memory of the list.

use crate::sink::BATCH;
use std::arch::aarch64::{vaddvq_u16, vandq_u16, vcleq_s64, vcltq_u16, vcombine_u16, vdupq_n_s64, vdupq_n_u16, vld1q_s64, vld1q_u16, vmovn_u32, vreinterpretq_u32_u64, vuzp1q_u32};

/// How many numbers are compared at once.
pub const WIDTH: usize = 8;
pub const BITS: usize = WIDTH.ilog2() as usize;

/// The list needs this many more numbers at its end, which can be anything.
pub const SLACK: usize = WIDTH;

/// Numbers that share a cache line.
#[repr(align(64))]
#[derive(Clone, Copy)]
pub struct Line(pub [i64; WIDTH]);

pub struct Pyramid {
    /// From the level right above the list to the highest one, which has a single line.
    levels: Vec<Vec<Line>>,
    /// How many numbers the list would need before its first one to start with a cache line.
    offset: usize,
}

/// How many numbers there are on each level. For the first one, `len` already has the numbers before the start of the list.
pub fn sizes(len: usize) -> Vec<usize> {
    let mut sizes = vec![len.div_ceil(WIDTH)];
    while sizes[sizes.len() - 1] > WIDTH {
        sizes.push(sizes[sizes.len() - 1].div_ceil(WIDTH));
    }
    sizes
}

/// Each level has one more line, so that a search can read past the end.
pub fn lines(size: usize) -> usize {
    size.div_ceil(WIDTH) + 1
}

impl Pyramid {
    /// How many bytes one takes at most, for a list with this many numbers.
    pub fn size(len: usize) -> usize {
        sizes(len + WIDTH).into_iter().map(|size| lines(size) * size_of::<Line>()).sum()
    }

    /// Over the first numbers of a list.
    pub fn new(list: &[i64], len: usize) -> Self {
        assert!(len > 0 && list.len() >= len + SLACK && list.len() <= u32::MAX as usize - SLACK);
        let offset = list.as_ptr().addr() / size_of::<i64>() % WIDTH;
        let mut levels: Vec<Vec<Line>> = vec![];
        for size in sizes(len + offset) {
            // For each number, the last one below it.
            let numbers = (0..lines(size)).map(|line| (0..WIDTH).map(move |at| (line * WIDTH + at) * WIDTH + WIDTH - 1));
            let level = match levels.last() {
                None => numbers.map(|mut line| Line(std::array::from_fn(|_| list[line.next().expect("there are 8").min(len + offset - 1).saturating_sub(offset)]))).collect(),
                Some(below) => numbers.map(|mut line| Line(std::array::from_fn(|_| below[(line.next().expect("there are 8") / WIDTH).min(below.len() - 1)].0[WIDTH - 1]))).collect(),
            };
            levels.push(level);
        }
        Pyramid { levels, offset }
    }

    /// For each of these ranges of the list, whose numbers are sorted, finds the first one that is larger than another number, or the end. None of the ranges is empty.
    ///
    /// # Safety
    /// The list has to be the one that this was made for, and the ranges have to be in there. There may not be more than a batch.
    pub unsafe fn search(&self, list: &[i64], ranges: &[(u32, u32)], numbers: &[i64], found: &mut [u32]) {
        // The first and the last place of each range, counted from the start of a cache line.
        let mut places = [(0u32, 0u32); BATCH];
        let offset = self.offset as u32;
        let mut top = 0;
        for ((start, end), places) in ranges.iter().zip(&mut places) {
            *places = (start + offset, end - 1 + offset);
            top = top.max(end - 1 - start);
        }
        // On the highest level that any of them needs, there are at most 8 numbers before the last one.
        let mut level = 0;
        while top >> (level * BITS) as u32 >= WIDTH as u32 {
            level += 1;
        }
        // Each range starts on this level, even if there's only one number left then.
        for ((first, last), found) in places.iter().zip(&mut *found) {
            *found = (first >> (level * BITS)).min(last >> (level * BITS));
        }
        let mut is_first = true;
        loop {
            let shift = (level * BITS) as u32;
            let values = if level == 0 { list.as_ptr().wrapping_sub(self.offset) } else { self.levels[level - 1].as_ptr().cast::<i64>() };
            for (((first, last), number), found) in places.iter().zip(numbers).zip(&mut *found) {
                // What the level above has found, without what's not in the range.
                let (from, to) = if is_first { (*found, u32::MAX) } else { (*found << BITS, (*found << BITS) + WIDTH as u32 - 1) };
                let (from, to) = (from.max(first >> shift), to.min(last >> shift));
                // If all of them come before the number, it's the one after these, whether that comes before it or not.
                *found = from + unsafe { count_until(values.wrapping_add(from as usize), to - from, *number) };
            }
            is_first = false;
            if level == 0 {
                break;
            }
            level -= 1;
        }
        for (((_, last), number), found) in places.iter().zip(numbers).zip(found) {
            *found -= offset;
            let is_last = *found + offset == *last;
            *found += (is_last && unsafe { *list.get_unchecked(*found as usize) } <= *number) as u32;
        }
    }
}

/// Without a pyramid, for ranges with at most 8 numbers.
///
/// # Safety
/// The ranges have to be in the list, which needs [`SLACK`] more numbers at its end.
pub unsafe fn search_short(list: &[i64], ranges: &[(u32, u32)], numbers: &[i64], found: &mut [u32]) {
    for (((start, end), number), found) in ranges.iter().zip(numbers).zip(found) {
        *found = start + unsafe { count_until(list.as_ptr().add(*start as usize), end - start, *number) };
    }
}

/// How many of the next numbers, of which there are at most 8, are at most as large as another one. They are sorted.
#[inline(always)]
unsafe fn count_until(values: *const i64, count: u32, number: i64) -> u32 {
    const PLACES: [u16; WIDTH] = [0, 1, 2, 3, 4, 5, 6, 7];
    unsafe {
        let number = vdupq_n_s64(number);
        let compare = |at: usize| vreinterpretq_u32_u64(vcleq_s64(vld1q_s64(values.add(at)), number));
        let halves = [vuzp1q_u32(compare(0), compare(2)), vuzp1q_u32(compare(4), compare(6))].map(|half| vmovn_u32(half));
        let is_until = vcombine_u16(halves[0], halves[1]);
        let is_there = vcltq_u16(vld1q_u16(PLACES.as_ptr()), vdupq_n_u16(count as u16));
        let ones = vandq_u16(vandq_u16(is_until, is_there), vdupq_n_u16(1));
        vaddvq_u16(ones) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Of all sizes and at all offsets, compared with looking at all numbers.
    #[test]
    fn searches_in_ranges() {
        let mut state = 5u64;
        let mut below = |n: usize| (random::next(&mut state) % n as u64) as usize;
        for len in [1, 2, 7, 8, 9, 63, 64, 65, 100, 511, 512, 513, 5000, 40_000] {
            for offset in 0..WIDTH {
                let spread = 1 + below(2 * len);
                // Every range is sorted on its own.
                let (mut list, mut ranges) = (vec![0; offset], vec![]);
                while list.len() < offset + len {
                    let start = list.len();
                    let most = if below(3) == 0 { len } else { 20 };
                    let count = 1 + below(most).min(offset + len - start - 1);
                    list.extend((0..count).map(|_| if below(50) == 0 { *[i64::MIN, i64::MAX].get(below(2)).unwrap() } else { below(spread) as i64 }));
                    list[start..].sort_unstable();
                    ranges.push(((start - offset) as u32, (start - offset + count) as u32));
                }
                list.extend([i64::MIN; SLACK]);
                let list = &list[offset..];
                let pyramid = Pyramid::new(list, len);
                let asked: Vec<(u32, u32)> = (0..500).map(|_| ranges[below(ranges.len())]).collect();
                let numbers: Vec<i64> = asked.iter().map(|_| match below(20) { 0 => i64::MIN, 1 => i64::MAX, 2 => -1, _ => below(spread + 1) as i64 }).collect();
                let mut found = vec![0; asked.len()];
                unsafe { pyramid.search(list, &asked, &numbers, &mut found) };
                if asked.iter().all(|(start, end)| end - start <= WIDTH as u32) {
                    let mut others = vec![0; asked.len()];
                    unsafe { search_short(list, &asked, &numbers, &mut others) };
                    assert_eq!(found, others);
                }
                for (((start, end), number), found) in asked.iter().zip(&numbers).zip(&found) {
                    let expected = start + list[*start as usize..*end as usize].partition_point(|value| value <= number) as u32;
                    assert_eq!(*found, expected, "{number} in {start}..{end} of {len} at {offset}");
                }
            }
        }
    }
}
