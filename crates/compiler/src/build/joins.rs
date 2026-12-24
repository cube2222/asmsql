//! Pipelines for queries with joins. See [`Joins`].

use super::{Table, filter::narrow, numbers, steps::Steps};
use crate::{
    Bounds, Column, Comparison, Error, Expr, Finished, Input, Joins, KeyRows, Lookup, Pipeline, PipelineColumn, Pipelines, Result, Scan, Schema, Stage, Step, Type,
};
use std::collections::BTreeSet;

/// Reads a table whose rows are stored.
#[derive(Debug)]
pub struct StoredStage {
    pub scan: Scan,
    /// What other tables find its rows by. It gets the rows that are left after all filters, and a part of it is never null then.
    pub key: KeyRows,
    /// The columns that are needed later: their numbers in the table, and their positions in the scan.
    pub columns: Vec<(usize, usize)>,
}

/// Reads the last table.
#[derive(Debug)]
pub struct LastStage {
    pub scan: Scan,
    /// The rest of the query, as if a single table had the columns of all.
    pub pipelines: Pipelines,
    /// Where each column of that scan comes from.
    pub sources: Vec<ColumnSource>,
    /// If set, the pipelines are only right for this many rows. With more, the query has to fail.
    pub most_rows: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColumnSource {
    /// The position of the same column, or of the same function of one, in the scan of the last table.
    Scan(usize),
    /// A column by its number in a table that was stored. If the query needs a function of it, that isn't calculated yet.
    Stored { table: usize, column: usize },
    /// It's not read, because it compares two others.
    Comparison,
}

/// The largest number of rows that can matter. With more, the bounds of sums would need more than 128 bits, and nobody could wait
/// for the result anyway.
const MOST_ROWS: usize = 1 << 60;

/// Some queries only work with up to this many rows, see `Stored::grouped`.
const FEW_ROWS: usize = u32::MAX as usize;

impl Joins {
    /// The pipelines for a stage that isn't the last one.
    pub fn stored_stage(&self, stage: &Stage, finished: &[Finished]) -> StoredStage {
        let schema = &self.tables[stage.table].schema;
        let keys: Vec<&Expr> = stage.keys.iter().map(|key| &self.keys[*key].of[&stage.table]).collect();
        // Rows without a key never have a match.
        let conditions = keys.iter().map(|key| (*key).clone().is_present()).collect();
        let mut table = self.scan_with_lookups(stage, finished, conditions);
        let known = table.bounds.clone();
        let key = table.key_rows(&keys, &known);
        let needed = self.needed_later(stage, finished).into_iter();
        let columns = needed.map(|number| (number, table.column(&Expr::column(number, schema.columns[number].ty)))).collect();
        StoredStage { scan: table.scan(), key, columns }
    }

    /// The pipelines for the last stage. All others are finished, so it's known how many rows there can be.
    pub fn last_stage(&self, stage: &Stage, finished: &[Finished], hash_mask: u32) -> Result<LastStage> {
        let first = self.tables[stage.table].first;
        let mut table = self.scan_with_lookups(stage, finished, vec![]);
        let build = |most_rows: usize| {
            let schema = self.joined_schema(stage, finished, &table, most_rows);
            Pipelines::new(&self.plan_over(schema, self.left_out(stage, finished)), hash_mask)
        };
        let possible = self.most_rows(stage, finished);
        let (pipelines, most_rows) = match build(possible) {
            // If a single key has many matches, there are usually far fewer rows than what's possible.
            Err(Error::Unsupported(_)) if possible > FEW_ROWS => (build(FEW_ROWS)?, Some(FEW_ROWS)),
            pipelines => (pipelines?, None),
        };
        let columns = &pipelines.scan.columns;
        let source = |position: usize| {
            let PipelineColumn { number, comparison, .. } = columns[position];
            let owner = self.owner(number);
            match comparison {
                Some(_) => ColumnSource::Comparison,
                None if owner == stage.table => ColumnSource::Scan(table.same_column(columns, position, first)),
                None => ColumnSource::Stored { table: owner, column: number - self.tables[owner].first },
            }
        };
        let sources = (0..columns.len()).map(source).collect();
        // Row groups can still be skipped by a key of this table.
        let best_first = pipelines.scan.best_first.clone().filter(|(key, _)| self.owner(key.column) == stage.table);
        let best_first = best_first.map(|(key, needed)| (crate::FirstKey { column: key.column - first, ..key }, needed));
        let scan = Scan { can_end_early: pipelines.scan.can_end_early, best_first, ..table.scan() };
        Ok(LastStage { scan, pipelines, sources, most_rows })
    }

    /// Starts with the filters of a stage. Its rows also have to pass some more conditions, which can't fail.
    fn scan_with_lookups(&self, stage: &Stage, finished: &[Finished], conditions: Vec<Expr>) -> Table<'_> {
        let of = &self.tables[stage.table];
        let filter = of.filter.iter().cloned().chain(conditions).reduce(Expr::and);
        let mut table = Table::new(&of.schema, filter.as_ref());
        // They can run before the filter, which may be what rules out null.
        let known: Vec<Bounds> = of.schema.columns.iter().map(|column| column.bounds()).collect();
        for &other in &stage.lookups {
            let key: Vec<&Expr> = stage_of(other, finished).keys.iter().map(|key| &self.keys[*key].of[&stage.table]).collect();
            let key = table.key_rows(&key, &known);
            table.lookups.push(Lookup { table: other, key });
            // No other rows are left after this.
            let present: Vec<Expr> = stage_of(other, finished).keys.iter().map(|key| self.keys[*key].of[&stage.table].clone().is_present()).collect();
            table.bounds = narrow(&present, std::mem::take(&mut table.bounds));
        }
        table
    }

    /// How many tables have a key, and are connected with this one by lookups with that key, going by those below it.
    fn connected(&self, key: usize, stage: &Stage, finished: &[Finished]) -> usize {
        let below = stage.lookups.iter().map(|table| stage_of(*table, finished)).filter(|other| other.keys.contains(&key));
        1 + below.map(|other| self.connected(key, other, finished)).sum::<usize>()
    }

    /// The columns that something needs after the stage: the rest of the query, or comparing a key that no lookup has compared.
    fn needed_later(&self, stage: &Stage, finished: &[Finished]) -> BTreeSet<usize> {
        let first = self.tables[stage.table].first;
        let range = first..first + self.tables[stage.table].schema.columns.len();
        let mut needed: BTreeSet<usize> = self.needed.range(range).map(|column| column - first).collect();
        for key in &self.keys_of(stage.table) - &stage.keys {
            if self.connected(key, stage, finished) < self.keys[key].of.len() {
                needed.append(&mut self.keys[key].of[&stage.table].column_numbers());
            }
        }
        needed
    }

    /// Conditions for the keys that no lookup has compared, because the joins form a cycle. Tables that are connected by lookups
    /// with a key have the same one, so only the last one of these has to be compared.
    fn left_out(&self, last: &Stage, finished: &[Finished]) -> Vec<Expr> {
        let stages = || finished.iter().map(|finished| &finished.stage).chain([last]);
        let mut conditions = vec![];
        for (number, key) in self.keys.iter().enumerate() {
            let ends = stages().filter(|stage| key.of.contains_key(&stage.table) && !stage.keys.contains(&number));
            let ends: Vec<Expr> = ends.map(|stage| self.among_all(stage.table, &key.of[&stage.table])).collect();
            conditions.extend(ends[1..].iter().map(|other| Expr::compare(Comparison::Eq, ends[0].clone(), other.clone())));
        }
        conditions
    }

    /// The most rows that a row of a stage can turn into, once those of all tables below it are copied.
    fn most_copies(&self, stage: &Stage, finished: &[Finished]) -> usize {
        let copies = stage.lookups.iter().map(|table| {
            let other = finished.iter().find(|finished| finished.stage.table == *table).expect("it was stored before");
            other.most_matches.saturating_mul(self.most_copies(&other.stage, finished))
        });
        copies.fold(1, usize::saturating_mul)
    }

    /// The most rows that there can be after the last stage.
    pub(crate) fn most_rows(&self, last: &Stage, finished: &[Finished]) -> usize {
        self.tables[last.table].schema.most_rows.saturating_mul(self.most_copies(last, finished)).min(MOST_ROWS)
    }

    /// The columns of all tables, with what's known about them in rows that have a match everywhere.
    fn joined_schema(&self, last: &Stage, finished: &[Finished], table: &Table, most_rows: usize) -> Schema {
        let mut schema = self.schema();
        let mut set = |table: usize, number: usize, Bounds { min, max, nullable }: Bounds| {
            let column = &mut schema.columns[self.tables[table].first + number];
            *column = Column { min, max, nullable, ..column.clone() };
        };
        table.bounds.iter().enumerate().for_each(|(number, bounds)| set(last.table, number, *bounds));
        for other in finished {
            other.columns.iter().for_each(|(number, bounds)| set(other.stage.table, *number, *bounds));
        }
        Schema { most_rows, estimated_rows: self.tables[last.table].schema.estimated_rows.min(most_rows), ..schema }
    }
}

fn stage_of(table: usize, finished: &[Finished]) -> &Stage {
    &finished.iter().find(|finished| finished.stage.table == table).expect("it was stored before").stage
}

impl Table<'_> {
    /// Makes the numbers of a key. `known` is about the columns in the rows that it gets.
    fn key_rows(&mut self, parts: &[&Expr], known: &[Bounds]) -> KeyRows {
        let parts: Vec<Expr> = parts.iter().map(|part| part.simplified(&|number| known[number])).collect();
        let nullable = parts.iter().filter(|part| part.bounds(&|number| known[number]).nullable);
        let present: Vec<Expr> = nullable.map(|part| part.clone().is_present()).collect();
        let (mut loops, filtered) = (vec![], !present.is_empty());
        if filtered {
            let mut steps = Steps::default();
            for condition in &present {
                steps.keep(condition, &mut |steps, input| self.input(steps, input, input.bounds(&|number| known[number])));
            }
            steps.push(Step::Buffer { hash: None });
            loops.push(steps.build(Input::Batch));
        }
        let known = narrow(&present, known.to_vec());
        let mut steps = Steps::default();
        let (mut cells, mut texts) = (vec![], vec![]);
        for part in parts {
            texts.extend((part.ty == Type::Text).then_some(cells.len()));
            for number in numbers(part) {
                let value = steps.expression(&number, &mut |steps, input| self.input(steps, input, input.bounds(&|number| known[number])));
                cells.push(if steps.bounds(value).nullable { steps.add(|out| Step::OrZero { out, value }) } else { value });
            }
        }
        let width = cells.len();
        steps.push(Step::Output { cells });
        loops.push(steps.build(Input::Buffer { filtered }));
        KeyRows { pipeline: Pipeline { columns: self.columns.clone(), loops, ..Pipeline::default() }, can_be_null: filtered, width, texts }
    }

    /// The position of a column that another scan has, where the columns of this table start at a number.
    fn same_column(&mut self, columns: &[PipelineColumn], position: usize, first: usize) -> usize {
        let PipelineColumn { number, ref function, of, ty, .. } = columns[position];
        let (number, of) = (number - first, of.map(|of| self.same_column(columns, of, first)));
        let nullable = self.schema.columns[number].nullable;
        self.find_or_add(PipelineColumn { number, function: function.clone(), of, comparison: None, ty, nullable })
    }
}
