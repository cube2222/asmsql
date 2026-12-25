//! Finds the rows in the middle of each group, for medians. Rows are sorted by the keys of their group, and then by the value.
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
//! 1. Parts with several groups are sorted. The middle rows of groups that are completely inside are found right away. The rows of the first and
//!    the last group are kept, because these can continue in other parts.
//! 2. Now it's known how large all groups are, and which other parts have a middle. Only these are sorted as well.
//!
//! If all rows are one group, they don't even have to be moved to parts. Two numbers from a sample are almost certainly on both sides of the middle, and
//! only the few rows between them are sorted. With few groups, each of them has two such numbers.

use super::{NO_SORT_STATE, SortOptions, Sorted, Sorting, Task, output, overlap, run, with_tasks};
use crate::{
    Result,
    rows::{Chunk, Results},
    schedule::{Cancel, in_parallel},
    sink::GroupKernel,
};
use compiler::{GroupBounds, Middle, Order, SortState, Sorter, Text};
use std::ops::Range;

/// Tells whether two rows belong to the same group.
struct Groups<'a> {
    middle: &'a Middle,
    order: &'a Order,
}

impl Groups<'_> {
    fn same(&self, a: &[i64], b: &[i64]) -> bool {
        let bits = self.middle.group_bits;
        let (whole, rest) = (bits / 64, bits % 64);
        let same_rest = || rest == 0 || (a[whole] ^ b[whole]) as u64 >> (64 - rest) == 0;
        a[..whole] == b[..whole] && same_rest() && self.order.texts[..self.middle.group_texts].iter().all(|text| same_text(a, b, text.at))
    }

    /// Whether all of these rows are in one group. Most parts of a large table are, or have the first row of another group early on.
    fn all_same(&self, rows: &[i64], words: usize) -> bool {
        const AT_ONCE: usize = 256;
        let (bits, first) = (self.middle.group_bits, &rows[..words]);
        if self.middle.group_texts > 0 || bits > 64 {
            return rows.chunks_exact(words).all(|row| self.same(first, row));
        }
        let is_same = |rows: &[i64]| rows.iter().step_by(words).fold(0, |different, word| different | (word ^ first[0])) as u64 >> (64 - bits) == 0;
        // Without any bits, there's only one group.
        bits == 0 || rows.chunks(AT_ONCE * words).all(is_same)
    }

    /// The same as for two rows, but also for the value.
    fn same_value(&self, a: &[i64], b: &[i64]) -> bool {
        let (whole, rest) = (self.order.key_bits / 64, self.order.key_bits % 64);
        let same_rest = || rest == 0 || (a[whole] ^ b[whole]) as u64 >> (64 - rest) == 0;
        a[..whole] == b[..whole] && same_rest() && self.order.texts.iter().all(|text| same_text(a, b, text.at))
    }
}

/// Whether two rows have the same string at this word.
fn same_text(a: &[i64], b: &[i64], at: usize) -> bool {
    let [a, b] = [a, b].map(|row| Text { first: row[at] as u64, rest: row[at + 1] as u64 });
    a.first == b.first && (a.rest == b.rest || a.has_address() && unsafe { a.bytes() == b.bytes() })
}

/// Sorted rows, or pairs of a word and a pointer to a row.
#[derive(Clone, Copy)]
struct Rows<'r> {
    numbers: &'r [i64],
    /// How many words a row has.
    words: usize,
    are_pairs: bool,
}

impl<'r> Rows<'r> {
    fn new(sorted: &Sorted<'r>, words: usize) -> Self {
        match *sorted {
            Sorted::Rows(numbers) => Rows { numbers, words, are_pairs: false },
            Sorted::Pairs(numbers) => Rows { numbers, words, are_pairs: true },
        }
    }

    /// The size of what is moved.
    fn size(&self) -> usize {
        if self.are_pairs { 2 } else { self.words }
    }

    fn len(&self) -> usize {
        self.numbers.len() / self.size()
    }

    /// Only as long as the part exists, which this can't know about pointers.
    fn row(&self, number: usize) -> &[i64] {
        let own = &self.numbers[number * self.size()..][..self.size()];
        if self.are_pairs { unsafe { std::slice::from_raw_parts(own[1] as *const i64, self.words) } } else { own }
    }

    /// The numbers of these rows, as they are.
    fn some(&self, rows: Range<usize>) -> &'r [i64] {
        &self.numbers[rows.start * self.size()..rows.end * self.size()]
    }

    /// Where the group of a row ends. Looks further and further away, so large groups don't take long.
    fn end_of_group(&self, start: usize, groups: &Groups) -> usize {
        let first = self.row(start);
        let (mut inside, mut step) = (start, 1);
        let mut outside = loop {
            let next = inside + step;
            if next >= self.len() {
                break self.len();
            }
            if !groups.same(first, self.row(next)) {
                break next;
            }
            (inside, step) = (next, step * 2);
        };
        while inside + 1 < outside {
            let middle = inside + (outside - inside) / 2;
            if groups.same(first, self.row(middle)) { inside = middle } else { outside = middle }
        }
        outside
    }
}

/// The rows in the middle of a group with this many: one, or two if the number is even.
fn middle(count: usize) -> Range<usize> {
    (count.saturating_sub(1)) / 2..count / 2 + (count > 0) as usize
}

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

/// The middle rows of all groups, in no particular order, as rows of the result.
pub fn middles(shared: &Results, order: &Order, middle_of: &Middle, options: &SortOptions, chunks: Vec<Chunk>, threads: usize, cancel: &Cancel) -> Result<Vec<Vec<i64>>> {
    if middle_of.group_bits == 0
        && middle_of.group_texts == 0
        && !middle_of.is_distinct
        && order.words == 1
        && let Some(rows) = of_all(shared, order, options, &chunks, threads, cancel)?
    {
        return Ok(rows);
    }
    if (1..=MOST_GROUP_BITS).contains(&middle_of.group_bits)
        && middle_of.group_texts == 0
        && !middle_of.is_distinct
        && order.texts.is_empty()
        && order.words <= 2
        && order.key_bits <= middle_of.group_bits + 64
        && let Some(rows) = of_few(shared, order, middle_of.group_bits, options, &chunks, threads, cancel)?
    {
        return Ok(rows);
    }
    with_tasks(shared, order, options, chunks, threads, cancel, |tasks| find(shared, order, middle_of, options, tasks, threads, cancel))
}

/// How many rows the sample has, and how many of these are on each side between the middle and the numbers that are chosen. That's four times as
/// far as usual from where the middle of all rows is.
const SAMPLE: usize = 1 << 14;
const AROUND: usize = 256;

/// The middle rows if there's only one group, whose rows have a single word. `None` if that's not worth it, or if the sample was unusual.
fn of_all(shared: &Results, order: &Order, options: &SortOptions, chunks: &[Chunk], threads: usize, cancel: &Cancel) -> Result<Option<Vec<Vec<i64>>>> {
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
    sample.sort_unstable();
    let (least, largest) = (sample[sample.len() / 2 - AROUND], sample[sample.len() / 2 + AROUND]);

    let pieces = chunks.iter().flat_map(|chunk| chunk.numbers.chunks(options.part_size));
    let start = || Ok((Chunk::new(options.part_size + 1, shared.memory)?, vec![], 0, 0));
    let found = in_parallel(threads, pieces, cancel, start, |(buffer, kept, smaller, between), rows| {
        let mut state = SortState { least, largest, output: buffer.numbers.as_mut_ptr().cast(), ..NO_SORT_STATE };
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
        Ok(())
    })?;
    let smaller: usize = found.iter().map(|(_, _, smaller, _)| smaller).sum();
    let between: usize = found.iter().map(|(_, _, _, between)| between).sum();
    let middle = middle(count);
    if middle.start < smaller || middle.end > smaller + between {
        return Ok(None);
    }
    let kernel = GroupKernel::new(&order.output);
    if least == largest {
        return Ok(Some(vec![output(shared, &kernel, Sorted::Rows(&[least as i64]), 1, 0..1)?.numbers]));
    }
    let wanted = middle.start - smaller..middle.end - smaller;
    let mut chunk = Chunk::new(between, shared.memory)?;
    found.into_iter().for_each(|(_, kept, _, _)| chunk.numbers.extend(kept));
    let rows = with_tasks(shared, order, options, vec![chunk], threads, cancel, |tasks| {
        let tasks = tasks.into_iter().filter(|task| overlap(&wanted, task.start, task.rows.len())).map(|task| (task, wanted.clone())).collect();
        sorted(shared, order, options, &kernel, tasks, threads, cancel)
    })?;
    Ok(Some(rows))
}

/// With about 8,000 groups, it's still 1.6 times faster than moving 10M rows to parts. Each thread needs 64 bytes for each group.
const MOST_GROUP_BITS: usize = 13;
/// How many rows the sample has for each group that's possible, and out of how many rows it takes at most one.
const SAMPLES_OF_GROUP: usize = 512;
const LEAST_STEP: usize = 8;

/// The same for a few groups, whose number is in the first bits of a row. The value comes right after that. `None` also if too many rows would be left.
fn of_few(shared: &Results, order: &Order, bits: usize, options: &SortOptions, chunks: &[Chunk], threads: usize, cancel: &Cancel) -> Result<Option<Vec<Vec<i64>>>> {
    let words = order.words;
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
    let mut bounds = |mut values: Vec<u64>| {
        // Five times as far as usual from where the middle of all rows is.
        let (middle, around) = (values.len() / 2, (values.len() * 25 / 4).isqrt() + 1);
        if middle <= around || middle + around >= values.len() {
            left += values.len();
            return GroupBounds { range: u64::MAX, keeps: 1, ..GroupBounds::default() };
        }
        let least = *values.select_nth_unstable(middle - around).1;
        let largest = *values.select_nth_unstable(middle + around).1;
        // If they are all the same, one is enough.
        let keeps = (least < largest) as u64;
        left += 2 * around * keeps as usize;
        GroupBounds { least, range: largest - least, keeps, ..GroupBounds::default() }
    };
    let of_groups: Vec<GroupBounds> = samples.into_iter().map(&mut bounds).collect();
    if left * step > count / 2 {
        return Ok(None);
    }

    let piece_size = options.part_size.next_multiple_of(words);
    let pieces = chunks.iter().flat_map(|chunk| chunk.numbers.chunks(piece_size));
    let start = || Ok((Chunk::new(piece_size + words, shared.memory)?, of_groups.clone(), vec![vec![]; 1 << bits], vec![]));
    let found = in_parallel(threads, pieces, cancel, start, |(buffer, groups, kept, reservations), rows| {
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
        Ok(())
    })?;

    let start = || Ok((vec![], true));
    let results = in_parallel(threads, 0..1usize << bits, cancel, start, |(rows, is_known), group| {
        let sum = |of: fn(&GroupBounds) -> u64| found.iter().map(|(_, groups, ..)| of(&groups[group]) as usize).sum::<usize>();
        let (middle, smaller) = (middle(sum(|group| group.rows)), sum(|group| group.smaller));
        if middle.is_empty() {
            return Ok(());
        }
        if middle.start < smaller || middle.end > smaller + sum(|group| group.between) {
            *is_known = false;
            return Ok(());
        }
        let mut add = |value: u64| {
            rows.push(((group as u64) << (64 - bits) | value >> bits) as i64);
            rows.extend((words == 2).then_some((value << (64 - bits)) as i64));
        };
        if of_groups[group].keeps == 0 {
            middle.for_each(|_| add(of_groups[group].least));
            return Ok(());
        }
        let mut values: Vec<u64> = found.iter().flat_map(|(_, _, kept, _)| &kept[group]).copied().collect();
        let (_, first, larger) = values.select_nth_unstable(middle.start - smaller);
        add(*first);
        if middle.len() == 2 {
            add(*larger.iter().min().expect("there's another row between the two numbers"));
        }
        Ok(())
    })?;
    if results.iter().any(|(_, is_known)| !is_known) {
        return Ok(None);
    }
    let kernel = GroupKernel::new(&order.output);
    let results = results.into_iter().map(|(rows, _)| Ok(output(shared, &kernel, Sorted::Rows(&rows), words, 0..usize::MAX)?.numbers));
    Ok(Some(results.collect::<Result<_>>()?))
}

/// Sorts these tasks, and returns some of their rows as rows of the result. Which ones is given by their place among all sorted rows.
fn sorted(shared: &Results, order: &Order, options: &SortOptions, kernel: &GroupKernel, tasks: Vec<(Task, Range<usize>)>, threads: usize, cancel: &Cancel) -> Result<Vec<Vec<i64>>> {
    let start = || Ok((Sorting::new(order, options, shared.memory), vec![]));
    let found = in_parallel(threads.min(tasks.len()), tasks.into_iter(), cancel, start, |(sorting, results), (task, wanted)| {
        sorting.run(task, &wanted, &mut |start, sorted| {
            let rows = Rows::new(&sorted, order.words).len();
            let here = wanted.start.saturating_sub(start).min(rows)..wanted.end.saturating_sub(start).min(rows);
            if !here.is_empty() {
                results.push(output(shared, kernel, sorted, order.words, here)?.numbers);
            }
            Ok(())
        })
    })?;
    Ok(found.into_iter().flat_map(|(_, results)| results).collect())
}

fn find(shared: &Results, order: &Order, middle_of: &Middle, options: &SortOptions, tasks: Vec<Task>, threads: usize, cancel: &Cancel) -> Result<Vec<Vec<i64>>> {
    let groups = &Groups { middle: middle_of, order };
    let (words, kernel) = (order.words, &GroupKernel::new(&order.output));
    let are_pairs = words > compiler::MOST_WORDS_TO_MOVE;
    // Turns some rows, or pairs, into rows of the result.
    let result = |numbers: &[i64]| -> Result<Vec<i64>> {
        let sorted = if are_pairs { Sorted::Pairs(numbers) } else { Sorted::Rows(numbers) };
        Ok(output(shared, kernel, sorted, words, 0..usize::MAX)?.numbers)
    };
    let threads = threads.min(tasks.len());
    let start = || Ok((Sorting::new(order, options, shared.memory), vec![], vec![], vec![]));
    type Found<'a, 'r> = (Sorting<'a>, Vec<Vec<i64>>, Vec<Edge>, Vec<(usize, Task<'r>)>);
    let found: Vec<Found> = in_parallel(threads, tasks.into_iter().enumerate(), cancel, start, |(sorting, results, edges, left), (number, task)| {
        let rows = task.rows.len() / words;
        if !middle_of.is_distinct && groups.all_same(task.rows, words) {
            edges.push(Edge { place: (task.start, 0), row: task.rows[..words].to_vec(), piece: Piece::Task { number, rows } });
            left.push((number, task));
            return Ok(());
        }
        let place = task.start;
        // It can come in several pieces, and groups can continue from one to the next one.
        sorting.run(task, &(0..usize::MAX), &mut |start, sorted| {
            let kept;
            let mut rows = Rows::new(&sorted, words);
            if middle_of.is_distinct {
                kept = without_repeats(rows, groups);
                rows = Rows { numbers: &kept, ..rows };
            }
            let mut wanted = vec![];
            let mut at = 0;
            while at < rows.len() {
                let end = rows.end_of_group(at, groups);
                if at == 0 || end == rows.len() {
                    edges.push(Edge { place: (start.max(place), at), row: rows.row(at).to_vec(), piece: Piece::Sorted((at..end).flat_map(|row| rows.row(row)).copied().collect()) });
                } else {
                    let middle = middle(end - at);
                    wanted.extend_from_slice(rows.some(at + middle.start..at + middle.end));
                }
                at = end;
            }
            if !wanted.is_empty() {
                results.push(result(&wanted)?);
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
    let mut wanted = vec![];
    // For each task that is left, the rows that are needed of it.
    let mut in_tasks: Vec<(usize, Range<usize>)> = vec![];
    for group in edges.chunk_by_mut(|a, b| groups.same(&a.row, &b.row)) {
        if middle_of.is_distinct {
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
        let count = |edge: &Edge| match &edge.piece {
            Piece::Sorted(numbers) => numbers.len() / words,
            Piece::Task { rows, .. } => *rows,
        };
        let middle = middle(group.iter().map(count).sum());
        let mut start = 0;
        for edge in group.iter() {
            let end = start + count(edge);
            let here = middle.start.clamp(start, end) - start..middle.end.clamp(start, end) - start;
            match &edge.piece {
                _ if here.is_empty() => {}
                Piece::Sorted(numbers) => for row in numbers[here.start * words..here.end * words].chunks_exact(words) {
                    if are_pairs { wanted.extend([row[0], row.as_ptr() as i64]) } else { wanted.extend_from_slice(row) }
                },
                Piece::Task { number, .. } => in_tasks.push((*number, here)),
            }
            start = end;
        }
    }
    if !wanted.is_empty() {
        results.push(result(&wanted)?);
    }
    let tasks = left.into_iter().filter_map(|(number, task)| {
        let (_, rows) = in_tasks.iter().find(|(wanted, _)| *wanted == number)?;
        let wanted = task.start + rows.start..task.start + rows.end;
        Some((task, wanted))
    });
    results.extend(sorted(shared, order, options, kernel, tasks.collect(), threads, cancel)?);
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn middle_rows() {
        assert_eq!([0, 1, 2, 3, 4, 5].map(middle), [0..0, 0..1, 0..2, 1..2, 1..3, 2..3]);
    }
}
