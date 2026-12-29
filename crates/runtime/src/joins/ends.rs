//! The second number of rows that are sorted by a first one, for joins with two inequalities. See [`StoredEnd`](compiler::StoredEnd).

use super::{building::{Building, List}, largest::Largest, places::numbers_at, store::Rows};
use crate::Result;
use compiler::StoredOrder;
use std::cmp::Ordering;

/// These numbers for all rows of a table, by their places. If they have to be smaller than something, they are changed so that the smallest one becomes the largest. Where a row has
/// null, it's the smallest number of all. So it's always about whether a number is large enough.
pub struct Ends<'m> {
    pub largest: Largest<'m>,
    /// Which one of [`StoredStage::orders`](compiler::StoredStage::orders) it is.
    pub number: usize,
    /// See [`StoredEnd::distance`](compiler::StoredEnd::distance).
    pub distance: Option<i128>,
}

/// How many rows are compared to find out which numbers belong together.
const SAMPLE: usize = 1 << 11;

/// Decides which numbers the rows are sorted by, and which ones are their ends, and leaves all others out. Returns the numbers of both.
///
/// Two of them are good if few rows pass both conditions. For `b.started < a.ended AND b.ended > a.started`, that's the case because each period ends soon after it has started: if
/// one of the numbers is larger, the other one is as well. But for `b.id > a.id AND b.ended > a.started`, that would mean that half of all rows can pass. So a sample tells how often
/// two numbers grow together.
pub fn choose(rows: &mut [Rows], orders: &[StoredOrder]) -> (usize, Option<usize>) {
    let is_opposite = |a: usize, b: usize| orders[a].is_smaller != orders[b].is_smaller;
    let pairs = (0..orders.len()).flat_map(|a| (a + 1..orders.len()).map(move |b| (a, b)));
    let pairs: Vec<(usize, usize)> = pairs.filter(|(a, b)| orders[*a].is_smaller.is_some() && orders[*b].is_smaller.is_some()).collect();
    let best = if pairs.len() > 1 {
        let sample = sample(rows, orders.len());
        let grow_together = |(a, b): (usize, usize)| {
            let (first, second) = sample.split_at(sample.len() / 2);
            let compared = first.iter().zip(second).filter(|(row, other)| [a, b].iter().all(|at| [row, other].iter().all(|row| orders[*at].null.is_none_or(|null| row[*at] < null))));
            compared.map(|(row, other)| match (row[a].cmp(&other[a]), row[b].cmp(&other[b])) {
                (Ordering::Equal, _) | (_, Ordering::Equal) => 0,
                (a, b) => if a == b { 1 } else { -1 },
            }).sum::<i32>()
        };
        let score = |(a, b): (usize, usize)| if is_opposite(a, b) { grow_together((a, b)) } else { -grow_together((a, b)) };
        // The first one of those that are equally good.
        pairs.iter().copied().rev().max_by_key(|pair| score(*pair))
    } else {
        pairs.first().copied()
    };
    // The start of a period comes first, because files are often in that order.
    let (order, end) = best.map_or((0, None), |(a, b)| if orders[b].is_smaller == Some(true) && is_opposite(a, b) { (b, Some(a)) } else { (a, Some(b)) });
    for chunk in rows.iter_mut().flat_map(|rows| &mut rows.chunks) {
        let mut numbers = std::mem::take(&mut chunk.numbers);
        if !numbers.is_empty() {
            chunk.order = std::mem::take(&mut numbers[order]);
            chunk.end = end.map_or(vec![], |end| std::mem::take(&mut numbers[end]));
        }
    }
    (order, end)
}

/// The numbers of some rows, from all over the table.
fn sample(rows: &[Rows], count: usize) -> Vec<Vec<i64>> {
    let all: usize = rows.iter().flat_map(|rows| &rows.chunks).map(|chunk| chunk.rows).sum();
    let step = (all / SAMPLE).max(1);
    let chunks = rows.iter().flat_map(|rows| &rows.chunks);
    chunks.flat_map(|chunk| (0..chunk.rows).step_by(step).map(|row| (0..count).map(|number| chunk.numbers[number][row]).collect())).collect()
}

impl<'m> Ends<'m> {
    /// `order` has what the rows are sorted by, and `starts` where those of each key start.
    pub fn new(building: &Building<'_, 'm>, places: Option<&List<'m, u32>>, starts: &List<'m, u32>, order: &List<'m, i64>, orders: &[StoredOrder], (first, number): (usize, usize)) -> Result<Self> {
        let StoredOrder { null, is_smaller, .. } = orders[number];
        let is_smaller = is_smaller.expect("only those can be an end");
        let list = numbers_at(building, places, |chunk| &chunk.end, |end| match null {
            Some(null) if end >= null => i64::MIN,
            _ if is_smaller => !end,
            _ => end,
        })?;
        let is_period = orders[first].is_smaller == Some(true) && !is_smaller;
        let distance = is_period.then(|| {
            let of_keys = building.each_range(starts.len() - 3, |_, keys| keys.filter_map(|key| {
                let rows = unsafe { starts.get(key) as usize..starts.get(key + 1) as usize };
                let (order, ends) = unsafe { (order.read(rows.clone()), list.read(rows)) };
                let (mut largest, mut least) = (*ends.first()?, i128::MAX);
                for (order, end) in order.iter().zip(ends).skip(1).take_while(|(order, _)| orders[first].null.is_none_or(|null| **order < null)) {
                    least = least.min(*order as i128 - largest as i128);
                    largest = largest.max(*end);
                }
                Some(least)
            }).min());
            Ok::<_, crate::Error>(of_keys?.into_iter().flatten().min().unwrap_or(i128::MAX))
        });
        Ok(Ends { distance: distance.transpose()?, number, largest: Largest::new(building, list)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{joins::store::Chunk, limit::QueryMemory, text::Texts};
    use compiler::{Expr, Type};

    /// `b.id > a.id AND b.ended > a.started AND b.started < a.ended`, in any order, with ids that say nothing about the time, and with some that do.
    #[test]
    fn the_right_two_of_three_numbers() {
        const ROWS: i64 = 100_000;
        let memory = QueryMemory::new(1 << 30);
        let mixed = |row: i64| row * 2_654_435_761 % 4_294_967_291 % ROWS;
        let numbers: [(&dyn Fn(i64) -> i64, bool); 3] = [(&|row| mixed(row + 5), false), (&|row| mixed(row) + row % 100, false), (&|row| mixed(row), true)];
        for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            let orders: Vec<StoredOrder> = order.iter().map(|number| StoredOrder { by: Expr::column(*number, Type::Int64), null: None, has_ties: true, is_smaller: Some(numbers[*number].1), numbers: None }).collect();
            let chunk = |first: i64| {
                let rows = first..first + ROWS / 10;
                let mut chunk = Chunk::with_keys(vec![0; rows.clone().count()], 1, &memory).unwrap();
                chunk.numbers = order.iter().map(|number| rows.clone().map(numbers[*number].0).collect()).collect();
                chunk
            };
            let mut rows = [Rows { chunks: (0..10).map(|chunk_number| chunk(chunk_number * ROWS / 10)).collect(), without_key: vec![], texts: Texts::new(&memory) }];
            let (first, end) = choose(&mut rows, &orders);
            assert_eq!((order[first], end.map(|end| order[end])), (2, Some(1)), "{order:?}");
            assert!(rows[0].chunks[3].order[7] == numbers[2].0(3 * ROWS / 10 + 7) && rows[0].chunks[3].end[7] == numbers[1].0(3 * ROWS / 10 + 7));
        }
    }
}
