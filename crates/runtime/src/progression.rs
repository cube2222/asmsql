//! Tables for `generate_series`, whose values are calculated from the number of each row. Nothing is stored but a batch for each thread, so they can have any
//! number of rows. And if a filter or a join only needs values in some range, all other rows are never made.

use crate::{
    Error, Facts, Result,
    batch::{Columns, TextKernels},
    memory::MORSEL,
    schedule::Stop,
    sink::{BATCH, Sink},
};
use extension::sample;
use compiler::{ColumnBatch, Comparison, PipelineColumn, Progression, ROWS_PER_STEP, Scan};
use std::{ops::Range, ptr::null, sync::Arc};

pub struct ProgressionTable {
    of: Arc<Progression>,
    facts: Facts,
}

/// Morsels get larger as there are more rows before them, so that there's an end to how many there are. This many have the same size.
const SAME_SIZE: usize = 64;

/// The number of a row in its morsel has to fit in 32 bits.
const LARGEST_MORSEL: usize = 1 << 31;

/// Going through more rows than this would take many hours.
const MOST_ROWS: usize = 1 << 48;

/// Rows between two that are needed are made as well if there are fewer, because every batch takes some time.
const FEW: usize = 256;

impl ProgressionTable {
    pub fn new(of: Arc<Progression>, facts: Facts) -> Self {
        ProgressionTable { of, facts }
    }

    pub fn facts(&self) -> Facts {
        self.facts.clone()
    }

    /// The rows that a scan needs, going by the values that it asks for.
    fn needed(&self, scan: &Scan) -> Vec<Range<usize>> {
        let rows = self.of.rows;
        let mut range = 0..rows;
        for condition in &scan.conditions {
            let Some((min, max)) = values(condition.op, condition.constant) else { continue };
            let more = self.of.lines[condition.column].rows_between(min, max, rows);
            range = range.start.max(more.start)..range.end.min(more.end);
        }
        if range.is_empty() {
            return vec![];
        }
        let Some(keys) = scan.key_conditions.iter().min_by_key(|condition| condition.numbers.len()) else { return vec![range] };
        let line = self.of.lines[keys.column];
        let mut places: Vec<usize> = keys.numbers.iter().flat_map(|number| line.rows_between(*number, *number, rows)).filter(|row| range.contains(row)).collect();
        places.sort();
        let mut needed: Vec<Range<usize>> = vec![];
        for row in places {
            match needed.last_mut() {
                Some(last) if row - last.end < FEW => last.end = row + 1,
                _ => needed.push(row..row + 1),
            }
        }
        needed
    }

    pub fn needed_rows(&self, scan: &Scan) -> usize {
        self.needed(scan).iter().map(Range::len).fold(0, usize::saturating_add)
    }

    /// The parts that threads work on, with their numbers. If there are too many rows, there's an empty one, which is an error: right away, or at the end if the query
    /// may not get there.
    pub fn morsels(&self, scan: &Scan) -> Vec<(usize, Range<usize>)> {
        let (mut morsels, mut before) = (vec![], 0);
        let most = scan.enough.unwrap_or(usize::MAX);
        if !scan.can_end_early && self.needed_rows(scan).min(most) > MOST_ROWS {
            return vec![(0, 0..0)];
        }
        for range in self.needed(scan) {
            let mut next = range.start;
            while next < range.end && before < most {
                let size = (before / SAME_SIZE).next_power_of_two().clamp(MORSEL, LARGEST_MORSEL).min(range.end - next).min(most - before);
                let size = if before >= MOST_ROWS { 0 } else { size };
                morsels.push((morsels.len(), next..next + size));
                if size == 0 {
                    return morsels;
                }
                next += size;
                before += size;
            }
        }
        morsels
    }

    /// Some of them from many places.
    pub fn sample(&self, scan: &Scan) -> impl Iterator<Item = (usize, Range<usize>)> {
        let needed = self.needed(scan);
        let all: usize = needed.iter().map(Range::len).fold(0, usize::saturating_add);
        let mut before = 0;
        let mut wanted = sample::pick(all.div_ceil(sample::ROWS), sample::PLACES).map(|place| place * sample::ROWS).peekable();
        let mut places = vec![];
        for range in needed {
            while let Some(place) = wanted.next_if(|place| *place - before < range.len()) {
                let start = range.start + place - before;
                places.push(start..range.end.min(start + sample::ROWS));
            }
            before = before.saturating_add(range.len());
        }
        places.into_iter().enumerate()
    }

    pub fn run(&self, (number, morsel): (usize, Range<usize>), columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        if morsel.is_empty() && stop.needs(number) && !stop.is_stopped() {
            return Err(Error::SeriesTooLong);
        }
        let mut batch = Batch { of: &self.of, start: 0, rows: 0, columns: columns.columns, values: vec![vec![]; columns.columns.len()] };
        sink.start_morsel(number);
        for start in morsel.clone().step_by(BATCH) {
            if stop.is_stopped() || !stop.needs(number) {
                break;
            }
            (batch.start, batch.rows) = (start, BATCH.min(morsel.end - start));
            batch.values.iter_mut().for_each(Vec::clear);
            let rows = batch.rows;
            unsafe { sink.batch(&mut batch, rows)? };
        }
        sink.end_morsel();
        Ok(())
    }
}

/// The smallest and the largest value for which a comparison with a constant is true. `None` if that isn't a range.
fn values(op: Comparison, constant: i64) -> Option<(i64, i64)> {
    // Nothing is smaller than the smallest number.
    const NONE: (i64, i64) = (1, 0);
    Some(match op {
        Comparison::Eq => (constant, constant),
        Comparison::Le => (i64::MIN, constant),
        Comparison::Ge => (constant, i64::MAX),
        Comparison::Lt => constant.checked_sub(1).map_or(NONE, |last| (i64::MIN, last)),
        Comparison::Gt => constant.checked_add(1).map_or(NONE, |first| (first, i64::MAX)),
        Comparison::Ne => return None,
    })
}

struct Batch<'a> {
    of: &'a Progression,
    start: usize,
    rows: usize,
    columns: &'a [PipelineColumn],
    /// The values of each column, once something needs them, with room for reading some more.
    values: Vec<Vec<i64>>,
}

impl Columns for Batch<'_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        let values = &mut self.values[column];
        if values.is_empty() {
            let line = self.of.lines[self.columns[column].number];
            let (first, step) = (line.at(self.start), line.step);
            values.extend((0..self.rows as i64).map(|row| first.wrapping_add(row.wrapping_mul(step))));
            values.resize(BATCH + ROWS_PER_STEP, 0);
        }
        Ok(ColumnBatch { values: values.as_ptr().cast(), valid: null() })
    }

    fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::{Bounds, Column, Condition, Expr, Line, Pipelines, Plan, Type};

    fn table(rows: usize, start: i64, step: i64) -> ProgressionTable {
        let line = Line { start, step };
        let facts = Facts::exact(rows, vec![Column::new(Type::Int64, line.bounds(rows))]);
        ProgressionTable::new(Arc::new(Progression { rows, lines: vec![line] }), facts)
    }

    /// A scan that needs the column.
    fn scan(facts: Facts, conditions: Vec<Condition>, keys: Option<Vec<i64>>, enough: Option<usize>) -> Scan {
        let input = Box::new(Plan::Scan { origin: compiler::Origin::Joined, facts });
        let scan = Pipelines::new(&Plan::Project { input, columns: vec![Expr::column(0, Type::Int64)] }, compiler::Hashing::default()).unwrap().scan;
        let key_conditions = keys.into_iter().map(|numbers| compiler::KeyCondition { column: 0, numbers: numbers.into() }).collect();
        Scan { conditions, key_conditions, enough, ..scan }
    }

    #[test]
    fn only_needed_rows() {
        let table = table(1_000_000_000, 5, 3);
        let condition = |op, constant| Condition { column: 0, op, constant };
        let needed = |conditions: &[Condition], keys: Option<Vec<i64>>| table.needed(&scan(table.facts(), conditions.to_vec(), keys, None));
        assert_eq!(needed(&[], None), [0..1_000_000_000]);
        assert_eq!(needed(&[condition(Comparison::Lt, 11)], None), [0..2]);
        assert_eq!(needed(&[condition(Comparison::Le, 11), condition(Comparison::Gt, 5)], None), [1..3]);
        assert_eq!(needed(&[condition(Comparison::Ne, 8)], None), [0..1_000_000_000]);
        assert!(needed(&[condition(Comparison::Eq, 6)], None).is_empty());
        assert!(needed(&[condition(Comparison::Lt, i64::MIN)], None).is_empty());
        assert_eq!(needed(&[], Some(vec![-1, 5, 6, 11, 3_005])), [0..3, 1000..1001]);
        assert_eq!(needed(&[condition(Comparison::Gt, 5)], Some(vec![5, 8])), [1..2]);
    }

    #[test]
    fn morsels_have_all_rows() {
        for (rows, enough) in [(1, None), (MORSEL, None), (MORSEL + 1, None), (1_000_000_007, None), (1_000_000_007, Some(300_000)), (usize::MAX, Some(3))] {
            let table = table(rows, 0, 1);
            let morsels = table.morsels(&scan(table.facts(), vec![], None, enough));
            assert!(morsels.len() < 2000);
            assert!(morsels.iter().enumerate().all(|(number, (own, _))| number == *own));
            let end = morsels.iter().fold(0, |next, (_, range)| {
                assert!(range.start == next && !range.is_empty() && range.len() <= LARGEST_MORSEL);
                range.end
            });
            assert_eq!(end, enough.unwrap_or(rows));
        }
        // Nobody waits for the end of these.
        let table = table(usize::MAX, 0, 1);
        assert_eq!(table.morsels(&scan(table.facts(), vec![], None, None)), [(0, 0..0)]);
        let morsels = table.morsels(&Scan { can_end_early: true, ..scan(table.facts(), vec![], None, None) });
        assert!(morsels[0].1.len() == MORSEL && morsels.last().unwrap().1.is_empty() && morsels.len() < 1 << 20);
        let sample: Vec<_> = table.sample(&scan(table.facts(), vec![], None, None)).collect();
        assert_eq!(sample.len(), sample::PLACES);
        assert_eq!(table.facts().of(0), Bounds::new(-2, 0));
    }
}
