//! Finds the values at some places of each group, for medians and other quantiles. Rows are sorted by the keys of their group, and then by the value.
//!
//! Only a few of them have to be sorted for that. If a group is larger than a part, most of its parts have nothing but rows of this group, and
//! it's enough to count these:
//!
//! ```text
//! part 1        part 2     part 3     part 4        part 5
//! a a b b c c | c c c c | c c c c | c c c d d e | e f g ...
//!  ↑   ↑                    ↑          ↑              the middle of c is in part 3, so part 2 is never sorted
//! ```
//!
//! 1. Parts with several groups are sorted. What's needed of groups that are completely inside is found right away. The rows of the first and
//!    the last group are kept, because these can continue in other parts.
//! 2. Now it's known how large all groups are, and which other parts have something that's needed. Only these are sorted as well.
//!
//! If all rows are one group, they don't even have to be moved to parts. Two numbers from a sample are almost certainly on both sides of the middle, and
//! only the few rows between them are sorted. With few groups, each of them has two such numbers. For several quantiles, there are as many ranges.

use super::{
    NO_SORT_STATE, SortOptions, Sorted, Sorting, Task,
    groups::{Groups, Rows},
    output, run, with_tasks,
};
use crate::{
    Result,
    rows::{Chunk, Results},
    schedule::{Cancel, in_parallel},
    sink::GroupKernel,
};
use compiler::{GroupBounds, KeyEnd, Order, Rank, SortState, Sorter};
use std::{collections::HashMap, ops::Range};

/// What's needed of each group. The first rank is always about a value.
pub struct Quantiles<'a> {
    pub ranks: &'a [Rank],
    /// Whether each value only counts once.
    pub is_distinct: bool,
    /// Which numbers of a row in the result are the value.
    pub value: Range<usize>,
    /// Which part of a row belongs to the group.
    pub group: KeyEnd,
}

/// What all steps need. The memory is for longer than that.
struct Finder<'a, 'm> {
    of: &'a Quantiles<'a>,
    shared: &'a Results<'m>,
    order: &'a Order,
    options: &'a SortOptions,
    /// Turns sorted rows into those of the result.
    kernel: GroupKernel<'a>,
    /// The ranks that are about a value.
    values: Vec<Rank>,
    /// The numbers of their rows in groups with 0, 1, 2, ... rows.
    in_small: Vec<usize>,
    threads: usize,
    cancel: &'a Cancel,
}

/// How large groups can be so that the places of their ranks are only calculated once.
const SMALL: usize = 256;

/// What was found of some groups: a row for each rank that's about a value, or a pair for it if rows are large. For the other ranks, there's how far it is.
#[derive(Default)]
struct Found {
    rows: Vec<i64>,
    distances: Vec<f64>,
}

/// A row that's needed of a group.
#[derive(Clone, Copy)]
enum Needed<T> {
    Known(T),
    /// The one with this number among all sorted rows.
    At(usize),
}

/// One row for each group, in no particular order. See [`with_tasks`] for `chunks`.
pub fn ranks<'a>(shared: &Results<'a>, order: &Order, of: &Quantiles, options: &SortOptions, (chunks, keep): (Vec<Chunk<'a>>, Option<&mut Vec<Chunk<'a>>>), threads: usize, cancel: &Cancel) -> Result<Vec<Chunk<'a>>> {
    let values: Vec<Rank> = of.ranks.iter().copied().filter(|rank| rank.is_value()).collect();
    let in_small = (0..SMALL).flat_map(|count| values.iter().map(move |rank| if count == 0 { 0 } else { rank.row(count) })).collect();
    let finder = Finder { of, shared, order, options, kernel: GroupKernel::new(&order.output), values, in_small, threads, cancel };
    let KeyEnd { bits, texts } = of.group;
    if texts == 0 && !of.is_distinct && order.texts.is_empty() {
        let found = match bits {
            0 if order.words == 1 => finder.of_all(&chunks)?,
            1..=MOST_GROUP_BITS if order.words <= 2 && order.key_bits <= bits + 64 => finder.of_few(bits, &chunks)?,
            _ => None,
        };
        if let Some(found) = found {
            return found.iter().map(|found| finder.finish(found, false)).collect();
        }
    }
    with_tasks(shared, order, options, (chunks, keep), threads, cancel, |tasks| finder.find(tasks))
}

impl<'m> Finder<'_, 'm> {
    /// The rows of the result for some groups.
    fn finish(&self, found: &Found, are_pairs: bool) -> Result<Chunk<'m>> {
        let sorted = if are_pairs { Sorted::Pairs(&found.rows) } else { Sorted::Rows(&found.rows) };
        let rows = output(self.shared, &self.kernel, sorted, self.order.words, 0..usize::MAX)?;
        if self.of.ranks.len() == 1 {
            return Ok(rows);
        }
        let (width, value) = (self.shared.query.width, &self.of.value);
        let of_group = width * self.values.len();
        let new_width = width + (self.values.len() - 1) * value.len() + self.of.ranks.len() - self.values.len();
        let mut all = Chunk::new(rows.numbers.len() / of_group * new_width, self.shared.memory)?;
        let mut distances = found.distances.iter();
        for rows in rows.numbers.chunks_exact(of_group) {
            all.numbers.extend_from_slice(&rows[..width]);
            let mut others = rows.chunks_exact(width).skip(1);
            for rank in &self.of.ranks[1..] {
                if rank.is_value() {
                    all.numbers.extend_from_slice(&others.next().expect("each of them has a row")[value.clone()]);
                } else {
                    all.numbers.push(distances.next().expect("each of them has one").to_bits() as i64);
                }
            }
        }
        Ok(all)
    }

    /// The numbers of the rows that are needed of a group with this many, one for each rank that's about a value. `buffer` is room for them.
    fn places<'b>(&'b self, count: usize, buffer: &'b mut Vec<usize>) -> &'b [usize] {
        let ranks = self.values.len();
        if count < SMALL {
            return &self.in_small[count * ranks..][..ranks];
        }
        buffer.clear();
        buffer.extend(self.values.iter().map(|rank| rank.row(count)));
        buffer
    }

    fn add_distances(&self, count: usize, distances: &mut Vec<f64>) {
        if self.values.len() < self.of.ranks.len() {
            distances.extend(self.of.ranks.iter().filter(|rank| !rank.is_value()).map(|rank| rank.distance(count)));
        }
    }
}

// ---- With a sample ----

/// How many rows the sample has, and how many of these are on each side between the place of a rank and the numbers that are chosen. That's at least four times
/// as far as usual from where that place is among all rows.
const SAMPLE: usize = 1 << 14;
const AROUND: usize = 256;

/// With about 8,000 groups, it's still 1.6 times faster than moving 10M rows to parts. Each thread needs 64 bytes for each group and range.
const MOST_GROUP_BITS: usize = 13;
/// How many rows the sample has for each group that's possible, and out of how many rows it takes at most one.
const SAMPLES_OF_GROUP: usize = 512;
const LEAST_STEP: usize = 8;

/// How many ranges a group can have. Each of them goes through all rows once more, and sorting takes about ten times as long as that.
const MOST_RANGES: usize = 8;

/// A range of values, and how many are smaller, and in between.
#[derive(Clone, Copy)]
struct Counted {
    least: u64,
    largest: u64,
    smaller: usize,
    between: usize,
}

/// Ranges that almost certainly have the values with some ranks, going by a sample. They don't overlap. `around` says how many numbers of the sample there should be
/// on each side, given which part of it comes before. Also returns how many numbers of the sample would be kept.
fn ranges(sample: &mut [u64], ranks: &[Rank], around: impl Fn(f64) -> usize) -> (Vec<(u64, u64)>, usize) {
    let mut parts: Vec<f64> = ranks.iter().map(|rank| rank.part()).collect();
    parts.sort_unstable_by(f64::total_cmp);
    parts.dedup();
    // Looking for a few numbers takes less than sorting.
    let is_sorted = parts.len() > 3;
    if is_sorted {
        sample.sort_unstable();
    }
    let count = sample.len();
    let mut number = |at: usize| if is_sorted { sample[at] } else { *sample.select_nth_unstable(at).1 };
    let mut ranges: Vec<(u64, u64)> = vec![];
    for part in parts {
        let (middle, around) = ((part * count as f64) as usize, around(part));
        let least = middle.checked_sub(around).map_or(0, &mut number);
        let largest = if middle + around < count { number(middle + around) } else { u64::MAX };
        match ranges.last_mut() {
            Some((_, before)) if least <= *before => *before = largest,
            _ => ranges.push((least, largest)),
        }
    }
    let kept = |(least, largest): &(u64, u64)| if least < largest { sample.iter().filter(|number| (*least..=*largest).contains(number)).count() } else { 0 };
    let inside = ranges.iter().map(kept).sum();
    (ranges, inside)
}

impl Finder<'_, '_> {
    /// If there's only one group, whose rows have a single word. `None` if that's not worth it, or if the sample was unusual.
    fn of_all(&self, chunks: &[Chunk]) -> Result<Option<Vec<Found>>> {
        let Finder { shared, options, .. } = self;
        let count: usize = chunks.iter().map(|chunk| chunk.numbers.len()).sum();
        if count <= options.part_size.max(2 * SAMPLE) {
            return Ok(None);
        }
        let (step, mut before) = (count / SAMPLE, 0usize);
        let mut sample: Vec<u64> = vec![];
        for chunk in chunks {
            let first = before.next_multiple_of(step) - before;
            sample.extend(chunk.numbers.iter().skip(first).step_by(step).map(|word| *word as u64));
            before += chunk.numbers.len();
        }
        let (ranges, inside) = ranges(&mut sample, &self.values, |_| AROUND);
        if ranges.len() > MOST_RANGES || inside > sample.len() / 2 {
            return Ok(None);
        }

        let pieces = chunks.iter().flat_map(|chunk| chunk.numbers.chunks(options.part_size));
        let start = || Ok((Chunk::new(options.part_size + 1, shared.memory)?, vec![vec![]; ranges.len()], vec![[0; 2]; ranges.len()]));
        let found = in_parallel(self.threads, pieces, self.cancel, start, |(buffer, kept, counts), rows| {
            for (((least, largest), kept), [smaller, between]) in ranges.iter().zip(kept).zip(counts) {
                let mut state = SortState { least: *least, largest: *largest, output: buffer.numbers.as_mut_ptr().cast(), ..NO_SORT_STATE };
                unsafe {
                    run(Sorter::KeepBetween, rows, 1, &mut state);
                    buffer.numbers.set_len(state.output.offset_from(buffer.numbers.as_ptr().cast()) as usize);
                }
                *smaller += state.smaller as usize;
                *between += buffer.numbers.len();
                // If they are all the same, one is enough.
                if least < largest {
                    kept.extend_from_slice(&buffer.numbers);
                }
            }
            Ok(())
        })?;
        let counted: Vec<Counted> = ranges.iter().enumerate().map(|(number, (least, largest))| {
            let sum = |which: usize| found.iter().map(|(_, _, counts)| counts[number][which]).sum();
            Counted { least: *least, largest: *largest, smaller: sum(0), between: sum(1) }
        }).collect();

        // The ranges are in order, so all of their rows can be sorted at once.
        let mut wanted: Vec<Needed<u64>> = vec![];
        for place in self.values.iter().map(|rank| rank.row(count)) {
            let Some(number) = counted.iter().position(|range| range.contains(place)) else { return Ok(None) };
            let range = counted[number];
            let sorted_before: usize = counted[..number].iter().map(|range| range.kept()).sum();
            wanted.push(if range.kept() == 0 { Needed::Known(range.least) } else { Needed::At(sorted_before + place - range.smaller) });
        }
        let mut chunk = Chunk::new(counted.iter().map(|range| range.kept()).sum(), shared.memory)?;
        found.into_iter().for_each(|(_, kept, _)| kept.iter().for_each(|kept| chunk.numbers.extend(kept)));
        let mut places: Vec<usize> = wanted.iter().filter_map(|row| if let Needed::At(place) = row { Some(*place) } else { None }).collect();
        places.sort_unstable();
        places.dedup();
        let rows = if places.is_empty() {
            HashMap::new()
        } else {
            let some = |start: usize, rows: usize| places.iter().copied().filter(move |place| (start..start + rows).contains(place)).collect::<Vec<_>>();
            with_tasks(shared, self.order, options, (vec![chunk], None), self.threads, self.cancel, |tasks| {
                self.sorted(tasks.into_iter().map(|task| (some(task.start, task.rows.len()), task)).filter(|(places, _)| !places.is_empty()).collect())
            })?
        };
        let row = |row: &Needed<u64>| match row {
            Needed::Known(value) => *value as i64,
            Needed::At(place) => rows[place][0],
        };
        let mut all = Found { rows: wanted.iter().map(row).collect(), distances: vec![] };
        self.add_distances(count, &mut all.distances);
        Ok(Some(vec![all]))
    }

    /// The same for a few groups, whose number is in the first bits of a row. The value comes right after that. `None` also if too many rows would be left.
    fn of_few(&self, bits: usize, chunks: &[Chunk]) -> Result<Option<Vec<Found>>> {
        let Finder { shared, options, .. } = self;
        let words = self.order.words;
        let count = chunks.iter().map(|chunk| chunk.numbers.len()).sum::<usize>() / words;
        if count * words <= options.part_size {
            return Ok(None);
        }
        let split = |row: &[i64]| {
            let (first, second) = (row[0] as u64, row.get(1).map_or(0, |word| *word as u64));
            ((first >> (64 - bits)) as usize, first << bits | second >> (64 - bits))
        };
        let (step, mut before) = ((count / (SAMPLES_OF_GROUP << bits)).max(LEAST_STEP), 0usize);
        let mut samples: Vec<Vec<u64>> = vec![vec![]; 1 << bits];
        for chunk in chunks {
            let first = before.next_multiple_of(step) - before;
            for row in chunk.numbers.chunks_exact(words).skip(first).step_by(step) {
                let (group, value) = split(row);
                samples[group].push(value);
            }
            before += chunk.numbers.len() / words;
        }
        let mut left = 0;
        let of_groups: Vec<Vec<(u64, u64)>> = samples.into_iter().map(|mut sample| {
            let count = sample.len();
            // Five times as far as usual from where the place among all rows is.
            let (ranges, inside) = ranges(&mut sample, &self.values, |part| (25.0 * count as f64 * part * (1.0 - part)).sqrt() as usize + 2);
            left += inside;
            ranges
        }).collect();
        let most_ranges = of_groups.iter().map(Vec::len).max().expect("there's at least one group");
        if most_ranges > MOST_RANGES || left * step > count / 2 {
            return Ok(None);
        }
        // For each of the times that it goes through all rows, one range of each group. Some have fewer of them.
        let bounds = |number: usize| of_groups.iter().map(move |ranges| {
            let (least, largest) = ranges.get(number).copied().unwrap_or((u64::MAX, u64::MAX));
            // If they are all the same, one is enough.
            GroupBounds { least, range: largest - least, keeps: (least < largest) as u64, ..GroupBounds::default() }
        });
        let bounds: Vec<Vec<GroupBounds>> = (0..most_ranges).map(|number| bounds(number).collect()).collect();

        let piece_size = options.part_size.next_multiple_of(words);
        let pieces = chunks.iter().flat_map(|chunk| chunk.numbers.chunks(piece_size));
        let start = || Ok((Chunk::new(piece_size + words, shared.memory)?, bounds.clone(), vec![vec![vec![]; 1 << bits]; most_ranges], vec![]));
        let found = in_parallel(self.threads, pieces, self.cancel, start, |(buffer, bounds, kept, reservations), rows| {
            for (groups, kept) in bounds.iter_mut().zip(kept) {
                let mut state = SortState { groups: groups.as_mut_ptr(), output: buffer.numbers.as_mut_ptr().cast(), ..NO_SORT_STATE };
                unsafe {
                    run(Sorter::KeepBetweenInGroups { words, bits }, rows, words, &mut state);
                    buffer.numbers.set_len(state.output.offset_from(buffer.numbers.as_ptr().cast()) as usize);
                }
                reservations.push(shared.memory.reserve(buffer.numbers.len() / words * size_of::<u64>())?);
                for row in buffer.numbers.chunks_exact(words) {
                    let (group, value) = split(row);
                    kept[group].push(value);
                }
            }
            Ok(())
        })?;

        let start = || Ok((Found::default(), vec![], true));
        let results = in_parallel(self.threads, 0..1usize << bits, self.cancel, start, |(all, buffer, is_known), group| {
            let sum = |number: usize, of: fn(&GroupBounds) -> u64| found.iter().map(|(_, bounds, ..)| of(&bounds[number][group]) as usize).sum::<usize>();
            let rows = sum(0, |group| group.rows);
            if rows == 0 {
                return Ok(());
            }
            let counted: Vec<Counted> = of_groups[group].iter().enumerate().map(|(number, (least, largest))| {
                Counted { least: *least, largest: *largest, smaller: sum(number, |group| group.smaller), between: sum(number, |group| group.between) }
            }).collect();
            let mut values: Vec<Option<Vec<u64>>> = vec![None; counted.len()];
            for place in self.places(rows, buffer) {
                let Some(number) = counted.iter().position(|range| range.contains(*place)) else {
                    *is_known = false;
                    return Ok(());
                };
                let range = counted[number];
                let value = if range.kept() == 0 { range.least } else {
                    let values = values[number].get_or_insert_with(|| found.iter().flat_map(|(_, _, kept, _)| &kept[number][group]).copied().collect());
                    *values.select_nth_unstable(place - range.smaller).1
                };
                all.rows.push(((group as u64) << (64 - bits) | value >> bits) as i64);
                all.rows.extend((words == 2).then_some((value << (64 - bits)) as i64));
            }
            self.add_distances(rows, &mut all.distances);
            Ok(())
        })?;
        Ok(results.iter().all(|(_, _, is_known)| *is_known).then(|| results.into_iter().map(|(found, ..)| found).collect()))
    }
}

impl Counted {
    /// Whether the row with this number, out of all sorted ones, is in the range.
    fn contains(&self, place: usize) -> bool {
        (self.smaller..self.smaller + self.between).contains(&place)
    }

    /// How many values are kept.
    fn kept(&self) -> usize {
        if self.least < self.largest { self.between } else { 0 }
    }
}

// ---- By sorting ----

/// Some neighboring rows of a group, which is all that its part has of it.
enum Piece {
    /// Copies of them, in order. Pointers wouldn't do, because parts that are too large are split again, into memory that only exists for that long.
    Sorted(Vec<i64>),
    /// All rows of a task, by its number.
    Task { number: usize, rows: usize },
}

/// What a part has at its start or end, or all of it.
struct Edge {
    /// The part, and where in there it is.
    place: (usize, usize),
    /// Any row of the group.
    row: Vec<i64>,
    piece: Piece,
}

/// Only keeps the first of several rows with the same value.
fn without_repeats(rows: Rows, groups: &Groups) -> Vec<i64> {
    let is_new = |number: &usize| *number == 0 || !groups.same_value(rows.row(number - 1), rows.row(*number));
    (0..rows.len()).filter(is_new).flat_map(|number| rows.some(number..number + 1)).copied().collect()
}

impl<'m> Finder<'_, 'm> {
    /// Sorts these tasks, and returns copies of the rows with these numbers. They are the places among all sorted rows, in order.
    fn sorted(&self, tasks: Vec<(Vec<usize>, Task)>) -> Result<HashMap<usize, Vec<i64>>> {
        let start = || Ok((Sorting::new(self.order, self.options, self.shared.memory), vec![]));
        let found = in_parallel(self.threads.min(tasks.len()), tasks.into_iter(), self.cancel, start, |(sorting, found), (places, task)| {
            let is_wanted = |start: usize, rows: usize| places[places.partition_point(|place| *place < start)..].first().is_some_and(|place| *place < start + rows);
            sorting.run(task, &is_wanted, &mut |start, sorted| {
                let rows = Rows::new(&sorted, self.order.words);
                let here = places.iter().filter(|place| (start..start + rows.len()).contains(place));
                found.extend(here.map(|place| (*place, rows.row(place - start).to_vec())));
                Ok(())
            })
        })?;
        Ok(found.into_iter().flat_map(|(_, found)| found).collect())
    }

    fn find(&self, tasks: Vec<Task>) -> Result<Vec<Chunk<'m>>> {
        let KeyEnd { bits, texts } = self.of.group;
        let (groups, is_distinct) = (&Groups { order: self.order, bits, texts }, self.of.is_distinct);
        let words = self.order.words;
        let are_pairs = words > compiler::MOST_WORDS_TO_MOVE;
        let threads = self.threads.min(tasks.len());
        let start = || Ok((Sorting::new(self.order, self.options, self.shared.memory), vec![], vec![], vec![]));
        type OfThread<'s, 'm, 't> = (Sorting<'s>, Vec<Chunk<'m>>, Vec<Edge>, Vec<(usize, Task<'t>)>);
        let found: Vec<OfThread> = in_parallel(threads, tasks.into_iter().enumerate(), self.cancel, start, |(sorting, results, edges, left), (number, task)| {
            let rows = task.rows.len() / words;
            if !is_distinct && groups.all_same(task.rows, words) {
                edges.push(Edge { place: (task.start, 0), row: task.rows[..words].to_vec(), piece: Piece::Task { number, rows } });
                left.push((number, task));
                return Ok(());
            }
            let place = task.start;
            // It can come in several pieces, and groups can continue from one to the next one.
            sorting.run(task, &|_, _| true, &mut |start, sorted| {
                let kept;
                let mut rows = Rows::new(&sorted, words);
                if is_distinct {
                    kept = without_repeats(rows, groups);
                    rows = rows.replaced(&kept);
                }
                let (mut found, mut buffer) = (Found::default(), vec![]);
                let mut at = 0;
                while at < rows.len() {
                    let end = rows.end_of_group(at, groups);
                    if at == 0 || end == rows.len() {
                        edges.push(Edge { place: (start.max(place), at), row: rows.row(at).to_vec(), piece: Piece::Sorted((at..end).flat_map(|row| rows.row(row)).copied().collect()) });
                    } else {
                        self.places(end - at, &mut buffer).iter().for_each(|place| found.rows.extend_from_slice(rows.some(at + place..at + place + 1)));
                        self.add_distances(end - at, &mut found.distances);
                    }
                    at = end;
                }
                if !found.rows.is_empty() {
                    results.push(self.finish(&found, are_pairs)?);
                }
                Ok(())
            })
        })?;

        // Puts together what belongs to the same group.
        let (mut results, mut edges, mut left) = (vec![], vec![], vec![]);
        for (_, more_results, more_edges, more_left) in found {
            results.extend(more_results);
            edges.extend(more_edges);
            left.extend(more_left);
        }
        edges.sort_by_key(|edge| edge.place);
        // As many of them for each group as there are ranks about values.
        let mut wanted: Vec<Needed<&[i64]>> = vec![];
        let (mut distances, mut buffer) = (vec![], vec![]);
        // For each task that is left, the places of the rows that are needed of it.
        let mut in_tasks: HashMap<usize, Vec<usize>> = HashMap::new();
        for group in edges.chunk_by_mut(|a, b| groups.same(&a.row, &b.row)) {
            if is_distinct {
                // A value can go on in the next part, and also fill several of them.
                let mut last: Option<Vec<i64>> = None;
                for edge in group.iter_mut() {
                    let Piece::Sorted(numbers) = &mut edge.piece else { unreachable!("all of them are sorted") };
                    if last.as_ref().is_some_and(|last| groups.same_value(last, &numbers[..words])) {
                        numbers.drain(..words);
                    }
                    if !numbers.is_empty() {
                        last = Some(numbers[numbers.len() - words..].to_vec());
                    }
                }
            }
            let group: &[Edge] = group;
            let count = |edge: &Edge| match &edge.piece {
                Piece::Sorted(numbers) => numbers.len() / words,
                Piece::Task { rows, .. } => *rows,
            };
            let rows = group.iter().map(count).sum();
            for place in self.places(rows, &mut buffer) {
                let (mut rest, mut edges) = (*place, group.iter());
                let edge = loop {
                    let edge = edges.next().expect("the group has that many rows");
                    if rest < count(edge) {
                        break edge;
                    }
                    rest -= count(edge);
                };
                wanted.push(match &edge.piece {
                    Piece::Sorted(numbers) => Needed::Known(&numbers[rest * words..][..words]),
                    Piece::Task { number, .. } => {
                        let place = edge.place.0 + rest;
                        in_tasks.entry(*number).or_default().push(place);
                        Needed::At(place)
                    }
                });
            }
            self.add_distances(rows, &mut distances);
        }
        if wanted.is_empty() {
            return Ok(results);
        }
        let tasks = left.into_iter().filter_map(|(number, task)| {
            let mut places = in_tasks.remove(&number)?;
            places.sort_unstable();
            Some((places, task))
        });
        let sorted = self.sorted(tasks.collect())?;
        let mut rows = vec![];
        for row in wanted {
            let row = match &row {
                Needed::Known(row) => row,
                Needed::At(place) => &sorted[place][..],
            };
            if are_pairs { rows.extend([row[0], row.as_ptr() as i64]) } else { rows.extend_from_slice(row) }
        }
        results.push(self.finish(&Found { rows, distances }, are_pairs)?);
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::Fraction;

    #[test]
    fn ranges_of_a_sample() {
        let of = |parts: &[f64], sample: &[u64], around: usize| {
            let ranks: Vec<Rank> = parts.iter().map(|part| Rank::First(Fraction::of_float(*part).unwrap())).collect();
            ranges(&mut sample.iter().rev().copied().collect::<Vec<_>>(), &ranks, |_| around)
        };
        let numbers: Vec<u64> = (0..100).map(|number| number * 10).collect();
        assert_eq!(of(&[0.5], &numbers, 3), (vec![(470, 530)], 7));
        assert_eq!(of(&[0.5, 0.2, 0.5], &numbers, 3), (vec![(170, 230), (470, 530)], 14));
        assert_eq!(of(&[0.5, 0.52, 0.9, 0.95], &numbers, 3), (vec![(470, 550), (870, 980)], 21));
        // There's nothing in the sample that's certainly before or after these.
        assert_eq!(of(&[0.0, 1.0], &numbers, 3), (vec![(0, 30), (970, u64::MAX)], 7));
        assert_eq!(of(&[0.5], &[], 3), (vec![(0, u64::MAX)], 0));
        // One value is enough if all are the same.
        assert_eq!(of(&[0.5], &[7; 100], 3), (vec![(7, 7)], 0));
        assert_eq!(of(&[0.1, 0.5, 0.9, 1.0], &[7; 100], 3), (vec![(7, u64::MAX)], 100));
    }
}
