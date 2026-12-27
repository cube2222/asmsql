//! Runs the tables around a subquery first, if there may be few rows of these left:
//!
//! ```text
//! SELECT ... FROM a JOIN b ON a.x = b.x LEFT JOIN (SELECT k, string_agg(s, ', ') FROM large GROUP BY k) AS t ON t.k = a.k
//!
//! before: all groups of `large`  →  a joined with b and these
//! after:  a joined with b  →  the groups of `large` that have a match there  →  both joined
//! ```
//!
//! Whether that pays off is only known once the first join has run. So it's only tried if it's far less work than the subqueries, and it stops if it returns too
//! many rows. Then everything runs as before.

use super::{Planner, SubqueryFilters, duplicates::Groups, narrow::FEW};
use crate::{Aggregate, Bounds, Expr, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, plan::{Numbering, conditions_of}};
use std::collections::BTreeSet;

/// Running the tables around subqueries in vain may take one part in this many of the time that the subqueries take.
const BUDGET: usize = 20;

/// About how many nanoseconds of a thread each row of these tables takes, and each one that's left and stored. Those can have several texts.
const OUTER_ROW: usize = 16;
const STORED_ROW: usize = 150;

/// The same for everything else that a part takes, such as generating its code, while most threads have nothing to do.
const PART: usize = 4_000_000;

/// Filtering a subquery is only worth it if it has at least this many times as many groups as there are rows that filter it. Otherwise, it would have most of its
/// groups anyway, and looking up each row takes about as long as adding it to a group.
pub const MORE_GROUPS: usize = 8;

/// How much work a subquery is, going by what's known about its tables.
pub struct Work {
    /// How many rows it reads, and about how many nanoseconds of a thread each of them takes.
    pub rows: usize,
    each: usize,
    /// It can't have more groups than this. Without any, these are the rows.
    pub groups: usize,
}

impl Work {
    /// How many rows of a single table may be stored in vain, after filtering this many. It's more likely that few of them are left than for joins, and only some
    /// columns are stored, so that's a bit more generous.
    pub fn most_stored(&self, rows: usize) -> usize {
        const BUDGET: usize = 10;
        const FILTERED_ROW: usize = 4;
        const STORED_ROW: usize = 50;
        (self.rows.saturating_mul(self.each) / BUDGET).saturating_sub(rows.saturating_mul(FILTERED_ROW).saturating_add(PART)) / STORED_ROW
    }
}

impl Planner<'_> {
    /// Gives the tables around subqueries a query of their own.
    pub(super) fn try_outer_first(&mut self, number: usize) -> bool {
        let state = &self.states[number];
        if self.options.filters == SubqueryFilters::Never || state.has_tried_outer || self.is_fixed(number) {
            return false;
        }
        let (plan, Some(connections)) = (&self.program.queries[number].plan, &state.connections) else { return false };
        let Plan::Join { inputs, tree } = plan.source() else { return false };
        let (tables, numbers) = (plan.tables(), plan.numbers_of_tables());
        let subqueries: Vec<usize> = {
            let is_subquery = self.are_subqueries(plan);
            (0..tables.len()).filter(|table| is_subquery(*table)).collect()
        };
        if subqueries.is_empty() {
            return false;
        }
        let is_base = |input: usize| numbers.iter().position(|number| *number == input).is_some_and(|table| !matches!(tables[table].0, Origin::Query(_)));
        let Some((tree, core)) = tree.with_core(&is_base, &Numbering::new(inputs)) else { return false };
        let position = |input: &usize| numbers.iter().position(|number| number == input).expect("it's a table");
        let core_tables: Vec<usize> = core.iter().map(position).collect();
        // If there are too many rows, the tables are read once more.
        if core_tables.iter().any(|table| matches!(tables[*table].0, Origin::Table(source) if self.sources[*source].is_slow)) {
            return false;
        }
        // Only those count that it could filter.
        let filtered = subqueries.iter().filter(|subquery| core_tables.iter().any(|table| connections.can_narrow(*table, **subquery)));
        let filtered: Vec<Work> = filtered.filter_map(|subquery| if let Origin::Query(query) = tables[*subquery].0 { Some(self.work_of(*query)) } else { None }).collect();
        let own = core_tables.iter().map(|table| self.rows_of(tables[*table].0, tables[*table].1)).sum::<usize>();
        let others = filtered.iter().map(|work| work.rows.saturating_mul(work.each)).sum::<usize>();
        let most = match self.options.filters {
            SubqueryFilters::Always => usize::MAX - 1,
            // As many as there's time for.
            _ => filtered.iter().map(|work| work.groups / MORE_GROUPS).max().unwrap_or(0).min((others / BUDGET).saturating_sub(own.saturating_mul(OUTER_ROW).saturating_add(PART)) / STORED_ROW),
        };
        if filtered.is_empty() || most == 0 {
            return false;
        }
        let plan = plan.over_tables(Plan::Join { inputs: inputs.clone(), tree }, &Expr::clone);
        let mut added = None;
        let Some(plan) = plan.with_own_table(&core, &mut |part| *added.insert(self.add_separate(part))) else {
            self.states[number].has_tried_outer = true;
            return false;
        };
        let part = added.expect("it has a query now");
        self.states[part].most = Some(most);
        self.set_plan(number, plan);
        self.states[number].has_tried_outer = true;
        true
    }

    /// The tables around the subqueries of a query, if they should run first.
    pub(super) fn outer_first(&self, number: usize) -> Option<usize> {
        self.program.queries[number].plan.queries().into_iter().find(|inner| self.states[*inner].most.is_some())
    }

    /// For choosing what runs first: about how many rows a query may have to look at. Those that have filters often have few rows, or even none, and then others may
    /// not have to run at all. How much a filter removes is only a guess.
    pub(super) fn likely_rows(&self, number: usize) -> usize {
        const LEFT: u32 = 10;
        let plan = &self.program.queries[number].plan;
        let rows = |(origin, facts): (&Origin, &Facts)| origin.queries().into_iter().map(|inner| self.likely_rows(inner)).max().unwrap_or_else(|| self.rows_of(origin, facts));
        let rows = plan.tables().into_iter().map(rows).max().unwrap_or(0);
        let filtered = self.conditions_of_tables(number).iter().filter(|conditions| !conditions.is_empty()).count();
        rows / LEFT.pow(filtered.min(5) as u32) as usize
    }

    /// Whether the result of another subquery could filter this one, but not the other way around, such as with `LEFT JOIN`. Then this one should wait.
    pub(super) fn can_be_filtered(&self, number: usize, query: usize) -> bool {
        let (plan, Some(connections)) = (&self.program.queries[number].plan, &self.states[number].connections) else { return false };
        let queries: Vec<Option<usize>> = plan.tables().into_iter().map(|(origin, _)| if let Origin::Query(query) = origin { Some(*query) } else { None }).collect();
        let (own, others): (Vec<usize>, Vec<usize>) = (0..queries.len()).filter(|table| queries[*table].is_some()).partition(|table| queries[*table] == Some(query));
        own.iter().any(|own| others.iter().any(|other| connections.can_narrow(*other, *own) && !connections.can_narrow(*own, *other)))
    }

    /// Filters subqueries by results that are there already, if these have few rows.
    pub(super) fn narrow_by_results(&mut self, number: usize) -> bool {
        if !self.can_narrow() {
            return false;
        }
        let (plan, Some(connections)) = (&self.program.queries[number].plan, &self.states[number].connections) else { return false };
        let tables = plan.tables();
        let narrowings = connections.narrowings(&self.are_subqueries(plan)).into_iter().filter_map(|narrowing| {
            let (&Origin::Stored(part), &Origin::Query(query)) = (tables[narrowing.table].0, tables[narrowing.subquery].0) else { return None };
            let (rows, work) = (tables[narrowing.table].1.most_rows, self.work_of(query));
            let is_small = rows <= (work.groups / MORE_GROUPS).min(work.rows / FEW) || self.options.filters == SubqueryFilters::Always;
            // Joins that run on their own do that because they don't fit together with the others, which may be just this one.
            let is_new = !self.states[query].is_separate && !self.states[query].narrowed_by.contains(&part);
            (is_small && is_new).then_some((query, part, narrowing.keys))
        });
        let narrowings: Vec<_> = narrowings.collect();
        narrowings.into_iter().fold(false, |is_better, (query, part, keys)| self.narrow(query, part, &keys, false) | is_better)
    }
    /// The times are rough: with 10 million rows of integers, it was 4 ns for 1,000 groups, 9 for 100,000 and 24 for 10 million. Putting texts together took 80
    /// to 400 ns, depending on how long they are. The others are a guess.
    pub(super) fn work_of(&self, number: usize) -> Work {
        let plan = &self.program.queries[number].plan;
        let rows = self.rows_read(plan);
        let mut work = Work { rows, each: 4, groups: rows };
        let operators = plan.operators();
        if let Some(Plan::Aggregate { keys, aggregates, .. }) = operators.first() {
            let known = self.known_values(plan);
            let values = |key: &Expr| {
                let Bounds { min, max, .. } = key.bounds(&|number| known[number]);
                if key.ty.is_text() { usize::MAX } else { usize::try_from(max as i128 - min as i128 + 2).unwrap_or(usize::MAX) }
            };
            work.groups = keys.iter().map(values).fold(1, usize::saturating_mul).min(rows);
            let has_texts = |aggregate: &Aggregate| aggregate.needs_all_values() || aggregate.value().is_some_and(|value| value.ty.is_text() && !aggregate.is_count());
            work.each = match work.groups {
                _ if aggregates.iter().any(|aggregate| matches!(aggregate, Aggregate::Concat(_))) => 100,
                1_000_000.. => 24,
                _ if aggregates.iter().any(has_texts) => 20,
                100_000.. => 9,
                _ => 4,
            };
        }
        if operators.iter().any(|operator| matches!(operator, Plan::Window { .. })) {
            work.each = work.each.max(50);
        }
        // What it reads can be more work than the query itself.
        plan.queries().into_iter().map(|inner| self.work_of(inner)).fold(work, |work, inner| Work { each: work.each.max(inner.each), ..work })
    }
}

impl Planner<'_> {
    /// The same as [`Plan::bounds_of_tables`], also for the results of queries that haven't run yet, as far as their columns come from tables.
    fn known_values(&self, plan: &Plan) -> Vec<Bounds> {
        let mut known = plan.bounds_of_tables();
        for ((origin, _), columns) in plan.tables().into_iter().zip(plan.columns_of_tables()) {
            let Origin::Query(query) = origin else { continue };
            let Query { plan, outputs, .. } = &self.program.queries[*query];
            let below = self.known_values(plan);
            for (position, column) in outputs.iter().enumerate() {
                let ty = self.program.queries[*query].columns()[position].ty;
                if let Some(value) = plan.before_grouping(Expr::column(position, ty)) {
                    known[columns.start + column] = value.bounds(&|number| below[number]);
                }
            }
        }
        known
    }
}

impl Plan {
    /// What's known about the columns that come from its tables.
    pub(super) fn bounds_of_tables(&self) -> Vec<Bounds> {
        let of = |facts: &Facts| facts.columns.iter().map(|column| column.bounds).collect::<Vec<_>>();
        match self.source() {
            Plan::Join { inputs, .. } => inputs.iter().flat_map(|input| if let JoinInput::Table { facts, .. } = input { of(facts) } else { vec![Bounds::new(0, 1)] }).collect(),
            _ => self.tables().into_iter().flat_map(|(_, facts)| of(facts)).collect(),
        }
    }
}

impl JoinTree {
    /// The same tree with a part that joins at least two tables, all of which have to be of this kind. It's the one on the outermost left that has no others.
    /// Also returns its inputs.
    fn with_core(&self, is_own: &dyn Fn(usize) -> bool, numbering: &Numbering) -> Option<(JoinTree, BTreeSet<usize>)> {
        let is_free = |tree: &JoinTree| tree.tables().into_iter().all(is_own);
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => {
                if is_free(self) {
                    return None;
                }
                if let [only] = &parts[..] {
                    // A filter above something else.
                    let (only, core) = only.with_core(is_own, numbering)?;
                    return Some((JoinTree::Inner { parts: vec![only], on: on.clone() }, core));
                }
                let (tree, core) = JoinTree::with_some_first(parts, on, numbering, &|part| is_free(&parts[part]));
                let JoinTree::Inner { parts, .. } = &tree else { unreachable!("it's an inner join") };
                (core.len() > 1 && parts[0].is_connected(numbering)).then_some((tree, core))
            }
            JoinTree::Other { kind: JoinKind::Full, .. } => None,
            JoinTree::Other { kind, left, right, on } => {
                let (left, core) = if is_free(left) {
                    let core: BTreeSet<usize> = left.tables().into_iter().collect();
                    if core.len() < 2 {
                        return None;
                    }
                    ((**left).clone(), core)
                } else {
                    left.with_core(is_own, numbering)?
                };
                Some((JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: on.clone() }, core))
            }
        }
    }

    /// Whether an inner join has enough conditions about several of its parts. Otherwise, all of their rows would be combined.
    fn is_connected(&self, numbering: &Numbering) -> bool {
        let JoinTree::Inner { parts, on } = self else { return true };
        let columns = JoinTree::columns_of_parts(parts, numbering);
        let mut connected = Groups::new(parts.len());
        for condition in conditions_of(on) {
            connected.connect((0..parts.len()).filter(|part| !columns[*part].is_disjoint(&condition.column_numbers())));
        }
        (0..parts.len()).all(|part| connected.of(part) == connected.of(0))
    }
}
