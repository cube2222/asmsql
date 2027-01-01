//! Pipelines for queries with joins. See [`Joins`].

use super::{RunningKey, Table, filter::{column, conditions, narrow}, links::{CopiedLink, StoredOrder}};
use crate::{
    Best, Bounds, Column, ColumnSource, Comparison, Error, Estimate, Expr, ExprKind, Facts, Finished, Joins, Keeps, KeyCondition, KeyRows, KeyValues, Lookup, PairFilter,
    PipelineColumn, Pipelines, Result, Scan, Stage, TextCondition, TextKeyCondition, Type,
    optimizer::joins::{ByRow, ColumnOf, JoinTable, find, plan_over, without_failing},
};
use std::borrow::Cow;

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
    /// What other tables find its rows by. It gets the rows that are left after all filters. A part of it can only be null if rows without
    /// a match are needed as well, or if it's from another table.
    pub key: KeyRows,
    /// If it helps to sort the rows with the same key, the numbers to sort them by. They are also in each key above, after everything else. If there are several, the rows are only
    /// sorted by one of them, and another one can be their [`StoredEnd`]. Which ones these are is decided once all rows are there.
    pub orders: Vec<StoredOrder>,
    /// Whether they always have to be sorted, because something else relies on that.
    pub is_sorted: bool,
    /// How many more numbers come after that one, which say in which order rows are that have the same.
    pub equal: usize,
    /// If a row that looks for a match here only gets one of the rows with the same key, which one, in this order.
    pub best: Option<Best>,
    /// The columns that are needed later: their numbers in the table, and their positions in the scan.
    pub columns: Vec<(usize, usize)>,
    /// Where the scan has the matches in other tables, by the number of these, and whether there was a match, by the number of the link.
    pub matches: Vec<(usize, ColumnSource)>,
    pub marks: Vec<(usize, ColumnSource)>,
    /// Whether it's enough to know which keys there are, and not which rows have them.
    pub only_keys: bool,
    /// Whether its rows may be read again, or come after all others if they have no match.
    pub is_read_again: bool,
}

/// Reads a table to mark rows of a stored one, which its scan looks up.
#[derive(Debug)]
pub struct MarkingStage {
    pub scan: Scan,
    pub link: usize,
    /// What else a row and one with the same key have to pass, so that they match.
    pub condition: Option<PairFilter>,
}

/// Reads the last table.
#[derive(Debug)]
pub struct LastStage {
    pub scan: Scan,
    /// The rest of the query, as if a single table had the columns of all.
    pub pipelines: Pipelines,
    /// Where each column of that scan comes from.
    pub sources: Vec<ColumnSource>,
    /// Like in [`StoredStage`].
    pub matches: Vec<(usize, ColumnSource)>,
    /// How matches are copied where there's more to it than just all of them.
    pub links: Vec<CopiedLink>,
    /// The stored table whose rows without a match come after all others.
    pub rest_of: Option<usize>,
    /// If every row only needs a single one of its matches in a stored table, which one. See [`Running`](crate::Running).
    pub running: Option<RunningStage>,
    /// Whether each key of the only table in `matches` is enough once: nothing is needed of the last table itself, and duplicates make no difference.
    pub once: bool,
    /// If set, the pipelines are only right for this many rows. With more, the query has to fail.
    pub most_rows: Option<usize>,
}

/// Reads finished groups, which only have the numbers of the rows that they belong to in some tables.
#[derive(Debug)]
pub struct Fetching {
    /// Of the table with the groups.
    pub scan: Scan,
    /// The rest of the query, as if that table also had the columns of the others.
    pub pipelines: Pipelines,
    pub sources: Vec<ColumnSource>,
    /// These tables, each with the position of the numbers in the scan.
    pub rows: Vec<(usize, usize)>,
}

/// The table whose rows are the groups, and whether a row counts for the last one of its matches and all before it, instead of the first one
/// and all after it. If it only counts [for some](crate::Running::is_between), it's added to the first one, and subtracted from the one after the last one.
#[derive(Clone, Copy, Debug)]
pub struct RunningStage {
    pub table: usize,
    pub descending: bool,
    pub is_between: bool,
}

/// The largest number of rows that can matter. With more, the bounds of sums would need more than 128 bits, and nobody could wait
/// for the result anyway.
const MOST_ROWS: usize = 1 << 60;

/// Some queries only work with up to this many rows, see `Stored::grouped`.
const FEW_ROWS: usize = u32::MAX as usize;

impl StoredStage {
    /// How many numbers of the key are about the [order](Self::orders). A text has two.
    pub fn width_of_orders(&self) -> usize {
        self.orders.iter().map(|order| 1 + order.by.ty.is_text() as usize).sum()
    }
}

impl Joins {
    /// The pipelines for a stage whose rows are stored.
    pub fn stored_stage(&self, stage: &Stage, finished: &[Finished]) -> StoredStage {
        let facts = self.stage_facts(stage, finished);
        let (best, keeps_all) = (self.best_of_stage(stage), self.keeps_all(stage, finished));
        let necessary = best.as_ref().map(|(order, _)| order.clone()).or_else(|| self.order_to_find_best(stage, finished));
        let is_sorted = necessary.is_some();
        let orders = necessary.map_or_else(|| self.useful_orders(stage, finished), |order| vec![(order, None)]);
        let own_key = |key: &usize| self.keys[*key].of.get(&stage.table);
        let has_all_keys = stage.keys.iter().all(|key| own_key(key).is_some());
        let keys: Vec<Expr> = stage.keys.iter().filter_map(own_key).cloned().collect();
        // Rows without a key never have a match. That only rules them out if they aren't needed without one.
        let conditions = keys.iter().chain(orders.iter().map(|(order, _)| order)).filter(|_| !keeps_all).map(|key| key.clone().is_present()).collect();
        let mut table = self.scan_with_lookups(&facts, stage, finished, conditions);
        let known = table.bounds.clone();
        // Rows without that number never have a match either.
        let new_order = |(by, is_smaller)| if best.is_some() { Some(StoredOrder { by, null: None, has_ties: true, is_smaller: None, numbers: None }) } else { StoredOrder::new(by, is_smaller, keeps_all, &known) };
        let orders: Vec<StoredOrder> = orders.into_iter().filter_map(new_order).collect();
        let of_equal = if best.is_some() { self.numbers_of_equal(stage.table) } else { vec![] };
        let equal = of_equal.len();
        let numbers: Vec<Expr> = orders.iter().map(StoredOrder::number).chain(of_equal).collect();
        let own_key = has_all_keys.then(|| table.key_rows(&keys.iter().chain(&numbers).collect::<Vec<_>>(), &known));
        // If a part of it is from its match in another table, that has to be there first.
        let key_across = (!has_all_keys).then(|| self.own_keys(stage, finished).into_iter().chain(numbers.iter().map(|number| self.among_all(stage.table, number))).collect::<Vec<_>>());
        let needed = self.needed_later(stage, finished).into_iter();
        let columns: Vec<(usize, usize)> = needed.map(|number| (number, table.column(&Expr::column(number, facts.columns[number].ty)))).collect();
        let (matches, marks) = self.matches(&mut table, stage, finished);
        let joined = self.joined_facts(stage, finished, &table, 1, false);
        let key = self.go_across(&mut table, stage, finished, &joined, key_across.as_deref()).or(own_key).expect("it's one of the two");
        let is_read_again = self.pending(stage, finished).any(|link| self.links[link].left.contains(&stage.table));
        let has_nothing = columns.is_empty() && orders.is_empty() && !is_read_again;
        let is_only_there = !self.is_copied(stage.table) || self.is_only_there(stage.table) && matches.is_empty() && marks.is_empty();
        let only_keys = has_nothing && is_only_there;
        StoredStage { scan: table.scan(), key, orders, is_sorted, equal, best: best.map(|(_, best)| best), columns, matches, marks, only_keys, is_read_again }
    }

    /// The pipelines for a stage that marks rows of a stored table.
    pub fn marking_stage(&self, stage: &Stage, finished: &[Finished]) -> MarkingStage {
        let stored = stage.marks.expect("it's one that marks rows");
        let link = self.link_between(stage.table, stored).expect("there's a link between them");
        let facts = self.stage_facts(stage, finished);
        let mut table = self.scan_with_lookups(&facts, stage, finished, vec![]);
        self.add_lookup(&mut table, stage.table, find(stored, finished), Keeps::Matched, None, None);
        let condition = self.pair_filter(&self.links[link].rest, stored, stage.table, &mut table, finished);
        MarkingStage { scan: table.scan(), link, condition }
    }

    /// The pipelines for a stage that finds the best match for each row of a stored table. Its last lookup returns which row of that table each of its own ones belongs to: the
    /// first one that isn't earlier, if the best match is the latest. The numbers of its keys say which one is the best of those that belong to the same row.
    pub fn finding_stage(&self, stage: &Stage, finished: &[Finished]) -> StoredStage {
        let stored = stage.marks.expect("it's one that marks rows");
        let link = &self.links[self.link_between(stage.table, stored).expect("there's a link between them")];
        let (best, times) = (link.best.as_ref().expect("it looks for the best match"), self.times(link).expect("that's possible"));
        let facts = self.stage_facts(stage, finished);
        let mut table = self.scan_with_lookups(&facts, stage, finished, vec![]);
        let condition = self.pair_filter(&link.rest, stored, stage.table, &mut table, finished);
        let first = if best.is_largest { Best::First } else { Best::Last };
        let of_stored = find(stored, finished);
        self.add_lookup(&mut table, stage.table, of_stored, Keeps::Matched, condition, Some(first));
        // Now it's known exactly how late the last one is.
        let limit = of_stored.order_range.and_then(|(min, max)| (if best.is_largest { max } else { min }).checked_sub(times.offset));
        if let Some(limit) = limit.filter(|_| times.right.find(|expr| matches!(expr.kind, ExprKind::FloatOrder(_))).is_empty()) {
            let limit = Expr::compare(times.op, times.right.clone(), Expr::constant(limit, times.right.ty));
            table.conditions.extend(conditions(&[limit], &|number| table.all.of(number)));
        }
        let known = table.bounds.clone();
        let of_equal = self.numbers_of_equal(stage.table);
        let numbers: Vec<&Expr> = [&times.right].into_iter().chain(&of_equal).collect();
        let key = table.key_rows(&numbers, &known);
        let needed = self.needed_later(stage, finished).into_iter();
        let columns = needed.map(|number| (number, table.column(&Expr::column(number, facts.columns[number].ty)))).collect();
        let (matches, marks) = self.matches(&mut table, stage, finished);
        let joined = self.joined_facts(stage, finished, &table, 1, false);
        self.go_across(&mut table, stage, finished, &joined, None);
        let last = if best.is_largest { Best::Last } else { Best::First };
        StoredStage { scan: table.scan(), key, orders: vec![], is_sorted: false, equal: of_equal.len(), best: Some(last), columns, matches, marks, only_keys: false, is_read_again: false }
    }

    /// The pipelines for the last stage. All others are finished, so it's known how many rows there can be.
    /// `can_run` says whether it may do without some pairs. With `by_row`, it's only up to the groups.
    pub fn last_stage(&self, stage: &Stage, finished: &[Finished], can_run: bool, by_row: Option<&ByRow>) -> Result<LastStage> {
        let own_facts = self.stage_facts(stage, finished);
        let mut table = self.scan_with_lookups(&own_facts, stage, finished, vec![]);
        let (matches, marks) = self.matches(&mut table, stage, finished);
        let (links, covered) = self.copied_links(stage, &mut table, finished);
        let left_for_the_end = self.left_for_the_end(stage, finished, &covered);
        let running = self.running.as_ref().filter(|running| can_run && self.can_run_on(running, stage, finished, &left_for_the_end));
        let running = running.and_then(|running| {
            let PairFilter { range: Some(range), filter: None } = links.iter().find(|link| link.table == running.table)?.condition.as_ref()? else { return None };
            let is_between = range.from.is_some() && range.to.is_some();
            (is_between == running.is_between).then(|| (running, RunningStage { table: running.table, is_between, descending: !is_between && range.to.is_some() }))
        });
        let build_over = |facts: Facts| match running {
            Some((running, RunningStage { descending, .. })) => {
                let mut facts = facts;
                self.are_missing_for_rows_of(running, &mut facts);
                let rows = facts.columns.iter_mut().zip(&self.columns).filter(|(_, of)| matches!(of, ColumnOf::Row(_)));
                rows.for_each(|(column, _)| column.bounds.max = find(running.table, finished).rows.saturating_sub(1) as i64);
                Pipelines::with_running(&plan_over(&running.rest, facts, std::iter::empty()), self.hashing, Some(RunningKey { key: running.key, descending }))
            }
            None => Pipelines::new(&plan_over(by_row.map_or(&self.rest, |by_row| &by_row.groups), facts, left_for_the_end.iter().cloned()), self.hashing),
        };
        let is_there = |column: &PipelineColumn, columns: &[PipelineColumn]| match self.columns.get(column.number) {
            Some(ColumnOf::Table(of)) if (*of != stage.table || stage.again) && !column.is_calculated(columns) => {
                find(*of, finished).columns.iter().any(|(number, _)| self.tables[*of].first + number == column.number)
            }
            _ => true,
        };
        let build = |most_rows: usize| {
            let facts = self.joined_facts(stage, finished, &table, most_rows, true);
            let pipelines = build_over(facts.clone())?;
            let columns = &pipelines.scan.columns;
            if columns.iter().all(|column| is_there(column, columns)) {
                return Ok(pipelines);
            }
            // Knowing more can also mean that more is needed: once a condition is false for all rows, nothing else follows from it. But what was known at first decided
            // what to store, so that doesn't need anything else.
            build_over(Facts { columns: self.facts(true).columns, ..facts })
        };
        let possible = match running {
            Some((running, _)) => {
                // One or two matches for each row, and then the rows of the table on their own.
                let stored = find(running.table, finished);
                let rows = self.most_rows(stage, finished).div_ceil(stored.most_matches.max(1));
                rows.saturating_mul(1 + running.is_between as usize).saturating_add(stored.rows)
            }
            None => self.most_rows(stage, finished),
        };
        let (pipelines, most_rows) = match build(possible) {
            // If a single key has many matches, there are usually far fewer rows than what's possible.
            Err(Error::Unsupported(_)) if possible > FEW_ROWS => (build(FEW_ROWS)?, Some(FEW_ROWS)),
            pipelines => (pipelines?, None),
        };
        let sources = self.sources(&pipelines.scan.columns, stage.table, &mut table, finished, &marks);
        let joined = self.joined_facts(stage, finished, &table, 1, false);
        self.go_across(&mut table, stage, finished, &joined, None);
        // All of these rows come on their own anyway.
        let rest_of = self.rest_of(stage).filter(|_| running.is_none());
        // Row groups can still be skipped by a key of this table, unless rows without a match in there are needed.
        let own_column = |column: usize| (self.columns[column] == ColumnOf::Table(stage.table) && rest_of.is_none()).then(|| column - self.tables[stage.table].first);
        let best_first = pipelines.scan.best_first.clone().and_then(|best| best.with_columns(own_column));
        let scan = Scan { can_end_early: pipelines.scan.can_end_early, best_first, ..table.scan() };
        let running = running.map(|(_, stage)| stage);
        // Then all rows with the same matches are the same.
        let is_needed = |source: &ColumnSource| matches!(source, ColumnSource::Scan(_) | ColumnSource::Lookup(_));
        let is_only_there = self.is_only_there(stage.table) && !sources.iter().any(is_needed);
        let once = is_only_there && links.is_empty() && rest_of.is_none() && matches.len() == 1;
        Ok(LastStage { scan, pipelines, sources, matches, links, rest_of, running, once, most_rows })
    }

    /// The pipelines for what comes after the groups of the last stage, which are a table with these columns.
    pub fn fetching(&self, by_row: &ByRow, groups: &Facts, finished: &[Finished]) -> Result<Fetching> {
        let own = groups.columns.len();
        let fetched = by_row.fetched.iter().map(|(table, number)| {
            let known = find(*table, finished).columns[number];
            Column::new(self.tables[*table].facts.columns[*number].ty, Bounds { nullable: known.nullable || self.can_be_missing(*table), ..known })
        });
        let facts = Facts { columns: groups.columns.iter().copied().chain(fetched).collect(), ..*groups };
        let pipelines = Pipelines::new(&by_row.then_over(facts), self.hashing)?;
        let columns = &pipelines.scan.columns;
        let mut table = Table::new(groups, None);
        let source = |position: usize| match columns[position].number.checked_sub(own) {
            _ if columns[position].is_calculated(columns) => ColumnSource::Calculated,
            None => ColumnSource::Scan(table.same_column(columns, position, 0)),
            Some(number) => {
                let (table, column) = by_row.fetched[number];
                ColumnSource::Stored { table, column }
            }
        };
        let sources = (0..columns.len()).map(source).collect();
        let rows = by_row.tables.iter().enumerate().map(|(number, rows)| (rows.table, table.column(&Expr::column(number, Type::Int32)))).collect();
        let scan = Scan { enough: pipelines.scan.enough, can_end_early: pipelines.scan.can_end_early, ..table.scan() };
        Ok(Fetching { scan, pipelines, sources, rows })
    }

    /// Where each column of joined rows comes from, given the scan of the last table and what it knows about links.
    pub(super) fn sources(&self, columns: &[PipelineColumn], own: usize, table: &mut Table, finished: &[Finished], marks: &[(usize, ColumnSource)]) -> Vec<ColumnSource> {
        let mut source = |position: usize| {
            let number = columns[position].number;
            if columns[position].is_calculated(columns) {
                return ColumnSource::Calculated;
            }
            // After the columns of all tables come those that only groups of the last one have, see `EarlyStage`.
            let Some(of) = self.columns.get(number) else {
                return ColumnSource::Scan(table.same_column(columns, position, self.columns.len() - self.tables[own].facts.columns.len()));
            };
            match *of {
                ColumnOf::Table(of) if of == own => ColumnSource::Scan(table.same_column(columns, position, self.tables[own].first)),
                ColumnOf::Table(of) => ColumnSource::Stored { table: of, column: number - self.tables[of].first },
                ColumnOf::Present(of) => ColumnSource::Present(of),
                ColumnOf::Mark(link) => marks.iter().find(|(other, _)| *other == link).map_or_else(
                    || {
                        let table = finished.iter().rfind(|finished| finished.marks.contains(&link)).expect("something has stored it").stage.table;
                        ColumnSource::Mark { table, link }
                    },
                    |(_, source)| *source,
                ),
                ColumnOf::Row(of) => ColumnSource::Row(of),
                ColumnOf::Pair => ColumnSource::Present(own),
                ColumnOf::Sign => ColumnSource::Sign,
                ColumnOf::Nothing => unreachable!("nobody uses it"),
            }
        };
        (0..columns.len()).map(&mut source).collect()
    }

    /// Only says which parts of a table can be skipped, but reads nothing. `checked` are finished tables in which its rows are going to
    /// be looked up.
    pub fn skipping(&self, table: usize, checked: &[usize], finished: &[Finished]) -> Scan {
        let of = &self.tables[table];
        let (mut scan, _) = Table::known(&of.facts, of.filter.iter().cloned().reduce(Expr::and).as_ref());
        self.know_ranges(&mut scan, table);
        self.know_matches(&mut scan, table, checked, finished);
        scan.scan()
    }

    fn know_matches(&self, scan: &mut Table, table: usize, checked: &[usize], finished: &[Finished]) {
        for other in checked.iter().filter(|other| self.needs_match(table, **other) == Some(true)) {
            self.know_match(scan, table, find(*other, finished));
        }
    }

    /// Reads some rows of a table, with the same `checked`.
    pub fn sampled(&self, table: usize, checked: &[usize], finished: &[Finished]) -> SampledTable {
        let mut scan = self.filtered(&self.tables[table].facts, table, vec![]);
        // Only the filter has run when the keys are made.
        let known = scan.bounds.clone();
        let mut key_rows = |key: &Expr| {
            // The query may never get to a row for which it fails.
            let quiet = without_failing(key);
            scan.key_rows(&[quiet.as_ref().unwrap_or(key)], &known)
        };
        let keys = self.keys_of(table).into_iter().map(|key| (key, key_rows(&self.keys[key].of[&table]))).collect();
        self.know_matches(&mut scan, table, checked, finished);
        SampledTable { scan: scan.scan(), keys }
    }

    /// Starts with the filters of a stage. Its rows also have to pass some more conditions, which can't fail.
    fn scan_with_lookups<'s>(&self, facts: &'s Facts, stage: &Stage, finished: &[Finished], conditions: Vec<Expr>) -> Table<'s> {
        let mut table = if stage.again {
            let marks = self.conditions_of_marks(stage.table, finished);
            Table::new(facts, conditions.into_iter().chain(marks).reduce(Expr::and).as_ref())
        } else {
            self.filtered(facts, stage.table, conditions)
        };
        self.add_lookups(&mut table, stage, finished);
        table
    }

    /// Adds all lookups of a stage.
    pub(super) fn add_lookups(&self, table: &mut Table, stage: &Stage, finished: &[Finished]) {
        for &other in &stage.lookups {
            self.look_up(table, stage.table, other, finished);
        }
        for &other in &stage.filters {
            self.add_lookup(table, stage.table, find(other, finished), Keeps::Matched, None, None);
        }
    }

    /// Adds a lookup in a finished table.
    pub(super) fn add_lookup(&self, table: &mut Table, own: usize, finished: &Finished, keeps: Keeps, condition: Option<PairFilter>, best: Option<Best>) {
        let key = if self.is_after_others(own, finished) {
            // Once all others are there, `go_across` makes it.
            KeyRows::default()
        } else {
            // It can run before the filter, which may be what rules out null.
            let known: Vec<Bounds> = table.all.all_bounds();
            table.key_rows(&finished.stage.keys.iter().map(|key| &self.keys[*key].of[&own]).collect::<Vec<_>>(), &known)
        };
        table.lookups.push(Lookup { table: finished.stage.table, key, keeps, condition, best });
        if keeps == Keeps::Matched {
            self.know_match(table, own, finished);
        }
    }

    /// Starts with the filters of a table, and more conditions, which can't fail.
    pub(super) fn filtered<'s>(&self, facts: &'s Facts, table: usize, more: Vec<Expr>) -> Table<'s> {
        let JoinTable { filter, then, .. } = &self.tables[table];
        let mut scan = Table::new(facts, filter.iter().cloned().chain(more).reduce(Expr::and).as_ref());
        if !then.is_empty() {
            scan.filter_more(then);
        }
        self.know_ranges(&mut scan, table);
        scan
    }

    /// The scan can skip rows whose key is smaller or larger than all of another table, going by what's known about whole tables.
    fn know_ranges(&self, scan: &mut Table, table: usize) {
        for (number, key) in self.keys.iter().enumerate().filter(|(_, key)| key.of.contains_key(&table)) {
            let value = &key.of[&table];
            // Some files don't mention NaN in their statistics.
            if value.ty.is_text() || key.of.values().any(|value| matches!(value.kind, ExprKind::FloatOrder(_))) {
                continue;
            }
            let bounds = |table: &usize| key.of[table].bounds(&|column| self.tables[*table].facts.of(column));
            let (own, others) = (bounds(&table), key.of.keys().filter(|other| self.can_filter(**other, table, number)).map(bounds));
            let (min, max) = others.fold((own.min, own.max), |(min, max), other| (min.max(other.min), max.min(other.max)));
            if min > own.min || max < own.max {
                let compare = |op, limit: i64| Expr::compare(op, value.clone(), Expr::constant(limit, value.ty));
                let range = [compare(Comparison::Ge, min), compare(Comparison::Le, max)];
                scan.conditions.extend(conditions(&range, &|number| scan.all.of(number)));
            }
        }
        let limits = self.limits_by_others(table);
        scan.conditions.extend(conditions(&limits, &|number| scan.all.of(number)));
    }

    /// Adds what's known about rows of a table that have a match in a finished one. The scan can skip some of the others.
    fn know_match(&self, scan: &mut Table, table: usize, Finished { stage, key_values, .. }: &Finished) {
        for (key, value) in stage.keys.iter().filter_map(|key| Some((key, self.keys[*key].of.get(&table)?))) {
            let mut known = vec![value.clone().is_present()];
            match key_values.get(key) {
                Some(KeyValues::Numbers { min, max, all }) => {
                    let compare = |op, limit: i64| Expr::compare(op, value.clone(), Expr::constant(limit, value.ty));
                    let range = [compare(Comparison::Ge, *min), compare(Comparison::Le, *max)];
                    // Some files don't mention NaN in their statistics.
                    if !matches!(value.kind, ExprKind::FloatOrder(_)) || *max <= value.ty.stored().infinity() {
                        scan.conditions.extend(conditions(&range, &|number| scan.all.of(number)));
                        scan.key_conditions.extend(column(value).zip(all.clone()).map(|(column, numbers)| KeyCondition { column, numbers }));
                    }
                    known.extend(range);
                }
                Some(KeyValues::Texts { range, all }) if let ExprKind::Column(column) = value.kind => {
                    scan.text_conditions.push(TextCondition { column, range: range.clone(), negated: false });
                    scan.text_key_conditions.extend(all.clone().map(|texts| TextKeyCondition { column, texts }));
                }
                _ => {}
            }
            scan.bounds = narrow(&known, std::mem::take(&mut scan.bounds));
        }
    }

    /// The most rows that a row of a table can turn into, once those of all tables below it are copied. `stage` is its last one.
    fn most_copies(&self, stage: &Stage, finished: &[Finished]) -> usize {
        let copied = self.children(stage, finished).into_iter().map(|table| find(table, finished)).filter(|other| self.is_copied_from(other));
        let copies = copied.map(|other| {
            other.most_matches.max(1).saturating_mul(self.most_copies(&other.stage, finished))
        });
        copies.fold(1, usize::saturating_mul)
    }

    /// The most rows that there can be after the last stage.
    pub fn most_rows(&self, last: &Stage, finished: &[Finished]) -> usize {
        let own = if last.again { find(last.table, finished).rows } else { self.tables[last.table].facts.most_rows };
        let without_match = self.rest_of(last).map_or(0, |table| {
            let other = find(table, finished);
            other.rows.saturating_mul(self.most_copies(&other.stage, finished))
        });
        own.saturating_mul(self.most_copies(last, finished)).saturating_add(without_match).min(MOST_ROWS)
    }

    /// The columns of all inputs, with what's known about them in rows that have a match in all lookups. Some tables can have no row: after the last stage, or if an outer join adds them.
    pub(super) fn joined_facts(&self, last: &Stage, finished: &[Finished], table: &Table, most_rows: usize, is_end: bool) -> Facts {
        let mut facts = self.facts(is_end);
        let mut set = |table: usize, number: usize, known: Bounds| {
            let column = &mut facts.columns[self.tables[table].first + number];
            *column = Column::new(column.ty, Bounds { nullable: known.nullable || is_end && self.can_be_missing(table) || self.is_optional(last.table, table), ..known });
        };
        for other in finished {
            other.columns.iter().for_each(|(number, bounds)| set(other.stage.table, *number, *bounds));
        }
        let own = self.tables[last.table].facts.columns.len();
        table.bounds[..own].iter().enumerate().for_each(|(number, bounds)| set(last.table, number, *bounds));
        for (column, of) in facts.columns.iter_mut().zip(&self.columns) {
            if let ColumnOf::Row(table) = of
                && let Some(finished) = finished.iter().rfind(|finished| finished.stage.table == *table)
            {
                // There can also be the one that stands for no match.
                column.bounds.max = finished.rows as i64;
            }
        }
        Facts { most_rows, estimated_rows: self.tables[last.table].facts.estimated_rows.min(Estimate(most_rows)), ..facts }
    }

    /// The columns of a table for a stage. If it's read again, these are followed by its matches in other tables, and by whether some
    /// links have a match.
    fn stage_facts(&self, stage: &Stage, finished: &[Finished]) -> Cow<'_, Facts> {
        let facts = &self.tables[stage.table].facts;
        if !stage.again {
            return Cow::Borrowed(facts);
        }
        let stored = find(stage.table, finished);
        let mut columns = facts.columns.clone();
        for (number, known) in &stored.columns {
            columns[*number] = Column::new(columns[*number].ty, *known);
        }
        columns.extend(stored.matches.iter().map(|_| Column::any(Type::Int32, false)));
        columns.extend(self.marks_of(stage.table, finished).iter().map(|_| Column::any(Type::Boolean, false)));
        Cow::Owned(Facts::exact(stored.rows, columns))
    }
}

impl Table<'_> {
    /// The position of a column that another scan has, where the columns of this table start at a number.
    fn same_column(&mut self, columns: &[PipelineColumn], position: usize, first: usize) -> usize {
        let PipelineColumn { number, ref function, of, ty, .. } = columns[position];
        let (number, of) = (number - first, of.map(|of| self.same_column(columns, of, first)));
        let nullable = self.all.of(number).nullable;
        self.find_or_add(PipelineColumn { number, function: function.clone(), of, comparison: None, made: None, codes_of: None, ty, nullable })
    }
}
