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

use super::{SortOptions, Sorted, Sorting, Task, output, with_tasks};
use crate::{
    Result,
    rows::{Chunk, Results},
    schedule::{Cancel, in_parallel},
    sink::GroupKernel,
};
use compiler::{Middle, Order, Text};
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
    with_tasks(shared, order, options, chunks, threads, cancel, |tasks| find(shared, order, middle_of, options, tasks, threads, cancel))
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
    let tasks: Vec<(Task, Range<usize>)> = left.into_iter().filter_map(|(number, task)| {
        let (_, rows) = in_tasks.iter().find(|(wanted, _)| *wanted == number)?;
        Some((task, rows.clone()))
    }).collect();
    let start = || Ok((Sorting::new(order, options, shared.memory), vec![]));
    let found = in_parallel(threads.min(tasks.len()), tasks.into_iter(), cancel, start, |(sorting, results), (task, rows)| {
        let wanted = task.start + rows.start..task.start + rows.end;
        sorting.run(task, &wanted, &mut |start, sorted| {
            let rows = Rows::new(&sorted, words);
            let here = wanted.start.saturating_sub(start).min(rows.len())..wanted.end.saturating_sub(start).min(rows.len());
            if !here.is_empty() {
                results.push(result(rows.some(here))?);
            }
            Ok(())
        })
    })?;
    results.extend(found.into_iter().flat_map(|(_, results)| results));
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
