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

use super::{Planner, SubqueryFilters, duplicates::Groups, narrow::{FEW, Narrowing}};
use crate::{Aggregate, Bounds, Column, Expr, Facts, JoinInput, JoinTree, Origin, Plan, Query, Type, plan::{Numbering, conditions_of}};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Running the tables around subqueries in vain may take one part in this many of the time that the subqueries take.
const BUDGET: usize = 20;

/// About how many nanoseconds of a thread each row of these tables takes, and each one that's left and stored. Those can have several texts.
const OUTER_ROW: usize = 16;
pub(super) const STORED_ROW: usize = 150;

/// The same for everything else that a part takes, such as generating its code, while most threads have nothing to do.
pub(super) const PART: usize = 4_000_000;

/// With fewer groups than this, adding a row to one takes no longer than looking up whether it's needed. Then only far fewer rows may filter a subquery: one in this many of its groups. That
/// only rules out what can't be worth it. Whether it is depends on how many rows are left, which is only known [later](super::in_vain).
const HARDLY_ANY_GROUPS: usize = 2000;
const FAR_FEWER: usize = 8;

/// How much work a subquery is, going by what's known about its tables.
pub struct Work {
    /// How many rows it reads, and about how many nanoseconds of a thread each of them takes.
    pub rows: usize,
    each: usize,
    /// How many groups it can have at most, if it has any.
    pub(super) groups: usize,
    /// How many rows may filter it so that it's worth it. Otherwise, it would have most of its rows or groups anyway.
    pub most_filtering: usize,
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
        // Only those count that it could filter. Not if they are made from the rows of that table, because then they only have what's needed, unless some of these rows are left out here.
        let is_whole = core_tables.iter().all(|table| !connections.tables[*table].is_filtered());
        let is_in_vain = |narrowing: &Narrowing| match (tables[narrowing.table].0, tables[narrowing.subquery].0) {
            (Origin::Stored(part), Origin::Query(query)) if is_whole => narrowing.keys.iter().all(|(outer, own)| self.is_made_from(*query, own, *part, outer, &mut HashSet::new())),
            _ => false,
        };
        let narrowings: Vec<Narrowing> = connections.narrowings(&|table| subqueries.contains(&table)).into_iter().filter(|narrowing| core_tables.contains(&narrowing.table) && !is_in_vain(narrowing)).collect();
        let filtered = subqueries.iter().filter(|subquery| narrowings.iter().any(|narrowing| narrowing.subquery == **subquery));
        let filtered: Vec<Work> = filtered.filter_map(|subquery| if let Origin::Query(query) = tables[*subquery].0 { Some(self.work_of(*query)) } else { None }).collect();
        let own = core_tables.iter().map(|table| self.rows_of(tables[*table].0, tables[*table].1)).sum::<usize>();
        let others = filtered.iter().map(|work| work.rows.saturating_mul(work.each)).sum::<usize>();
        let most = match self.options.filters {
            SubqueryFilters::Always => usize::MAX - 1,
            // As many as there's time for.
            _ => filtered.iter().map(|work| work.most_filtering).max().unwrap_or(0).min((others / BUDGET).saturating_sub(own.saturating_mul(OUTER_ROW).saturating_add(PART)) / STORED_ROW),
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
        self.program.queries[number].plan.queries().into_iter().find(|inner| self.states[*inner].most.is_some() && self.states[*inner].groups_for.is_none())
    }

    /// For choosing what runs first: about how many rows a query may have to look at. Those that have filters often have few rows, or even none, and then others may
    /// not have to run at all. How much a filter removes is only a guess.
    pub(super) fn likely_rows(&self, number: usize) -> usize {
        self.likely_rows_with(number, &mut HashMap::new())
    }

    /// `known` has the ones that were found already, because many queries can read the same one.
    fn likely_rows_with(&self, number: usize, known: &mut HashMap<usize, usize>) -> usize {
        const LEFT: u32 = 10;
        if let Some(rows) = known.get(&number) {
            return *rows;
        }
        let plan = &self.program.queries[number].plan;
        let mut rows = |(origin, facts): (&Origin, &Facts)| origin.queries().into_iter().map(|inner| self.likely_rows_with(inner, known)).max().unwrap_or_else(|| self.rows_of(origin, facts));
        let rows = plan.tables().into_iter().map(&mut rows).max().unwrap_or(0);
        let filtered = self.conditions_of_tables(number).iter().filter(|conditions| !conditions.is_empty()).count();
        let rows = rows / LEFT.pow(filtered.min(5) as u32) as usize;
        known.insert(number, rows);
        rows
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
            let is_small = rows <= work.most_filtering || self.options.filters == SubqueryFilters::Always;
            // Joins that run on their own do that because they don't fit together with the others, which may be just this one.
            let is_new = !self.states[query].is_separate && !self.states[query].narrowed_by.contains(&part);
            (is_small && is_new).then_some((query, part, narrowing.keys))
        });
        let narrowings: Vec<_> = narrowings.collect();
        narrowings.into_iter().fold(false, |is_better, (query, part, keys)| {
            if keys.iter().all(|(outer, own)| self.is_made_from(query, own, part, outer, &mut HashSet::new())) {
                // It only has rows that are needed there, so looking for matches would be in vain.
                self.states[query].narrowed_by.push(part);
                return is_better;
            }
            self.narrow(query, part, &keys, false) | is_better
        })
    }

    /// Whether something about the result of a query comes right from a stored result, where it's `outer`. That's the case for subqueries that only calculate what
    /// the rows of the outer query need, such as with an inequality. `seen` has what was looked at already.
    fn is_made_from(&self, number: usize, own: &Expr, part: usize, outer: &Expr, seen: &mut HashSet<(usize, Expr)>) -> bool {
        if !seen.insert((number, own.clone())) {
            return false;
        }
        let Query { plan, outputs, .. } = &self.program.queries[number];
        let own = own.map_columns(&|column| outputs.binary_search(&column).expect("it's needed"));
        let Some(own) = plan.before_grouping(own) else { return false };
        let columns = plan.columns_of_tables();
        let Some(table) = columns.iter().position(|columns| own.column_numbers().iter().all(|column| columns.contains(column))) else { return false };
        let own = own.map_columns(&|column| column - columns[table].start);
        // The same value can come from several tables.
        let keys = self.states[number].connections.iter().flat_map(|connections| &connections.keys).filter(|key| key.of.get(&table) == Some(&own));
        let tables = plan.tables();
        keys.flat_map(|key| &key.of).chain([(&table, &own)]).any(|(table, own)| self.is_read_from(tables[*table].0, own, part, outer, seen))
    }

    /// The same for something about a table that a query reads.
    fn is_read_from(&self, origin: &Origin, own: &Expr, part: usize, outer: &Expr, seen: &mut HashSet<(usize, Expr)>) -> bool {
        match origin {
            Origin::Stored(stored) => *stored == part && own == outer,
            Origin::Query(inner) => self.is_made_from(*inner, own, part, outer, seen),
            Origin::Unnested(of) => {
                let is_of_rows = own.column_numbers().iter().all(|column| *column < of.side.columns.len());
                is_of_rows && self.is_read_from(&of.side.origin, &own.with_columns(&|column| of.side.columns[column].clone()), part, outer, seen)
            }
            _ => false,
        }
    }

    /// About how much work a query is. The times are rough: with 10 million rows of integers, it was 4 ns for 1,000 groups, 9 for 100,000 and 24 for 10 million. Putting texts together took 80
    /// to 400 ns, depending on how long they are. The others are a guess.
    pub(super) fn work_of(&self, number: usize) -> Work {
        self.work_of_others(number, &mut HashSet::from([number]), &mut HashMap::new())
    }

    /// The same without the queries that were seen already. `known` is for [`Self::known_values`].
    fn work_of_others(&self, number: usize, seen: &mut HashSet<usize>, known: &mut HashMap<usize, Vec<Bounds>>) -> Work {
        let plan = &self.program.queries[number].plan;
        let rows = self.rows_read(plan);
        let mut work = Work { rows, each: 4, groups: 1, most_filtering: rows / FEW };
        let operators = plan.operators();
        // There can be a filter between the tables and the groups.
        if let Some(Plan::Aggregate { input, keys, aggregates, .. }) = operators.iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) {
            let known = self.known_values(number, known);
            let values = |key: &Expr| input.before_grouping(key.clone()).map_or(usize::MAX, |key| key.most_different(&|number| known[number]));
            let groups = keys.iter().map(values).fold(1, usize::saturating_mul).min(rows);
            work.groups = groups;
            work.most_filtering = groups / if groups < HARDLY_ANY_GROUPS { FAR_FEWER } else { FEW };
            let has_texts = |aggregate: &Aggregate| aggregate.needs_groups() || aggregate.value().is_some_and(|value| value.ty.is_text() && !aggregate.is_count());
            work.each = match groups {
                _ if aggregates.iter().any(|aggregate| matches!(aggregate, Aggregate::Concat(_))) => 100,
                1_000_000.. => 24,
                _ if aggregates.iter().any(has_texts) => 20,
                100_000.. => 9,
                _ => 4,
            };
        }
        if let Some(rows) = self.states[number].in_vain {
            work.most_filtering = work.most_filtering.min(rows / FEW);
        }
        if operators.iter().any(|operator| matches!(operator, Plan::Window { .. })) {
            work.each = work.each.max(50);
        }
        // What it reads can be more work than the query itself.
        for inner in plan.queries() {
            if seen.insert(inner) {
                work.each = work.each.max(self.work_of_others(inner, seen, known).each);
            }
        }
        work
    }
}

impl Planner<'_> {
    /// The same as [`Plan::bounds_of_tables`], also for the results of queries that haven't run yet, as far as their columns come from tables. `found` has those of other
    /// queries.
    pub(super) fn known_values(&self, number: usize, found: &mut HashMap<usize, Vec<Bounds>>) -> Vec<Bounds> {
        if let Some(known) = found.get(&number) {
            return known.clone();
        }
        let plan = &self.program.queries[number].plan;
        let mut known = plan.bounds_of_tables();
        for ((origin, _), columns) in plan.tables().into_iter().zip(plan.columns_of_tables()) {
            let Origin::Query(query) = origin else { continue };
            let Query { plan, outputs, .. } = &self.program.queries[*query];
            let below = self.known_values(*query, found);
            for (position, column) in outputs.iter().enumerate() {
                let ty = self.program.queries[*query].columns()[position].ty;
                if let Some(value) = plan.before_grouping(Expr::column(position, ty)) {
                    known[columns.start + column] = value.bounds(&|number| below[number]);
                }
            }
        }
        found.insert(number, known.clone());
        known
    }
}

impl Plan {
    /// What's known about the columns that come from its tables.
    pub(super) fn bounds_of_tables(&self) -> Vec<Bounds> {
        self.known_columns().into_iter().map(|column| column.bounds).collect()
    }

    /// The same with their types.
    pub(super) fn known_columns(&self) -> Vec<Column> {
        match self.source() {
            Plan::Join { inputs, .. } => {
                let of = |input: &JoinInput| if let JoinInput::Table { facts, .. } = input { facts.columns.clone() } else { vec![Column::new(Type::Boolean, Bounds::new(0, 1))] };
                inputs.iter().flat_map(of).collect()
            }
            _ => self.tables().into_iter().flat_map(|(_, facts)| facts.columns.clone()).collect(),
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
            JoinTree::Other { kind, .. } if kind.keeps_right() => None,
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
