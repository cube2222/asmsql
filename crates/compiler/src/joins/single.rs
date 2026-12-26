//! A table with a single row doesn't have to be joined if every row of the others is combined with it. Its values are constants:
//!
//! ```text
//! SELECT t.x - s.a FROM t, (SELECT avg(x) AS a FROM t) AS s
//! SELECT t.x - 5.5 FROM t
//! ```

use crate::{Expr, JoinInput, JoinKind, JoinTree, Plan, Type, plan::{Kept, Numbering}};
use std::collections::BTreeSet;

impl Plan {
    /// The same query without such tables. `row` has the values of an input if it's a table with a single row. Also returns the numbers of
    /// the inputs that are left.
    pub fn without_single_rows(self, row: &dyn Fn(usize) -> Option<Vec<Expr>>) -> (Plan, Vec<usize>) {
        let Plan::Join { inputs, tree } = self.source() else { return (self, vec![0]) };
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
            return (self, left.numbers);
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
        let inputs = left.inputs.clone();
        let tables = match (&inputs[..], tree) {
            ([JoinInput::Table { origin, schema, .. }], tree) => Plan::Scan { origin: origin.clone(), schema: schema.clone() }.filtered(tree.into_condition()),
            (_, tree) => Plan::Join { inputs, tree },
        };
        (self.over_tables(tables, &change), left.numbers)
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
    fn into_condition(self) -> Option<Expr> {
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => parts.into_iter().filter_map(JoinTree::into_condition).chain(on).reduce(Expr::and),
            JoinTree::Other { .. } => unreachable!("it would have two tables"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Column, Error, Expr, Origin, Plan, Schema, Type};

    /// All tables have the numbers `x` and `y`. Those that are called `one` have a single row, with 7 and null.
    fn plan(sql: &str) -> (Plan, usize) {
        let schema = |name: &str| {
            let columns = ["x", "y"].map(|column| Column::new(column, Type::Int64, true)).to_vec();
            Ok::<_, Error>(Schema { most_rows: if name == "one" { 1 } else { 100 }, estimated_rows: 100, columns, unsupported: vec![] })
        };
        let plan = crate::parse(sql, schema).unwrap().plan;
        let rows: Vec<usize> = plan.tables().iter().map(|(_, schema)| schema.most_rows).collect();
        let row = |input: usize| (rows[input] == 1).then(|| vec![Expr::constant(7, Type::Int64), Expr::null(Type::Int64)]);
        let (plan, left) = plan.without_single_rows(&row);
        (plan, left.len())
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
