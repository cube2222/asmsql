//! Quantiles and the number of different values in sliding frames, such as `median(x) OVER (ORDER BY t ROWS 99 PRECEDING)`.
//!
//! Neither end of a frame ever moves backwards. So from one row to the next, some rows leave it, and some come in. And all rows of a partition are known before its first frame.
//!
//! **Quantiles:** the values are sorted once. A frame is a bitmap with a bit for each of them, and each quantile has a pointer to its bit. A row that leaves or comes in moves that by at
//! most one bit:
//!
//! ```text
//! values               7 3 9 1 5
//! their places         3 1 4 0 2
//! frame of 7, 3, 9     0 1 0 1 1    the median is the second one: 7
//! frame of 3, 9, 1     1 1 0 0 1    7 has left, so it went one back: 3
//! ```
//!
//! **Different values:** each row knows the last one before it with the same value, and the next one. A row that comes in has a new value if the last one is before the frame, and a row that
//! leaves takes its value with it if the next one is after it.
//!
//! So a row takes the same time in a frame of any size.

use crate::{
    Result,
    limit::{QueryMemory, Reservation},
    schedule::{Cancel, in_parallel},
};
use compiler::{Bytes, OfFrame, Rank};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
};

/// The place of a row without a value.
const NONE: u32 = u32::MAX;

/// How many values are looked at for each part, to find out where it starts.
const SAMPLED: usize = 32;

// ---- Before the first frame ----

/// The values of some rows: a number or both of a text, and then whether it's there.
#[derive(Clone, Copy)]
pub struct Records<'a> {
    pub numbers: &'a [i64],
    pub is_text: bool,
}

impl Records<'_> {
    pub fn size(is_text: bool) -> usize {
        if is_text { 3 } else { 2 }
    }

    fn rows(&self) -> usize {
        self.numbers.len() / Self::size(self.is_text)
    }

    /// The value, or a hash if it's text.
    fn number(&self, row: usize) -> Option<i64> {
        if !self.is_text {
            let [number, is_there] = self.numbers[2 * row..][..2] else { unreachable!("there are two") };
            return (is_there != 0).then_some(number);
        }
        (self.numbers[3 * row + 2] != 0).then(|| {
            let mut hasher = DefaultHasher::new();
            self.text(row).hash(&mut hasher);
            hasher.finish() as i64
        })
    }

    fn text(&self, row: usize) -> &[u8] {
        let halves = &self.numbers[3 * row..][..2];
        // That's how it's stored, and the bytes stay where they are for as long as the rows do.
        unsafe { (*halves.as_ptr().cast::<Bytes>()).bytes() }
    }

    /// Whether rows with the same number have the same value.
    fn is_same(&self, row: u32, other: u32) -> bool {
        !self.is_text || self.text(row as usize) == self.text(other as usize)
    }
}

/// What's known about the values of a partition, or of several small ones that come one after the other.
pub struct Known<'a> {
    values: Values,
    _reservation: Reservation<'a>,
}

enum Values {
    /// For each row, the place of its value among all of them, which are sorted.
    Sorted { places: Vec<u32>, sorted: Vec<i64> },
    /// For each row, 1 more than the last one before it with the same value, or 0. And then the next one, or `u32::MAX`. Without a value, it's the other way around.
    Neighbors(Vec<[u32; 2]>),
    /// For each row, the first one with the same value. For frames with several parts.
    First(Vec<u32>),
}

/// Values and their rows, in order.
type Pair = (i64, u32);

/// A pointer that threads share. They write to different places.
#[derive(Clone, Copy)]
struct Shared<T>(*mut T);

unsafe impl<T> Send for Shared<T> {}
unsafe impl<T> Sync for Shared<T> {}

impl<T> Shared<T> {
    /// # Safety
    /// It has to exist, and no other thread may use it.
    unsafe fn write(self, at: usize, value: T) {
        unsafe { self.0.add(at).write(value) };
    }
}

impl<'a> Known<'a> {
    /// `has_parts` says whether frames have several parts. Without `threads`, only this one works on it.
    pub fn new(of: &OfFrame, records: Records, has_parts: bool, threads: Option<(usize, &Cancel)>, memory: &'a QueryMemory) -> Result<Known<'a>> {
        let rows = records.rows();
        assert!(rows < NONE as usize, "a partition can't have so many rows");
        let is_sorted = matches!(of, OfFrame::Ranked(_));
        // For each row, a number and its place, or both neighbors.
        let reservation = memory.reserve(rows * if is_sorted { 12 } else { 8 })?;
        let values = if is_sorted {
            let mut places = vec![NONE; rows];
            let to = Shared(places.as_mut_ptr());
            let pairs = sorted(records, threads, memory, &|start, pairs| {
                pairs.iter().enumerate().for_each(|(at, (_, row))| unsafe { to.write(*row as usize, (start + at) as u32) });
            })?;
            Values::Sorted { places, sorted: pairs.into_iter().map(|(value, _)| value).collect() }
        } else {
            let mut neighbors = vec![[NONE, 0]; rows];
            let to = Shared(neighbors.as_mut_ptr());
            sorted(records, threads, memory, &|_, pairs| {
                pairs.chunk_by(|a, b| a.0 == b.0).for_each(|same| connect(records, same, to));
            })?;
            if has_parts { Values::First(first_rows(&neighbors)) } else { Values::Neighbors(neighbors) }
        };
        Ok(Known { values, _reservation: reservation })
    }
}

/// Connects the rows with the same value, given those with the same number.
fn connect(records: Records, same: &[Pair], neighbors: Shared<[u32; 2]>) {
    // The last row of each value so far, and the one before that. Nearly always, there's only one value.
    let mut last: Vec<[u32; 2]> = vec![];
    for (_, row) in same {
        match last.iter_mut().find(|[other, _]| records.is_same(*other, *row)) {
            Some([other, before]) => {
                unsafe { neighbors.write(*other as usize, [*before, *row]) };
                (*before, *other) = (*other + 1, *row);
            }
            None => last.push([*row, 0]),
        }
    }
    last.into_iter().for_each(|[row, before]| unsafe { neighbors.write(row as usize, [before, NONE]) });
}

fn first_rows(neighbors: &[[u32; 2]]) -> Vec<u32> {
    let mut first: Vec<u32> = Vec::with_capacity(neighbors.len());
    for (row, [before, _]) in neighbors.iter().enumerate() {
        first.push(match *before {
            NONE => NONE,
            0 => row as u32,
            before => first[before as usize - 1],
        });
    }
    first
}

/// Sorts all values. `then` gets parts of them, and where each one starts. Equal ones are always in the same part, and stay in the order of their rows.
fn sorted(records: Records, threads: Option<(usize, &Cancel)>, memory: &QueryMemory, then: &(dyn Fn(usize, &[Pair]) + Sync)) -> Result<Vec<Pair>> {
    let rows = records.rows();
    let _reservation = memory.reserve(rows * size_of::<Pair>())?;
    let Some((threads, cancel)) = threads else {
        let mut pairs: Vec<Pair> = (0..rows).filter_map(|row| Some((records.number(row)?, row as u32))).collect();
        pairs.sort_unstable();
        then(0, &pairs);
        return Ok(pairs);
    };
    // Some of the values say how to split all of them, so that a thread can sort each part on its own.
    let count = 4 * threads;
    let mut sample: Vec<i64> = (0..count * SAMPLED).filter_map(|number| records.number(number * rows / (count * SAMPLED))).collect();
    sample.sort_unstable();
    let ends: Vec<i64> = sample.chunks(sample.len().div_ceil(count).max(1)).skip(1).map(|values| values[0]).collect();
    let part_of = |value: i64| ends.partition_point(|end| *end <= value);
    let ranges: Vec<Range<usize>> = (0..rows).step_by(rows.div_ceil(count)).map(|start| start..rows.min(start + rows.div_ceil(count))).collect();
    let counts = in_parallel(threads, ranges.iter().cloned().enumerate(), cancel, || Ok(vec![]), |all: &mut Vec<(usize, Vec<usize>)>, (number, range)| {
        let mut counts = vec![0; ends.len() + 1];
        range.filter_map(|row| records.number(row)).for_each(|value| counts[part_of(value)] += 1);
        all.push((number, counts));
        Ok(())
    })?;
    let mut counts: Vec<(usize, Vec<usize>)> = counts.into_iter().flatten().collect();
    counts.sort_unstable_by_key(|(number, _)| *number);
    // Where each range puts its values for each part.
    let mut places = vec![vec![0; ends.len() + 1]; ranges.len()];
    let mut parts: Vec<Range<usize>> = vec![];
    let mut next = 0;
    for part in 0..=ends.len() {
        let start = next;
        for (places, (_, counts)) in places.iter_mut().zip(&counts) {
            places[part] = next;
            next += counts[part];
        }
        parts.push(start..next);
    }
    let mut pairs: Vec<Pair> = vec![(0, 0); next];
    let to = Shared(pairs.as_mut_ptr());
    in_parallel(threads, ranges.into_iter().zip(places), cancel, || Ok(()), |(), (range, mut places)| {
        for (value, row) in range.filter_map(|row| Some((records.number(row)?, row as u32))) {
            let place = &mut places[part_of(value)];
            unsafe { to.write(*place, (value, row)) };
            *place += 1;
        }
        Ok(())
    })?;
    let mut left = &mut pairs[..];
    let to_sort: Vec<(usize, &mut [Pair])> = parts.into_iter().map(|part| (part.start, left.split_off_mut(..part.len()).expect("they are all there"))).collect();
    in_parallel(threads, to_sort.into_iter(), cancel, || Ok(()), |(), (start, pairs)| {
        pairs.sort_unstable();
        then(start, pairs);
        Ok(())
    })?;
    Ok(pairs)
}

// ---- Bits ----

/// Which values are in a frame. After the first level, each bit says whether a word of the one before has any.
struct Bits(Vec<Vec<u64>>);

impl Bits {
    fn new(count: usize) -> Bits {
        let mut levels = vec![vec![0; count.div_ceil(64).max(1)]];
        while let words = levels[levels.len() - 1].len()
            && words > 1
        {
            levels.push(vec![0; words.div_ceil(64)]);
        }
        Bits(levels)
    }

    fn set(&mut self, mut at: usize) {
        for level in &mut self.0 {
            let word = &mut level[at / 64];
            let was_empty = *word == 0;
            *word |= 1 << (at % 64);
            if !was_empty {
                break;
            }
            at /= 64;
        }
    }

    fn clear(&mut self, mut at: usize) {
        for level in &mut self.0 {
            let word = &mut level[at / 64];
            *word &= !(1 << (at % 64));
            if *word != 0 {
                break;
            }
            at /= 64;
        }
    }

    /// The closest bit after this one that's set, or the one before it.
    fn beside(&self, mut at: usize, is_after: bool) -> Option<usize> {
        let closest = |word: u64| if is_after { word.trailing_zeros() } else { 63 - word.leading_zeros() } as usize;
        for (depth, level) in self.0.iter().enumerate() {
            let own = 1u64 << (at % 64);
            let word = level[at / 64] & if is_after { !(own | (own - 1)) } else { own - 1 };
            if word != 0 {
                let found = at / 64 * 64 + closest(word);
                return Some(self.0[..depth].iter().rev().fold(found, |word, level| word * 64 + closest(level[word])));
            }
            at /= 64;
        }
        None
    }

    /// The one with this many others before it.
    fn select(&self, mut before: usize) -> usize {
        for (number, word) in self.0[0].iter().enumerate() {
            let count = word.count_ones() as usize;
            if before < count {
                let left = (0..before).fold(*word, |word, _| word & (word - 1));
                return number * 64 + left.trailing_zeros() as usize;
            }
            before -= count;
        }
        unreachable!("there are more of them")
    }
}

// ---- Frames ----

/// What a thread knows about the frame of the last row that it looked at.
pub struct InFrame<'a> {
    frame: Frame,
    /// The rows of the frame. If something in the middle is excluded, it has several parts.
    parts: Vec<Range<usize>>,
    _reservation: Reservation<'a>,
}

enum Frame {
    Sorted(Sorted),
    Different(i64),
    Counted(Counted),
}

impl<'a> InFrame<'a> {
    pub fn new(of: &OfFrame, known: &Known, memory: &'a QueryMemory) -> Result<InFrame<'a>> {
        let (bytes, frame) = match (&known.values, of) {
            (Values::Sorted { sorted, .. }, OfFrame::Ranked(ranks)) => (sorted.len() / 8, Frame::Sorted(Sorted::new(sorted.len(), ranks))),
            (Values::First(first), _) => (first.len() * size_of::<u32>(), Frame::Counted(Counted { counts: vec![0; first.len()], different: 0 })),
            _ => (0, Frame::Different(0)),
        };
        Ok(InFrame { frame, parts: vec![], _reservation: memory.reserve(bytes)? })
    }

    /// Whether it can go on with these frames.
    pub fn is_before(&self, parts: &[Vec<[u64; 2]>]) -> bool {
        self.parts.iter().zip(parts).all(|(own, frames)| own.start <= frames[0][0] as usize && own.end <= frames[0][1] as usize)
    }

    /// Adds the numbers for the frames of some rows, one after the other. For each part of a frame, there's a list.
    pub fn go_on(&mut self, known: &Known, parts: &[Vec<[u64; 2]>], output: &mut Vec<i64>) {
        self.parts.resize(parts.len(), 0..0);
        match (&mut self.frame, &known.values) {
            (Frame::Sorted(frame), Values::Sorted { places, sorted }) => slide(frame, places, &mut self.parts, parts, |frame| frame.write(sorted, output)),
            (Frame::Counted(frame), Values::First(first)) => slide(frame, first, &mut self.parts, parts, |frame| output.push(frame.different)),
            (Frame::Different(different), Values::Neighbors(neighbors)) => count_different(different, neighbors, &mut self.parts[0], &parts[0], output),
            _ => unreachable!("they are about the same"),
        }
    }
}

/// The rows from the first number to before the second one.
fn rows_of([start, end]: [u64; 2]) -> Range<usize> {
    start as usize..end.max(start) as usize
}

fn count_different(different: &mut i64, neighbors: &[[u32; 2]], own: &mut Range<usize>, frames: &[[u64; 2]], output: &mut Vec<i64>) {
    for frame in frames {
        let new = rows_of(*frame);
        let leaving = &neighbors[own.start..own.end.min(new.start).max(own.start)];
        *different -= leaving.iter().filter(|[_, next]| *next as usize >= own.end).count() as i64;
        let coming = &neighbors[own.end.max(new.start)..new.end.max(own.end)];
        *different += coming.iter().filter(|[before, _]| *before as usize <= new.start).count() as i64;
        output.push(*different);
        *own = new;
    }
}

/// What rows are added to and taken away from.
trait Places {
    fn add(&mut self, place: usize);
    fn remove(&mut self, place: usize);

    fn add_all(&mut self, places: &[u32]) {
        places.iter().filter(|place| **place != NONE).for_each(|place| self.add(*place as usize));
    }
}

fn slide<P: Places>(frame: &mut P, places: &[u32], own: &mut [Range<usize>], parts: &[Vec<[u64; 2]>], mut done: impl FnMut(&mut P)) {
    for row in 0..parts[0].len() {
        // A row can go from one part to another one, so all of them have to leave first.
        for (own, part) in own.iter().zip(parts) {
            let leaving = &places[own.start..own.end.min(rows_of(part[row]).start).max(own.start)];
            leaving.iter().filter(|place| **place != NONE).for_each(|place| frame.remove(*place as usize));
        }
        for (own, part) in own.iter_mut().zip(parts) {
            let new = rows_of(part[row]);
            frame.add_all(&places[own.end.max(new.start)..new.end.max(own.end).max(new.start)]);
            *own = new;
        }
        done(frame);
    }
}

/// How often each value is there.
struct Counted {
    counts: Vec<u32>,
    different: i64,
}

impl Places for Counted {
    fn add(&mut self, place: usize) {
        self.counts[place] += 1;
        self.different += (self.counts[place] == 1) as i64;
    }

    fn remove(&mut self, place: usize) {
        self.counts[place] -= 1;
        self.different -= (self.counts[place] == 0) as i64;
    }
}

struct Sorted {
    bits: Bits,
    count: usize,
    ranks: Vec<Rank>,
    /// For each rank, a bit, and how many come before it. It only goes to the right one once that's needed. Means nothing if there are no values.
    pointers: Vec<(usize, usize)>,
}

impl Sorted {
    fn new(values: usize, ranks: &[Rank]) -> Sorted {
        Sorted { bits: Bits::new(values), count: 0, ranks: ranks.to_vec(), pointers: ranks.iter().filter(|rank| rank.is_value()).map(|_| (0, 0)).collect() }
    }

    fn write(&mut self, sorted: &[i64], output: &mut Vec<i64>) {
        let Sorted { bits, count, ranks, pointers } = self;
        output.push(*count as i64);
        if *count == 0 {
            return output.resize(output.len() + ranks.len(), 0);
        }
        let mut pointers = pointers.iter_mut();
        for rank in ranks {
            if !rank.is_value() {
                output.push(rank.distance(*count).to_bits() as i64);
                continue;
            }
            let (at, before) = pointers.next().expect("there's one for each");
            let wanted = rank.row(*count);
            while *before != wanted {
                let is_after = *before < wanted;
                *at = bits.beside(*at, is_after).expect("there are enough values");
                *before = if is_after { *before + 1 } else { *before - 1 };
            }
            output.push(sorted[*at]);
        }
    }
}

impl Places for Sorted {
    fn add(&mut self, place: usize) {
        self.bits.set(place);
        self.count += 1;
        for (at, before) in &mut self.pointers {
            if self.count == 1 {
                (*at, *before) = (place, 0);
            } else {
                *before += (place < *at) as usize;
            }
        }
    }

    fn remove(&mut self, place: usize) {
        self.bits.clear(place);
        self.count -= 1;
        if self.count == 0 {
            return;
        }
        for (at, before) in &mut self.pointers {
            if place != *at {
                *before -= (place < *at) as usize;
            } else if let Some(next) = self.bits.beside(place, true) {
                *at = next;
            } else {
                *at = self.bits.beside(place, false).expect("there's another one");
                *before -= 1;
            }
        }
    }

    fn add_all(&mut self, places: &[u32]) {
        let places = places.iter().filter(|place| **place != NONE).map(|place| *place as usize);
        // With this many, it's faster to look for the quantiles once at the end.
        if places.size_hint().1.is_none_or(|most| most < 64.max(self.bits.0[0].len())) {
            return places.for_each(|place| self.add(place));
        }
        for place in places {
            self.bits.set(place);
            self.count += 1;
        }
        if self.count > 0 {
            for ((at, before), rank) in self.pointers.iter_mut().zip(self.ranks.iter().filter(|rank| rank.is_value())) {
                *before = rank.row(self.count);
                *at = self.bits.select(*before);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::Fraction;

    /// Compares random frames with what's found by looking at all of their rows.
    #[test]
    fn random_frames() {
        for seed in random::seeds("FRAMES_SEED", "FRAMES_COUNT", 200) {
            let mut state = seed;
            let mut random = |below: usize| (random::next(&mut state) % below as u64) as usize;
            let most = [5, 100, 3000, 20_000][random(4)];
            let (rows, different) = (1 + random(most), [1, 3, 50, 1_000_000][random(4)]);
            let is_text = random(3) == 0;
            let texts: Vec<Vec<u8>> = (0..different.min(100)).map(|number| [format!("{number}").into_bytes(), vec![b'x'; 20 * (number % 2)], vec![0; compiler::TEXT_SLACK]].concat()).collect();
            let nulls = [1, 2, 10][random(3)];
            let mut numbers = vec![];
            let values: Vec<Option<i64>> = (0..rows).map(|_| {
                let value = (random(nulls + 1) != 0).then(|| random(texts.len().max(if is_text { 0 } else { different })) as i64 - if is_text { 0 } else { 500 });
                match value {
                    Some(value) if is_text => {
                        let text = &texts[value as usize];
                        let text = Bytes::new(&text[..text.len() - compiler::TEXT_SLACK]);
                        numbers.extend([text.first as i64, text.rest as i64, 1]);
                    }
                    Some(value) => numbers.extend([value, 1]),
                    // Whatever is there makes no difference.
                    None => numbers.extend(&[7, 0, 0][3 - Records::size(is_text)..]),
                }
                value
            }).collect();
            let count = 1 + random(3);
            // Each end moves on by a few rows, or by many.
            let step = [1, 2, 5, 1 + rows / 10][random(4)];
            let (first, threads) = (random(rows), random(4));
            let mut ends = vec![[first; 2]; count];
            let frames: Vec<Vec<[u64; 2]>> = {
                let mut parts = vec![vec![]; count];
                for _ in 0..rows.min(300) {
                    // Parts come one after the other. So the last end moves first.
                    let mut most = rows;
                    for (part, ends) in parts.iter_mut().zip(&mut ends).rev() {
                        ends[1] = most.min(ends[1] + random(step + 1)).max(ends[1]);
                        ends[0] = ends[1].min(ends[0] + random(step + 1)).max(ends[0]);
                        part.push(ends.map(|end| end as u64));
                        most = ends[0];
                    }
                }
                parts
            };
            let fraction = |random: &mut dyn FnMut(usize) -> usize| Fraction::new(random(11) as u64, 10).unwrap();
            let ranks: Vec<Rank> = (0..1 + random(4)).map(|_| [Rank::Below, Rank::Above, Rank::Between, Rank::First, Rank::Last][random(5)](fraction(&mut random))).collect();
            let of = if is_text || random(2) == 0 { OfFrame::Different { is_text } } else { OfFrame::Ranked(ranks.clone()) };

            let (memory, cancel) = (QueryMemory::new(1 << 30), Cancel::default());
            let known = Known::new(&of, Records { numbers: &numbers, is_text }, count > 1, (threads > 0).then_some((threads, &cancel)), &memory).unwrap();
            let mut found = vec![];
            let mut frame = InFrame::new(&of, &known, &memory).unwrap();
            for start in (0..frames[0].len()).step_by(100) {
                // As if other threads did some of them.
                if random(3) == 0 {
                    continue;
                }
                let frames: Vec<Vec<[u64; 2]>> = frames.iter().map(|part| part[start..part.len().min(start + 100)].to_vec()).collect();
                assert!(frame.is_before(&frames));
                found.clear();
                frame.go_on(&known, &frames, &mut found);
                let expected: Vec<i64> = (0..frames[0].len()).flat_map(|row| {
                    let mut inside: Vec<i64> = frames.iter().flat_map(|part| values[rows_of(part[row])].iter().flatten().copied()).collect();
                    inside.sort_unstable();
                    let count = inside.len();
                    if let OfFrame::Ranked(ranks) = &of {
                        let number = |rank: &Rank| if count == 0 { 0 } else if rank.is_value() { inside[rank.row(count)] } else { rank.distance(count).to_bits() as i64 };
                        return [count as i64].into_iter().chain(ranks.iter().map(number)).collect();
                    }
                    inside.dedup();
                    vec![inside.len() as i64]
                }).collect();
                assert_eq!(found, expected, "seed {seed}, from row {start} on, with {} parts and {of:?}", frames.len());
            }
        }
    }
}
