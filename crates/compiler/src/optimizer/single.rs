//! A table with a single row doesn't have to be joined if every row of the others is combined with it. Its values are constants:
//!
//! ```text
//! SELECT t.x - s.a FROM t, (SELECT avg(x) AS a FROM t) AS s
//! SELECT t.x - 5.5 FROM t
//! ```

use super::Planner;
use crate::{Constants, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Origin, Plan, Type, plan::{Kept, Numbering, float_order}};
use std::collections::BTreeSet;

impl Planner<'_> {
    pub(super) fn use_single_rows(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let Plan::Join { inputs, .. } = plan.source() else { return false };
        let row = |input: usize| if let JoinInput::Table { origin, .. } = &inputs[input] { self.only_row(origin) } else { None };
        let Some(plan) = plan.without_single_rows(&row) else { return false };
        self.set_plan(number, plan);
        true
    }

    /// The values of a table that has a single row, if they are known, and can be used as constants.
    fn only_row(&self, origin: &Origin) -> Option<Vec<Expr>> {
        match origin {
            Origin::Table(number) => self.sources[*number].row.clone(),
            Origin::Stored(part) => self.results[part].stored.row.clone(),
            Origin::Constants(rows) if rows.rows == 1 => {
                let row: Vec<Expr> = rows.columns.iter().map(|column| column[0].clone()).collect();
                row.iter().all(is_usable).then_some(row)
            }
            _ => None,
        }
    }
}

/// Whether a value can take the place of a column. Comparing something with NaN could skip a part of a file that doesn't say that it has some.
fn is_usable(value: &Expr) -> bool {
    match value.kind {
        ExprKind::Constant(bits) if value.ty.is_float() => float_order(bits, value.ty.stored()) <= value.ty.stored().infinity(),
        ExprKind::Unknown => false,
        _ => true,
    }
}

impl Plan {
    /// The rows of these joins, which may only have a single table by now, or none.
    pub(super) fn joined(inputs: Vec<JoinInput>, tree: JoinTree) -> Plan {
        match (&inputs[..], tree) {
            ([], tree) => {
                let (origin, facts) = Constants::row();
                Plan::Scan { origin, facts }.filtered(tree.into_condition())
            }
            ([JoinInput::Table { origin, facts, .. }], tree) => Plan::Scan { origin: origin.clone(), facts: facts.clone() }.filtered(tree.into_condition()),
            (_, tree) => Plan::Join { inputs, tree },
        }
    }

    /// The same query without such tables, if there are any. `row` has the values of an input if it's a table with a single row.
    fn without_single_rows(&self, row: &dyn Fn(usize) -> Option<Vec<Expr>>) -> Option<Plan> {
        let Plan::Join { inputs, tree } = self.source() else { return None };
        let mut rows: Vec<Option<Vec<Expr>>> = vec![None; inputs.len()];
        let mut tree = tree.clone();
        // Other joins may be connected with the rest by nothing else.
        let used = tree.columns_of_links();
        let numbering = Numbering::new(inputs);
        let is_needed = |input: usize| used.range(numbering.columns_of(input)).next().is_some();
        tree.take_single_rows(&|input| if is_needed(input) { None } else { row(input) }, &mut rows);
        let is_left = |input: usize| rows[input].is_none() && !matches!(inputs[input], JoinInput::Present(table) if rows[table].is_some());
        let left = Kept::new(inputs, numbering.clone(), is_left);
        if left.inputs.len() == inputs.len() {
            return None;
        }
        let change = |expr: &Expr| expr.with_columns(&|number| {
            let owner = numbering.owner(number);
            match (left.column(number), &rows[owner]) {
                (Some(new), _) => Expr::column(new, numbering.type_of(number)),
                (None, Some(values)) => values[number - numbering.columns_of(owner).start].clone(),
                // It says that there's a row.
                (None, None) => Expr::constant(1, Type::Boolean),
            }
        });
        let tree = tree.changed(&|input| left.input(input).expect("it's left"), &change);
        Some(self.over_tables(Plan::joined(left.inputs.clone(), tree), &change))
    }
}

impl JoinTree {
    /// Removes the tables with a single row, as long as others are left next to them, and remembers their values.
    fn take_single_rows(&mut self, row: &dyn Fn(usize) -> Option<Vec<Expr>>, rows: &mut [Option<Vec<Expr>>]) {
        match self {
            JoinTree::Table(_) => {}
            JoinTree::Inner { parts, on } => {
                parts.iter_mut().for_each(|part| part.take_single_rows(row, rows));
                let mut others = parts.iter().map(|part| part.tables().len()).sum::<usize>();
                parts.retain(|part| {
                    let JoinTree::Table(input) = part else { return true };
                    if others > 1 {
                        rows[*input] = row(*input);
                        others -= rows[*input].is_some() as usize;
                    }
                    rows[*input].is_none()
                });
                if let ([_], None) = (&parts[..], on) {
                    *self = parts.remove(0);
                }
            }
            // The rows of the left side are always there.
            JoinTree::Other { kind, left, .. } if *kind != JoinKind::Full => left.take_single_rows(row, rows),
            JoinTree::Other { .. } => {}
        }
    }

    /// What the conditions of joins need that aren't inner ones.
    fn columns_of_links(&self) -> BTreeSet<usize> {
        match self {
            JoinTree::Table(_) => BTreeSet::new(),
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(JoinTree::columns_of_links).collect(),
            JoinTree::Other { .. } => self.exprs().into_iter().flat_map(Expr::column_numbers).collect(),
        }
    }

    /// All conditions of a single table.
    pub(super) fn into_condition(self) -> Option<Expr> {
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => parts.into_iter().filter_map(JoinTree::into_condition).chain(on).reduce(Expr::and),
            JoinTree::Other { .. } => unreachable!("it would have two tables"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Column, Error, Expr, Facts, Origin, Plan, Schema, Type};

    /// All tables have the numbers `x` and `y`. Those that are called `one` have a single row, with 7 and null.
    fn plan(sql: &str) -> (Plan, usize) {
        let schema = |name: &str| {
            Ok::<_, Error>(Schema::new(["x", "y"], Facts::exact(if name == "one" { 1 } else { 100 }, vec![Column::any(Type::Int64, true); 2])))
        };
        let plan = crate::parse(sql, schema).unwrap().plan;
        let rows: Vec<usize> = plan.tables().iter().map(|(_, facts)| facts.most_rows).collect();
        let row = |input: usize| (rows[input] == 1).then(|| vec![Expr::constant(7, Type::Int64), Expr::null(Type::Int64)]);
        let plan = plan.without_single_rows(&row).unwrap_or_else(|| plan.clone());
        let left = plan.tables().len();
        (plan, left)
    }

    #[test]
    fn they_become_constants() {
        // The tables of a statement have other numbers if there are others.
        let names = |plan: &mut Plan| plan.tables_mut().into_iter().enumerate().for_each(|(number, (origin, _))| *origin = Origin::Table(number));
        let same = |sql: &str, expected: &str| {
            let [mut ours, mut expected] = [sql, expected].map(|sql| plan(sql).0);
            names(&mut ours);
            names(&mut expected);
            assert_eq!(ours, expected, "{sql}");
        };
        same("SELECT a.x + one.x FROM a, one", "SELECT x + CAST(7 AS BIGINT) FROM a");
        same("SELECT a.y FROM one, a WHERE a.x = one.x AND a.y > 5", "SELECT y FROM a WHERE x = 7 AND y > 5");
        same("SELECT a.x, b.y FROM a, one, b WHERE a.x = b.x AND b.y < one.x", "SELECT a.x, b.y FROM a, b WHERE a.x = b.x AND b.y < 7");
        same("SELECT a.x + one.x, b.y FROM (a CROSS JOIN one) LEFT JOIN b ON b.x = a.x", "SELECT a.x + CAST(7 AS BIGINT), b.y FROM a LEFT JOIN b ON b.x = a.x");
    }

    #[test]
    fn some_have_to_stay() {
        assert_eq!(plan("SELECT x FROM one").1, 1);
        assert_eq!(plan("SELECT p.x FROM one AS p, one AS q").1, 1);
        // Nothing else connects the others.
        assert_eq!(plan("SELECT a.x, b.y FROM (a CROSS JOIN one) LEFT JOIN b ON b.x = one.x").1, 3);
        // Their values can be null.
        assert_eq!(plan("SELECT a.x, one.x FROM a LEFT JOIN one ON a.x = one.x").1, 2);
        assert_eq!(plan("SELECT a.x, one.x FROM one FULL JOIN a ON a.x = one.x").1, 2);
        assert_eq!(plan("SELECT a.x, b.x FROM a LEFT JOIN (b CROSS JOIN one) ON a.x = b.x").1, 3);
    }
}
