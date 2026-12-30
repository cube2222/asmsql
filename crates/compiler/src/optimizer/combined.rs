//! Totals for periods that are also grouped by something of the periods:
//!
//! ```text
//! SELECT s.country, m.minute, count(*) FROM minutes AS m JOIN sessions AS s ON s.started <= m.minute AND m.minute < s.ended GROUP BY s.country, m.minute
//!
//! before: every pair of a session and a minute
//! after:  all different countries  →  each minute for each of them  →  the join with that by country and time
//! ```
//!
//! From then on, each group is a row of a single table, so [no pairs are needed](super::joins::Running). That's only worth it if there are far more pairs than groups. So this first finds
//! out how many minutes a session has, from a few thousand of them. Then it looks for the countries, and stops as soon as there are too many. That costs next to nothing, because then
//! they are found within the first rows.

use super::{Planner, SubqueryFilters, narrow::{Attempt, Place}};
use crate::{Aggregate, Arithmetic, Bounds, Comparison, Expr, ExprKind, JoinInput, JoinTree, Origin, Plan, Type, plan::{Numbering, conditions_of}};
use std::collections::BTreeSet;

/// Making a group for a minute and a country takes about as long as this many pairs. With 4 minutes for each session, it was a bit slower than the pairs, and with 10, it was faster.
const PAIRS_FOR_GROUP: f64 = 16.0;

/// With fewer pairs than this, even if every session had all minutes, finding out more takes longer than it could save.
const ENOUGH_PAIRS: f64 = (1 << 20) as f64;

/// How many sessions are looked at to find out how long they are.
const SAMPLE: usize = 1 << 14;

/// A filter is expected to leave one in this many rows, because it may be about something that the first ones say nothing about.
const LEFT: f64 = 10.0;

/// The two tables of such a query, by the numbers of their inputs.
#[derive(Clone, Copy)]
pub(super) struct Combined {
    /// The one with the minutes, and the one with the sessions.
    points: usize,
    periods: usize,
}

/// What's known about how long periods are.
pub(super) enum Length {
    /// Some of them are stored, with where they start and end.
    Sampled(usize),
    /// On average.
    Known(f64),
}

/// A query that is like that.
struct Found {
    tables: Combined,
    /// The columns of the periods among its keys.
    keys: Vec<Expr>,
    /// The column with the points in time, and where periods start and end. One of these can be missing.
    point: Expr,
    start: Option<Expr>,
    end: Option<Expr>,
}

impl Planner<'_> {
    /// Looks for the different values that the periods have in the keys of the groups. Before that, this looks at how long the periods are.
    pub(super) fn keys_of_periods(&self, number: usize) -> Option<Attempt> {
        let plan = &self.program.queries[number].plan;
        let (Plan::Join { inputs, .. }, Some(found)) = (plan.source(), plan.combined()) else { return None };
        let tables = found.tables;
        let table = |input: usize| {
            let JoinInput::Table { origin, facts, .. } = &inputs[input] else { unreachable!("it's a table") };
            (Plan::Scan { origin: origin.clone(), facts: facts.clone() }, facts)
        };
        let ((_, points), (scan, periods)) = (table(tables.points), table(tables.periods));
        let numbering = Numbering::new(inputs);
        let own = |expr: &Expr| expr.map_columns(&|column| column - numbering.columns_of(tables.periods).start);
        let filter = plan.conditions_about(tables.periods);
        let most = if self.options.filters == SubqueryFilters::Always {
            usize::MAX - 1
        } else {
            let (rows, count) = (periods.estimated_rows.0 as f64, points.estimated_rows.0 as f64);
            if rows * count < ENOUGH_PAIRS {
                return None;
            }
            // They are calculated for periods without a minute as well.
            if [&found.start, &found.end].into_iter().flatten().any(|time| own(time).can_fail(&|number| periods.of(number))) {
                return None;
            }
            let about_length = |plan: Plan, types: [Type; 2]| Attempt { reader: number, place: Place::Length, plan, columns: vec![0, 1], types: types.to_vec(), most: None };
            let of_each = match (&found.start, &found.end, &self.states[number].length_of_periods) {
                (Some(start), Some(end), None) => return Some(about_length(some_periods(scan, own(start), own(end)), [Type::Int64; 2])),
                (Some(_), Some(_), Some(Length::Sampled(part))) => {
                    let sample = Plan::Scan { origin: Origin::Stored(*part), facts: self.results[part].stored.facts.clone() };
                    return Some(about_length(total_length(sample), [Type::Int64, Type::Float64]));
                }
                (Some(start), Some(_), Some(Length::Known(length))) => {
                    let range = |bounds: Bounds| (bounds.max as f64 - bounds.min as f64).max(1.0);
                    let calendar = range(points.of(found.point.column_number() - numbering.columns_of(tables.points).start));
                    // Many periods can be before the first point or after the last one.
                    let starts = own(start).bounds(&|column| periods.of(column));
                    let share = if starts.min > start.ty.limits().min { ((calendar + length) / range(starts)).min(1.0) } else { 1.0 };
                    // Points could be anywhere in between, but calendars have no gaps.
                    share * (length * count / calendar).min(count)
                }
                // On average, that's half of them.
                _ => count / 2.0,
            };
            let left = if filter.is_empty() { 1.0 } else { LEFT };
            (rows / left * of_each / PAIRS_FOR_GROUP / count) as usize
        };
        if most == 0 {
            return None;
        }
        let keys: Vec<Expr> = found.keys.iter().map(own).collect();
        let types: Vec<Type> = keys.iter().map(|key| key.ty).collect();
        let columns = types.iter().enumerate().map(|(number, ty)| Expr::column(number, *ty)).collect();
        let different = Plan::Aggregate { input: Box::new(scan.filtered(filter.iter().map(own).reduce(Expr::and))), keys, sets: vec![], aggregates: vec![] };
        let plan = Plan::Project { input: Box::new(Plan::Limit { input: Box::new(different), offset: 0, rows: Some(most + 1) }), columns };
        (!self.is_large(&plan)).then(|| Attempt { reader: number, place: Place::Keys(tables), plan, columns: (0..types.len()).collect(), types, most: Some(most + 1) })
    }

    /// Some periods are stored now, or it's known how many there were, and how long they were together.
    pub(super) fn know_length(&mut self, number: usize, part: usize) {
        let value = |expr: &Expr| if let ExprKind::Constant(bits) = expr.kind { bits } else { 0 };
        let length = match self.states[number].length_of_periods {
            None => Length::Sampled(part),
            Some(_) => Length::Known(self.results[&part].stored.row.as_deref().map_or(0.0, |row| f64::from_bits(value(&row[1]) as u64) / (value(&row[0]) as f64).max(1.0))),
        };
        self.states[number].length_of_periods = Some(length);
    }

    /// Makes a table with each of the points for each of these keys, which the periods are joined with.
    pub(super) fn combine(&mut self, number: usize, Combined { points, periods }: Combined, part: usize) {
        let plan = &self.program.queries[number].plan;
        let columns = plan.combined().expect("nothing has changed since then").keys;
        let above = plan.operators();
        let ([Plan::Aggregate { keys, aggregates, .. }, above @ ..], Plan::Join { inputs, tree: JoinTree::Inner { on, .. } }) = (&above[..], plan.source()) else { unreachable!("it was like that before") };
        let mut inputs = inputs.clone();
        let (new, first) = Numbering::new(&inputs).end();
        inputs.push(JoinInput::Table { origin: Origin::Stored(part), facts: self.results[&part].stored.facts.clone(), keeps_order: false });
        let of_periods = |column: &Expr| columns.iter().position(|other| other == column).map(|at| Expr::column(first + at, column.ty));
        let same = columns.iter().map(|column| {
            let other = of_periods(column).expect("it's one of them");
            if column.ty.is_text() { Expr::compare_texts(Comparison::Eq, column.clone(), other) } else { Expr::compare(Comparison::Eq, column.clone(), other) }
        });
        let on_points = plan.conditions_about(points);
        let others = conditions_of(on).into_iter().filter(|condition| !on_points.contains(condition));
        let on = others.chain(same).reduce(Expr::and);
        let combined = JoinTree::Inner { parts: vec![JoinTree::Table(points), JoinTree::Table(new)], on: on_points.into_iter().reduce(Expr::and) };
        let tree = JoinTree::Inner { parts: vec![combined, JoinTree::Table(periods)], on };
        let groups = Plan::Aggregate {
            input: Box::new(Plan::Join { inputs, tree }),
            keys: keys.iter().map(|key| of_periods(key).unwrap_or_else(|| key.clone())).collect(),
            sets: vec![],
            aggregates: aggregates.clone(),
        };
        let plan = groups.then(above, &Expr::clone);
        let plan = plan.with_own_table(&BTreeSet::from([points, new]), &mut |part| self.add_separate(part)).expect("there's another table");
        self.set_plan(number, plan);
    }
}

impl Plan {
    /// If groups are about both points in time and the periods that they are in, which table is which, and how they are connected.
    fn combined(&self) -> Option<Found> {
        let above = self.operators();
        let ([Plan::Aggregate { keys, sets, aggregates, .. }, ..], Plan::Join { inputs, tree: JoinTree::Inner { parts, on } }) = (&above[..], self.source()) else { return None };
        let ([JoinTree::Table(a), JoinTree::Table(b)], true) = (&parts[..], sets.is_empty() && inputs.len() == 2) else { return None };
        let is_there = |input: &JoinInput| matches!(input, JoinInput::Table { origin: Origin::Table(_) | Origin::Stored(_), keeps_order: false, .. });
        if !inputs.iter().all(is_there) || !keys.iter().all(|key| matches!(key.kind, ExprKind::Column(_))) {
            return None;
        }
        let numbering = Numbering::new(inputs);
        let is_about = |expr: &Expr, input: usize| expr.column_numbers().iter().all(|column| numbering.owner(*column) == input);
        let bounds = |column: usize| {
            let owner = numbering.owner(column);
            let JoinInput::Table { facts, .. } = &inputs[owner] else { unreachable!("all of them are tables") };
            facts.of(column - numbering.columns_of(owner).start)
        };
        // Null and `NaN` aren't equal to themselves in a join.
        let is_equal_to_itself = |column: &Expr| !bounds(column.column_number()).nullable && !column.ty.is_float();
        let conditions = conditions_of(on);
        // These would also be checked for rows without a match, so they can't be allowed to fail.
        if [*a, *b].iter().any(|input| self.conditions_about(*input).iter().any(|condition| condition.can_fail(&bounds))) {
            return None;
        }
        [[*a, *b], [*b, *a]].into_iter().find_map(|[points, periods]| {
            let (of_points, of_periods): (Vec<&Expr>, Vec<&Expr>) = keys.iter().partition(|key| is_about(key, points));
            if of_periods.is_empty() || !of_periods.iter().all(|key| is_equal_to_itself(key)) {
                return None;
            }
            // Everything about the points that decides about a match has to be one of the keys. Then all pairs of a point have the same group.
            let between = conditions.iter().filter(|condition| !is_about(condition, points) && !is_about(condition, periods));
            let compared = between.map(|condition| {
                let ExprKind::Compare { op, left, right } = &condition.kind else { return None };
                let sides = [(*op, left, right), (op.swapped(), right, left)];
                sides.into_iter().find(|(_, point, other)| of_points.contains(&&***point) && is_about(other, periods)).map(|(op, point, other)| (op, &**point, &**other))
            });
            let compared: Vec<(Comparison, &Expr, &Expr)> = compared.collect::<Option<_>>()?;
            let inequalities: Vec<_> = compared.into_iter().filter(|(op, ..)| *op != Comparison::Eq).collect();
            let is_smaller = |op: Comparison| matches!(op, Comparison::Lt | Comparison::Le);
            let (point, is_between) = match inequalities[..] {
                [(op, point, _)] if op != Comparison::Ne => (point, false),
                [(a, point, _), (b, other, _)] if point == other && a != Comparison::Ne && b != Comparison::Ne && is_smaller(a) != is_smaller(b) => (point, true),
                _ => return None,
            };
            let end = |is_end: bool| inequalities.iter().find(|(op, ..)| is_smaller(*op) == is_end).map(|(.., value)| (*value).clone());
            let is_total = |aggregate: &Aggregate| aggregate.exprs().iter().all(|value| is_about(value, periods)) && if is_between { aggregate.can_be_subtracted() } else { !aggregate.needs_groups() };
            aggregates.iter().all(is_total).then(|| Found { tables: Combined { points, periods }, keys: of_periods.into_iter().cloned().collect(), point: point.clone(), start: end(false), end: end(true) })
        })
    }

    /// All conditions of an inner join that are only about one of its inputs.
    fn conditions_about(&self, input: usize) -> Vec<Expr> {
        let Plan::Join { inputs, tree: JoinTree::Inner { on, .. } } = self.source() else { return vec![] };
        let numbering = Numbering::new(inputs);
        let is_own = |condition: &Expr| condition.column_numbers().iter().all(|column| numbering.owner(*column) == input);
        conditions_of(on).into_iter().filter(|condition| !condition.columns().is_empty() && is_own(condition)).collect()
    }
}

/// Where the first periods start and end.
fn some_periods(scan: Plan, start: Expr, end: Expr) -> Plan {
    let columns = [start, end].map(|time| Expr { ty: Type::Int64, kind: ExprKind::Cast(Box::new(time)) }).to_vec();
    Plan::Project { input: Box::new(Plan::Limit { input: Box::new(scan), offset: 0, rows: Some(SAMPLE) }), columns }
}

/// How many of these there are, and how long they are together. With floats, nothing is too large.
fn total_length(sample: Plan) -> Plan {
    let [start, end] = [0, 1].map(|column| Expr::column(column, Type::Int64));
    let ends_later = Expr::compare(Comparison::Gt, end.clone(), start.clone());
    let length = Expr::float_arithmetic(Arithmetic::Subtract, end.convert(Type::Float64), start.convert(Type::Float64));
    let lengths = Expr::case(ends_later, length, Expr::null(Type::Float64));
    let totals = Plan::Aggregate { input: Box::new(sample), keys: vec![], sets: vec![], aggregates: vec![Aggregate::CountRows, Aggregate::Sum(lengths)] };
    Plan::Project { input: Box::new(totals), columns: vec![Expr::column(0, Type::Int64), Expr::column(1, Type::Float64)] }
}
