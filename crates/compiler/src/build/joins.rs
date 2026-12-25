//! Pipelines for queries with joins. See [`Joins`].

use super::{Table, filter::{column, conditions, narrow}};
use crate::{
    Bounds, Column, Comparison, Error, Expr, ExprKind, Finished, Joins, KeyCondition, KeyRows, KeyValues, Lookup, PipelineColumn, Pipelines, Result,
    Scan, Schema, Stage, TextCondition, Type,
};

/// Reads some rows of a table, to find out how many of them are needed.
#[derive(Debug)]
pub struct SampledTable {
    /// Without lookups. But it can already skip what can't have a match in tables that are finished.
    pub scan: Scan,
    /// For each key that the table has: its number, and what others find it by.
    pub keys: Vec<(usize, KeyRows)>,
}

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
    /// It's not read, because it's made from others.
    Calculated,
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
        let joined = self.joined_schema(stage, finished, &table, 1);
        self.add_checks(&mut table, stage, finished, &joined);
        StoredStage { scan: table.scan(), key, columns }
    }

    /// The pipelines for the last stage. All others are finished, so it's known how many rows there can be.
    pub fn last_stage(&self, stage: &Stage, finished: &[Finished], hash_mask: u32) -> Result<LastStage> {
        let first = self.tables[stage.table].first;
        let mut table = self.scan_with_lookups(stage, finished, vec![]);
        let build = |most_rows: usize| {
            let schema = self.joined_schema(stage, finished, &table, most_rows);
            Pipelines::new(&self.plan_over(schema, self.left_for_the_end(stage, finished)), hash_mask)
        };
        let possible = self.most_rows(stage, finished);
        let (pipelines, most_rows) = match build(possible) {
            // If a single key has many matches, there are usually far fewer rows than what's possible.
            Err(Error::Unsupported(_)) if possible > FEW_ROWS => (build(FEW_ROWS)?, Some(FEW_ROWS)),
            pipelines => (pipelines?, None),
        };
        let columns = &pipelines.scan.columns;
        let source = |position: usize| {
            let column = &columns[position];
            let (number, owner) = (column.number, self.owner(column.number));
            match () {
                () if column.is_calculated(columns) => ColumnSource::Calculated,
                () if owner == stage.table => ColumnSource::Scan(table.same_column(columns, position, first)),
                () => ColumnSource::Stored { table: owner, column: number - self.tables[owner].first },
            }
        };
        let sources = (0..columns.len()).map(source).collect();
        let joined = self.joined_schema(stage, finished, &table, 1);
        self.add_checks(&mut table, stage, finished, &joined);
        // Row groups can still be skipped by a key of this table.
        let best_first = pipelines.scan.best_first.clone().filter(|(key, _)| self.owner(key.column) == stage.table);
        let best_first = best_first.map(|(key, needed)| (crate::FirstKey { column: key.column - first, ..key }, needed));
        let scan = Scan { can_end_early: pipelines.scan.can_end_early, best_first, ..table.scan() };
        Ok(LastStage { scan, pipelines, sources, most_rows })
    }

    /// Only says which parts of a table can be skipped, but reads nothing. `checked` are finished tables in which its rows are going to
    /// be looked up.
    pub fn skipping(&self, table: usize, checked: &[usize], finished: &[Finished]) -> Scan {
        let of = &self.tables[table];
        let (mut scan, _) = Table::known(&of.schema, of.filter.iter().cloned().reduce(Expr::and).as_ref());
        self.know_ranges(&mut scan, table);
        checked.iter().for_each(|other| self.know_match(&mut scan, table, find(*other, finished)));
        scan.scan()
    }

    /// Reads some rows of a table, with the same `checked`.
    pub fn sampled(&self, table: usize, checked: &[usize], finished: &[Finished]) -> SampledTable {
        let mut scan = self.filtered(table, vec![]);
        // Only the filter has run when the keys are made.
        let known = scan.bounds.clone();
        let keys = self.keys_of(table).into_iter().map(|key| (key, scan.key_rows(&[&self.keys[key].of[&table]], &known))).collect();
        checked.iter().for_each(|other| self.know_match(&mut scan, table, find(*other, finished)));
        SampledTable { scan: scan.scan(), keys }
    }

    /// Starts with the filters of a stage. Its rows also have to pass some more conditions, which can't fail.
    fn scan_with_lookups(&self, stage: &Stage, finished: &[Finished], conditions: Vec<Expr>) -> Table<'_> {
        let mut table = self.filtered(stage.table, conditions);
        // They can run before the filter, which may be what rules out null.
        let known: Vec<Bounds> = table.schema.columns.iter().map(|column| column.bounds()).collect();
        for &other in stage.lookups.iter().chain(&stage.filters) {
            let finished = find(other, finished);
            let key: Vec<&Expr> = finished.stage.keys.iter().map(|key| &self.keys[*key].of[&stage.table]).collect();
            let key = table.key_rows(&key, &known);
            table.lookups.push(Lookup { table: other, key });
            self.know_match(&mut table, stage.table, finished);
        }
        table
    }

    /// Starts with the filters of a table.
    fn filtered(&self, table: usize, more: Vec<Expr>) -> Table<'_> {
        let of = &self.tables[table];
        let mut scan = Table::new(&of.schema, of.filter.iter().cloned().chain(more).reduce(Expr::and).as_ref());
        self.know_ranges(&mut scan, table);
        scan
    }

    /// The scan can skip rows whose key is smaller or larger than all of another table, going by what's known about whole tables.
    fn know_ranges(&self, scan: &mut Table, table: usize) {
        for key in self.keys.iter().filter(|key| key.of.contains_key(&table)) {
            let value = &key.of[&table];
            // Some files don't mention NaN in their statistics.
            if value.ty == Type::Text || key.of.values().any(|value| matches!(value.kind, ExprKind::FloatOrder(_))) {
                continue;
            }
            let bounds = |table: &usize| key.of[table].bounds(&|column| self.tables[*table].schema.columns[column].bounds());
            let (own, others) = (bounds(&table), key.of.keys().map(bounds));
            let (min, max) = others.fold((own.min, own.max), |(min, max), other| (min.max(other.min), max.min(other.max)));
            if min > own.min || max < own.max {
                let compare = |op, limit: i64| Expr::compare(op, value.clone(), Expr::constant(limit, value.ty));
                let range = [compare(Comparison::Ge, min), compare(Comparison::Le, max)];
                scan.conditions.extend(conditions(&range, &|number| scan.schema.columns[number].bounds()));
            }
        }
    }

    /// Adds what's known about rows of a table that have a match in a finished one. The scan can skip some of the others.
    fn know_match(&self, scan: &mut Table, table: usize, Finished { stage, key_values, .. }: &Finished) {
        for key in &stage.keys {
            let value = &self.keys[*key].of[&table];
            let mut known = vec![value.clone().is_present()];
            match key_values.get(key) {
                Some(KeyValues::Numbers { min, max, all }) => {
                    let compare = |op, limit: i64| Expr::compare(op, value.clone(), Expr::constant(limit, value.ty));
                    let range = [compare(Comparison::Ge, *min), compare(Comparison::Le, *max)];
                    // Some files don't mention NaN in their statistics.
                    if !matches!(value.kind, ExprKind::FloatOrder(_)) || *max <= value.ty.stored().infinity() {
                        scan.conditions.extend(conditions(&range, &|number| scan.schema.columns[number].bounds()));
                        scan.key_conditions.extend(column(value).zip(all.clone()).map(|(column, numbers)| KeyCondition { column, numbers }));
                    }
                    known.extend(range);
                }
                Some(KeyValues::Texts(range)) if let ExprKind::Column(column) = value.kind => {
                    scan.text_conditions.push(TextCondition { column, range: range.clone(), negated: false });
                }
                _ => {}
            }
            scan.bounds = narrow(&known, std::mem::take(&mut scan.bounds));
        }
    }

    /// The most rows that a row of a stage can turn into, once those of all tables below it are copied.
    fn most_copies(&self, stage: &Stage, finished: &[Finished]) -> usize {
        let copies = stage.lookups.iter().map(|table| {
            let other = find(*table, finished);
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

pub(super) fn find(table: usize, finished: &[Finished]) -> &Finished {
    finished.iter().find(|finished| finished.stage.table == table).expect("it was stored before")
}

impl Table<'_> {
    /// The position of a column that another scan has, where the columns of this table start at a number.
    fn same_column(&mut self, columns: &[PipelineColumn], position: usize, first: usize) -> usize {
        let PipelineColumn { number, ref function, of, ty, .. } = columns[position];
        let (number, of) = (number - first, of.map(|of| self.same_column(columns, of, first)));
        let nullable = self.schema.columns[number].nullable;
        self.find_or_add(PipelineColumn { number, function: function.clone(), of, comparison: None, concat: None, ty, nullable })
    }
}
