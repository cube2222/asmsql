//! Reads the tables of a `UNION ALL` right where their rows are needed, instead of storing them first:
//!
//! ```text
//! SELECT k, sum(v) FROM (SELECT k, v FROM a WHERE x > 5 UNION ALL SELECT y, z * 2 FROM b) GROUP BY k
//!
//! before: the rows of query 1, and those of query 2
//! after:  the rows of a with x > 5, where the columns are k and v, and those of b, where they are y and z * 2
//! ```
//!
//! That's possible for queries that only filter a table and calculate something. A join can also read all of them as a single table.

use super::Planner;
use crate::{Constants, Expr, ExprKind, Origin, Plan, Side, Unnested};

/// If several queries read the same `UNION ALL`, each of them gets its own copy of the tables. Otherwise, there would have to be memory for all of its rows. But
/// with names from `WITH` that use each other, each level could double how many there are. So there can be at most this many times as many as in the statement...
const MOST_COPIES: usize = 4;

/// ... and always this many.
const MOST_SIDES: usize = 100;

impl Planner<'_> {
    pub(super) fn read_in_place(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        // A join can calculate something for rows that it doesn't need.
        let can_fail = matches!(plan.source(), Plan::Scan { .. });
        let new: Vec<Option<Origin>> = plan.tables().into_iter().map(|(origin, facts)| match origin {
            Origin::Union { sides, compared } => {
                let stay_two = compared.is_some() && self.can_narrow();
                let sides = self.with_sides_in_place(sides, can_fail, stay_two)?;
                Some(Origin::Union { sides, compared: *compared })
            }
            Origin::Unnested(of) => {
                // Nothing that can fail moves here, because then it would also be calculated for rows that aren't needed.
                let [side] = &self.with_sides_in_place(&[of.below()], false, true)?[..] else { unreachable!("it stays a single one") };
                let (columns, lists) = side.columns.split_at(of.side.columns.len());
                let unnested = Unnested { side: Side { columns: columns.to_vec(), ..side.clone() }, lists: lists.to_vec(), ..(**of).clone() };
                Some(Origin::Unnested(unnested.into()))
            }
            Origin::Query(query) if !can_fail && self.is_union(*query) => {
                let sides = self.with_sides_in_place(&[Side::whole(origin.clone(), facts.clone())], can_fail, false)?;
                Some(Origin::Union { sides, compared: None })
            }
            _ => None,
        }).collect();
        if new.iter().all(Option::is_none) {
            return false;
        }
        let mut plan = plan.clone();
        for ((origin, _), new) in plan.tables_mut().into_iter().zip(new) {
            *origin = new.unwrap_or_else(|| origin.clone());
        }
        self.set_plan(number, plan);
        true
    }

    /// Leaves out the tables of a `UNION ALL` without any row that the query needs. For example, `kind = 'a'` rules out all of a table where that's
    /// always 'b'.
    pub(super) fn drop_sides(&mut self, number: usize) -> bool {
        let query = &self.program.queries[number];
        if !query.plan.tables().iter().any(|(origin, _)| matches!(origin, Origin::Union { compared: None, .. })) {
            return false;
        }
        let (mut plan, mut is_better) = (query.plan.clone(), false);
        for ((origin, facts), conditions) in plan.tables_mut().into_iter().zip(self.conditions_of_tables(number)) {
            let Origin::Union { sides, compared: None } = origin else { continue };
            let before = sides.len();
            sides.retain(|side| side.can_have(&conditions));
            is_better |= sides.len() < before;
            if sides.is_empty() {
                (*origin, *facts) = Constants::nothing(facts.columns.iter().map(|column| column.ty));
            }
        }
        let only = if let Plan::Scan { origin: Origin::Union { sides, compared: None }, .. } = plan.source() && let [side] = &sides[..] { Some(side.clone()) } else { None };
        if let Some(merged) = only.and_then(|side| plan.over(&side.plan(), &side.columns)) {
            (plan, is_better) = (merged, true);
        }
        if is_better {
            self.set_plan(number, plan);
        }
        is_better
    }

    /// Whether a query only reads the rows of a `UNION ALL`, filters them and calculates something, and nothing else needs its result. Then a
    /// join can do that, and looking up rows in its other tables rules out the same ones as filtering the query by them.
    fn is_union(&self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        matches!(plan.source(), Plan::Scan { origin: Origin::Union { compared: None, .. }, .. }) && plan.is_about_table() && self.uses(number) == 1
    }

    /// `None` if all of them stay the same. With `stay_two`, none of them becomes several ones, because they are still compared.
    fn with_sides_in_place(&self, sides: &[Side], can_fail: bool, stay_two: bool) -> Option<Vec<Side>> {
        // How many more there can be.
        let mut left = None;
        let new = sides.iter().map(|side| {
            if let Origin::Query(number) = side.origin
                && let inner = &self.program.queries[number].plan
                && let Plan::Scan { origin: Origin::Union { sides, .. }, .. } = inner.source()
                && inner.is_about_table()
                && self.uses(number) > 1
            {
                let left = left.get_or_insert_with(|| MOST_SIDES.max(MOST_COPIES * self.sides).saturating_sub(self.count_sides()));
                *left = left.checked_sub(sides.len())?;
            }
            self.in_place_of(side, can_fail).filter(|new| !stay_two || new.len() == 1)
        });
        let new: Vec<Option<Vec<Side>>> = new.collect();
        if new.iter().all(Option::is_none) {
            return None;
        }
        Some(new.into_iter().zip(sides).flat_map(|(new, side)| new.unwrap_or_else(|| vec![side.clone()])).collect())
    }

    /// How many tables there are in all `UNION ALL`s that are left.
    pub(super) fn count_sides(&self) -> usize {
        let of = |origin: &Origin| if let Origin::Union { sides, .. } = origin { sides.len() } else { 0 };
        self.order().into_iter().flat_map(|number| self.program.queries[number].plan.tables()).map(|(origin, _)| of(origin)).sum()
    }

    /// The table that a query reads, if it only filters that and calculates something.
    pub(super) fn as_side(&self, number: usize) -> Option<Side> {
        let query = &self.program.queries[number];
        let Plan::Scan { origin, facts } = query.plan.source() else { return None };
        // Values of lists would need another batch for each one that they get, which only the outermost ones do.
        if matches!(origin, Origin::Unnested(_)) || query.first_of_each.is_some() || query.is_repeated || query.numbered.is_some() || !query.plan.is_about_table() || self.is_fixed(number) {
            return None;
        }
        Some(Side { origin: origin.clone(), facts: facts.clone(), filter: query.plan.table_filter().cloned(), columns: query.all_columns() })
    }

    /// The tables that can be read instead of the result of a query.
    fn in_place_of(&self, side: &Side, can_fail: bool) -> Option<Vec<Side>> {
        let Origin::Query(number) = side.origin else { return None };
        let own = side.over(&self.as_side(number)?);
        let new = match &own.origin {
            Origin::Union { sides, compared: None } => sides.iter().map(|inner| own.over(inner)).collect(),
            Origin::Union { .. } => return None,
            _ => vec![own],
        };
        (can_fail || !new.iter().any(Side::can_fail)).then_some(new)
    }
}

impl Side {
    /// The same rows, if what this one reads are the rows of another one.
    pub(super) fn over(&self, inner: &Side) -> Side {
        let of_inner = |expr: &Expr| expr.with_columns(&|number| inner.columns[number].clone());
        let mut conditions: Vec<Expr> = inner.filter.iter().flat_map(Expr::conjuncts).cloned().collect();
        // All at once, because text in one of them may only fail where those before it are true.
        let own = self.filter.as_ref().map(of_inner);
        for condition in own.iter().flat_map(Expr::conjuncts) {
            // On several levels, it can be the same one again and again.
            if !conditions.contains(condition) {
                conditions.push(condition.clone());
            }
        }
        let filter = conditions.into_iter().reduce(Expr::and);
        Side { origin: inner.origin.clone(), facts: inner.facts.clone(), filter, columns: self.columns.iter().map(of_inner).collect() }
    }

    /// Whether it may have a row for which all of these are true, going by what's known about its table.
    fn can_have(&self, conditions: &[Expr]) -> bool {
        let conditions = conditions.iter().map(|condition| condition.with_columns(&|column| self.columns[column].clone()));
        let is_never_true = |condition: Expr| condition.as_filter().simplified(&|column| self.facts.of(column)).kind == ExprKind::Constant(0);
        self.facts.most_rows > 0 && !conditions.chain(self.filter.clone()).any(is_never_true)
    }

    /// Whether it's all rows and columns of its table.
    pub(super) fn is_whole(&self) -> bool {
        self.filter.is_none() && self.columns.iter().enumerate().all(|(number, column)| *column == Expr::column(number, column.ty))
    }

    /// The same as a query.
    pub(super) fn plan(&self) -> Plan {
        let rows = Plan::Scan { origin: self.origin.clone(), facts: self.facts.clone() }.filtered(self.filter.clone());
        Plan::Project { input: Box::new(rows), columns: self.columns.clone() }
    }
}
