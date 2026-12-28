//! Filters tables before their rows are combined with those of others in many ways:
//!
//! ```text
//! SELECT ... FROM a JOIN b ON a.k = b.k JOIN c ON a.x < c.x WHERE a.s || b.s LIKE '%some text%'
//!
//! before: a, b and c joined  →  the texts of all of these rows  →  the filter
//! after:  a joined with b  →  their texts  →  the filter  →  the join with c
//! ```
//!
//! Text from several tables is only put together after the last join, because there are usually the fewest rows then. But if nothing has to be the same in
//! another table, each row can have a match in most of its rows. So it's better to know before which ones are needed at all. The tables can also come from a
//! subquery, whose joins are a part of the tree then.

use super::{Planner, duplicates::Groups, joins::{equal_sides, flat}};
use crate::{Expr, JoinKind, JoinTree, Plan, plan::{Numbering, conditions_of}};
use std::collections::BTreeSet;

impl Planner<'_> {
    pub(super) fn filter_before_pairs(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let Plan::Join { inputs, tree } = plan.source() else { return false };
        let Some((tree, tables)) = tree.with_filtered_part(&Numbering::new(inputs)) else { return false };
        let plan = plan.over_tables(Plan::Join { inputs: inputs.clone(), tree }, &Expr::clone);
        let Some(plan) = plan.with_own_table(&tables, &mut |part| self.add_separate(part)) else { return false };
        self.set_plan(number, plan);
        true
    }
}

impl JoinTree {
    /// The same tree, where the tables that such a filter is about are joined first. Also returns which ones these are.
    fn with_filtered_part(&self, numbering: &Numbering) -> Option<(JoinTree, BTreeSet<usize>)> {
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => {
                if let [JoinTree::Other { kind, left, right, on: own }] = &parts[..] {
                    // What's only about the left side can be checked before the join.
                    let columns = left.columns(numbering);
                    let is_before = |condition: &Expr| *kind != JoinKind::Full && is_filter(condition, numbering) && condition.column_numbers().is_subset(&columns);
                    let (before, after): (Vec<Expr>, Vec<Expr>) = conditions_of(on).into_iter().partition(is_before);
                    let left = before.into_iter().fold((**left).clone(), JoinTree::filtered);
                    let (left, tables) = left.with_filtered_part(numbering)?;
                    let only = JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: own.clone() };
                    return Some((JoinTree::Inner { parts: vec![only], on: after.into_iter().reduce(Expr::and) }, tables));
                }
                // Inner joins within others are like a single one.
                if parts.iter().any(|part| matches!(part, JoinTree::Inner { .. })) {
                    return flat(parts.clone(), conditions_of(on)).with_filtered_part(numbering);
                }
                let (conditions, columns) = (conditions_of(on), JoinTree::columns_of_parts(parts, numbering));
                let parts_of = |expr: &Expr| -> BTreeSet<usize> { (0..parts.len()).filter(|part| !columns[*part].is_disjoint(&expr.column_numbers())).collect() };
                // Everything that's connected by something that has to be the same.
                let mut connected = Groups::new(parts.len());
                for [a, b] in conditions.iter().filter(|condition| !condition.is_fallible()).flat_map(equal_sides) {
                    let (a, b) = (parts_of(&a), parts_of(&b));
                    if a.len() == 1 && b.len() == 1 {
                        connected.connect(a.into_iter().chain(b));
                    }
                }
                let filters = conditions.iter().filter(|condition| is_filter(condition, numbering)).map(parts_of);
                let of_filters = filters.map(|of| of.into_iter().map(|part| connected.of(part)).collect::<BTreeSet<_>>());
                let group = of_filters.filter(|groups| groups.len() == 1).flatten().next()?;
                let is_own = |part: usize| connected.of(part) == group;
                (0..parts.len()).any(|part| !is_own(part)).then(|| JoinTree::with_some_first(parts, on, numbering, &is_own))
            }
            JoinTree::Other { kind, left, right, on } => {
                let (left, tables) = left.with_filtered_part(numbering)?;
                Some((JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: on.clone() }, tables))
            }
        }
    }

    pub(super) fn columns_of_parts(parts: &[JoinTree], numbering: &Numbering) -> Vec<BTreeSet<usize>> {
        parts.iter().map(|part| part.columns(numbering)).collect()
    }

    /// The columns of its tables.
    fn columns(&self, numbering: &Numbering) -> BTreeSet<usize> {
        self.tables().into_iter().flat_map(|input| numbering.columns_of(input)).collect()
    }

    /// An inner join where some of the parts are joined first, with all conditions that are only about them and can't fail. The others stay, because the query
    /// may never get to a row for which one fails. Also returns the tables of these parts.
    pub(super) fn with_some_first(parts: &[JoinTree], on: &Option<Expr>, numbering: &Numbering, is_first: &dyn Fn(usize) -> bool) -> (JoinTree, BTreeSet<usize>) {
        let columns: BTreeSet<usize> = JoinTree::columns_of_parts(parts, numbering).into_iter().enumerate().filter(|(part, _)| is_first(*part)).flat_map(|(_, columns)| columns).collect();
        let is_own = |condition: &Expr| !condition.is_fallible() && !condition.columns().is_empty() && condition.column_numbers().is_subset(&columns);
        let (own, rest): (Vec<Expr>, Vec<Expr>) = conditions_of(on).into_iter().partition(is_own);
        let all = |conditions: Vec<Expr>| conditions.into_iter().reduce(Expr::and);
        let (first, others): (Vec<_>, Vec<_>) = parts.iter().cloned().enumerate().partition(|(part, _)| is_first(*part));
        let first = JoinTree::Inner { parts: first.into_iter().map(|(_, part)| part).collect(), on: all(own) };
        let tables = first.tables().into_iter().collect();
        (JoinTree::Inner { parts: [first].into_iter().chain(others.into_iter().map(|(_, part)| part)).collect(), on: all(rest) }, tables)
    }
}

/// Whether a condition is about text from several tables, and never fails.
fn is_filter(condition: &Expr, numbering: &Numbering) -> bool {
    let tables = || condition.column_numbers().into_iter().map(|column| numbering.owner(column)).collect::<BTreeSet<_>>();
    condition.has_made() && !condition.is_fallible() && tables().len() > 1
}

#[cfg(test)]
mod tests {
    use crate::optimizer::tests::program;

    /// How many tables the result is made from, and how many queries there are.
    fn tables_of(sql: &str) -> (usize, usize) {
        let program = program(sql);
        let plan = &program.queries[program.root].plan;
        (plan.tables().len(), 1 + plan.queries().len())
    }

    fn tables(condition: &str) -> (usize, usize) {
        tables_of(&format!("SELECT a.x FROM a JOIN b ON a.k = b.k JOIN c ON {condition}"))
    }

    #[test]
    fn text_of_several_tables_is_filtered_before_all_pairs() {
        assert_eq!(tables("a.x < c.x AND a.x || '-' || b.x LIKE '%1-2%'"), (2, 2));
        // Here, each row only has a few matches.
        assert_eq!(tables("a.x = c.x AND a.x || '-' || b.x LIKE '%1-2%'"), (3, 1));
        // This isn't known before.
        assert_eq!(tables("a.x < c.x AND a.x || '-' || c.k LIKE '%1-2%'"), (3, 1));
        assert_eq!(tables("a.x < c.x AND a.x + b.x > 5"), (3, 1));
    }

    #[test]
    fn tables_of_subqueries_are_filtered_as_well() {
        let first = "SELECT a.k, a.x, a.x || '-' || b.x AS s FROM a JOIN b ON a.k = b.k";
        assert_eq!(tables_of(&format!("WITH t AS ({first}) SELECT t.k FROM t JOIN c ON t.x < c.x WHERE t.s LIKE '%1-2%'")), (2, 2));
        assert_eq!(tables_of(&format!("WITH t AS ({first}) SELECT t.k FROM t JOIN c ON t.x = c.x WHERE t.s LIKE '%1-2%'")), (3, 1));
        // Both sides are subqueries, and only one of them has a filter.
        let second = "SELECT c.x, c.x || d.k AS s FROM c JOIN d ON c.k = d.k";
        assert_eq!(tables_of(&format!("SELECT t.k, u.s FROM ({first}) AS t, ({second}) AS u WHERE t.x < u.x AND trim(t.s) LIKE '%1-2%'")), (3, 2));
        assert_eq!(tables_of(&format!("SELECT t.k, u.s FROM ({first}) AS t, ({second}) AS u WHERE t.x < u.x")), (4, 1));
        // The pairs can also be made within the subquery.
        assert_eq!(tables_of(&format!("SELECT d.x FROM ({first} JOIN c ON a.x < c.x) AS t JOIN d ON d.k = t.k WHERE t.s LIKE '%1-2%'")), (2, 2));
        // An outer join in between, and one around all of it.
        let outer = first.replace("JOIN", "LEFT JOIN");
        assert_eq!(tables_of(&format!("SELECT t.k FROM ({outer}) AS t JOIN c ON t.x < c.x WHERE coalesce(t.s, '-') LIKE '%-%'")), (2, 2));
        assert_eq!(tables_of(&format!("SELECT t.k FROM ({first}) AS t JOIN c ON t.x < c.x LEFT JOIN d ON d.k = c.k WHERE t.s LIKE '%1-2%'")), (3, 2));
    }
}
