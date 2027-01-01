//! Leaves out a filter that the [planner has added](super::narrow) if it turns out that it costs more than it saves:
//!
//! ```text
//! WITH a AS (SELECT month, count(*) FROM orders GROUP BY month), b AS (SELECT month, sum(x) FROM large GROUP BY month) SELECT ... FROM a LEFT JOIN b ON ...
//!
//! planned:  the months of `a`  →  the rows of `large` with one of these  →  their groups
//! but:      nearly all rows have one, so each of them is looked up in vain, which takes longer than adding it to its group
//! ```
//!
//! How many rows are left is only known once the small result is there, and for that, some rows of the table are looked at. If it isn't worth it, whoever runs the part
//! [says so](super::Outcome::InVain) before it has read anything else, and the query runs without the filter. Nothing else needs it: whoever reads the result looks for matches anyway.

use super::Planner;
use crate::{Aggregate, Expr, JoinInput, JoinKind, JoinTree, Origin, Plan, plan::conditions_of};

/// About how many nanoseconds of a thread it takes to look up a row, and how much longer it takes to add one to its group after that. With 6 million rows, there were 60 ways to compare:
/// months, 10,000, 200,000 and 1.5 million groups, with up to four sums or a text, and 1 to 100% of the rows left.
const LOOKUP: f64 = 4.0;
const AFTER_LOOKUP: f64 = 3.0;

/// The same for reading one. It only matters if the filter leaves out whole parts of a table, for example because that's sorted by time.
const READING: f64 = 4.0;

/// A filter that the planner has added to a query with groups, and that can be left out.
#[derive(Clone, Copy, Debug)]
pub struct AddedFilter {
    /// By how many keys the query groups, and how many groups there can be.
    pub keys: usize,
    groups: usize,
    /// About how many nanoseconds of a thread it takes to add the values of a row to its group, if that's there already.
    values: f64,
}

/// How many of a table's rows could be looked up in vain in the time of a sample that takes as long as storing one row. It was 4 ms for 150,000 of them.
const SAMPLED: f64 = 27.0 / (LOOKUP + AFTER_LOOKUP);

impl AddedFilter {
    /// The same if it turns out that there are fewer groups.
    pub fn with_groups(self, groups: usize) -> Self {
        AddedFilter { groups: groups.min(self.groups), ..self }
    }

    /// The same for finding the group and adding the values.
    fn adding(self) -> f64 {
        let group = match self.groups {
            ..2_000 => 1.0,
            ..100_000 => 2.0,
            _ => 8.0,
        };
        group + self.values
    }

    /// Whether it takes longer to find out how many rows are left than it could save, given the [price](crate::Estimates::price) of that.
    pub fn is_too_small(self, rows: f64, price: usize) -> bool {
        rows < price as f64 * SAMPLED
    }

    /// Whether it's faster with the filter, if the table has so many rows. With it, only some of them have to be read, and some of these are left.
    pub fn is_worth_it(self, all: f64, read: f64, left: f64) -> bool {
        read * (READING + LOOKUP) + left * (self.adding() + AFTER_LOOKUP) < all * (READING + self.adding())
    }
}

impl Planner<'_> {
    /// Remembers which result filters the table of a query, if nothing else does. `plan` is what the query was before.
    pub(super) fn remember_filter(&mut self, number: usize, part: usize, plan: &Plan) {
        // What's read from other queries can still change, and then there's no telling where a filter comes from.
        let is_table = matches!(plan.source(), Plan::Scan { origin: Origin::Table(_), .. });
        self.states[number].added_filter = is_table.then_some(part);
    }

    /// The filter of a query, if it can be left out.
    pub(super) fn added_filter(&self, number: usize) -> Option<AddedFilter> {
        let plan = &self.program.queries[number].plan;
        plan.without_filter(self.states[number].added_filter?)?;
        let Some(Plan::Aggregate { keys, aggregates, .. }) = plan.operators().first().copied() else { return None };
        let value = |aggregate: &Aggregate| match aggregate.value() {
            _ if aggregate.needs_groups() => 50.0,
            Some(value) if value.ty.is_text() && !aggregate.is_count() => 8.0,
            Some(_) => 1.0,
            None => 0.0,
        };
        Some(AddedFilter { keys: keys.len(), groups: self.work_of(number).groups, values: aggregates.iter().map(value).sum() })
    }

    /// If it was in vain. It isn't tried again, because the query is still known to be filtered by this result. Others are only tried if they have [far fewer rows](super::outer_first::Work).
    pub(super) fn leave_out_filter(&mut self, number: usize) {
        let part = self.states[number].added_filter.take().expect("it has one");
        let plan = self.program.queries[number].plan.without_filter(part).expect("it was there");
        self.set_plan(number, plan);
        let rows = self.results[&part].stored.facts.most_rows;
        let state = &mut self.states[number];
        state.in_vain = Some(state.in_vain.map_or(rows, |before| before.min(rows)));
    }
}

impl Plan {
    /// The same plan without looking for matches in this result, if that's all that it does apart from reading a table.
    fn without_filter(&self, part: usize) -> Option<Plan> {
        let Plan::Join { inputs, tree } = self.source() else { return None };
        let [JoinInput::Table { origin, facts, .. }, JoinInput::Table { origin: Origin::Stored(stored), .. }] = &inputs[..] else { return None };
        let conditions = tree.conditions_without_filter().filter(|_| *stored == part)?;
        let mut plan = self.clone();
        *plan.source_mut() = Plan::Scan { origin: origin.clone(), facts: facts.clone() }.filtered(conditions.into_iter().reduce(Expr::and));
        Some(plan)
    }
}

impl JoinTree {
    /// The conditions about the first table, if the second one only says which of its rows are needed.
    fn conditions_without_filter(&self) -> Option<Vec<Expr>> {
        match self {
            JoinTree::Table(0) => Some(vec![]),
            JoinTree::Inner { parts, on } if let [part] = &parts[..] => Some([part.conditions_without_filter()?, conditions_of(on)].concat()),
            JoinTree::Other { kind: JoinKind::Semi, left, right, .. } if **right == JoinTree::Table(1) => left.conditions_without_filter(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Bounds, Column, Facts, Known, OptimizerOptions, Outcome, Part, Planner, Schema, Source, Statement, Stored, Then, Type, Zone};

    /// The operators of each part over tables with 10 million rows, and whether it has a filter that can be left out. That's always in vain, and all results have 50 rows. There are as many
    /// different `k` as `keys`.
    fn parts(sql: &str, keys: i64) -> Vec<(String, bool)> {
        let statement = Statement::new(sql, Zone::utc(), &[]).unwrap();
        let schema = Schema::new(["k", "x"], Facts::exact(10_000_000, vec![Column::new(Type::Int64, Bounds::new(1, keys)), Column::new(Type::Int64, Bounds::new(1, 1000))]));
        let schemas = vec![schema; statement.tables().len()];
        let (front_end, options) = (|known: &Known| statement.program(&schemas, known), OptimizerOptions::default());
        let mut planner = Planner::new(&front_end, vec![Source::default(); schemas.len()], &options).unwrap();
        let mut all = vec![];
        loop {
            let Part { number, plan, then, filter, .. } = planner.next().unwrap().unwrap();
            all.push((crate::optimizer::tests::plan_shape(&plan), filter.is_some()));
            match then {
                Then::Return(_) => return all,
                _ if filter.is_some() => planner.finished(number, Outcome::InVain),
                Then::Store { types, .. } => {
                    let facts = Facts::exact(50, types.iter().map(|ty| Column::new(*ty, Bounds::new(1, 50))).collect());
                    planner.finished(number, Outcome::Stored(Stored { facts, row: None, all: None }));
                }
                _ => unreachable!("there are no constants"),
            }
        }
    }

    fn with(shapes: &[(&str, bool)]) -> Vec<(String, bool)> {
        shapes.iter().map(|(shape, has_filter)| (shape.to_string(), *has_filter)).collect()
    }

    #[test]
    fn filters_in_vain() {
        let joined = |condition: &str| format!("SELECT * FROM (SELECT k, count(*) FROM a GROUP BY k) AS p LEFT JOIN (SELECT k, sum(x) FROM b {condition} GROUP BY k) AS q ON p.k = q.k");
        let grouped = ("Scan Aggregate Project", false);
        let filtered = ("Join Aggregate Project", true);
        let end = ("Join Project", false);
        assert_eq!(parts(&joined(""), 1_000_000), with(&[grouped, filtered, grouped, end]));
        // Its own conditions stay.
        let with_condition = [grouped, filtered, ("Scan Filter Aggregate Project", false), end];
        assert_eq!(parts(&joined("WHERE x > 5"), 1_000_000), with(&with_condition));
        // The other one can't have many more groups, so there's nothing to try.
        assert_eq!(parts(&joined(""), 60), with(&[grouped, grouped, end]));
    }

    /// The first two together have as many rows as the first one, so they aren't worth another try.
    #[test]
    fn filters_are_only_in_vain_once() {
        let grouped = |table: &str| format!("(SELECT k, sum(x) FROM {table} GROUP BY k)");
        let all = parts(&format!("SELECT * FROM {} AS p LEFT JOIN {} AS q ON p.k = q.k LEFT JOIN {} AS r ON p.k = r.k", grouped("a"), grouped("b"), grouped("c")), 1_000_000);
        assert_eq!(all.iter().filter(|(_, has_filter)| *has_filter).count(), 2, "{all:?}");
    }

    /// What a query says itself is never left out.
    #[test]
    fn conditions_are_no_added_filters() {
        for condition in ["k IN (SELECT k FROM a GROUP BY k)", "EXISTS (SELECT 1 FROM a WHERE a.k = b.k AND a.x = 3)", "k NOT IN (SELECT k FROM a WHERE x = 3)"] {
            let all = parts(&format!("SELECT k, sum(x) FROM b WHERE {condition} GROUP BY k"), 1_000_000);
            assert!(all.iter().all(|(_, has_filter)| !has_filter), "{condition}: {all:?}");
            assert!(all.last().unwrap().0.starts_with("Join"), "{condition}: {all:?}");
        }
    }
}
