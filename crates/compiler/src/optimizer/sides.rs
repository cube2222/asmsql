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
use crate::{Expr, Origin, Plan, Side};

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

    /// Whether a query only reads the rows of a `UNION ALL`, filters them and calculates something, and nothing else needs its result. Then a
    /// join can do that, and looking up rows in its other tables rules out the same ones as filtering the query by them.
    fn is_union(&self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        matches!(plan.source(), Plan::Scan { origin: Origin::Union { compared: None, .. }, .. }) && plan.is_about_table() && self.uses(number) == 1
    }

    /// `None` if all of them stay the same. With `stay_two`, none of them becomes several ones, because they are still compared.
    fn with_sides_in_place(&self, sides: &[Side], can_fail: bool, stay_two: bool) -> Option<Vec<Side>> {
        let new = sides.iter().map(|side| self.in_place_of(side, can_fail).filter(|new| !stay_two || new.len() == 1));
        let new: Vec<Option<Vec<Side>>> = new.collect();
        if new.iter().all(Option::is_none) {
            return None;
        }
        Some(new.into_iter().zip(sides).flat_map(|(new, side)| new.unwrap_or_else(|| vec![side.clone()])).collect())
    }

    /// The table that a query reads, if it only filters that and calculates something.
    pub(super) fn as_side(&self, number: usize) -> Option<Side> {
        let query = &self.program.queries[number];
        let Plan::Scan { origin, facts } = query.plan.source() else { return None };
        if query.first_of_each.is_some() || query.is_repeated || !query.plan.is_about_table() || self.is_waiting(number) {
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
        let filter = inner.filter.iter().cloned().chain(self.filter.as_ref().map(of_inner)).reduce(Expr::and);
        Side { origin: inner.origin.clone(), facts: inner.facts.clone(), filter, columns: self.columns.iter().map(of_inner).collect() }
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
