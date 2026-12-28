//! Numbers that stand for long values, such as lists.
//!
//! A subquery that depends on the query around it runs for all different values that the outer rows have, and everything in it is grouped by these. With `unnest`, a value
//! has as many rows as it has parts. If each of them was hashed, compared and stored together with the whole value, that would take time and memory for the square of its
//! length. So these values get a number first, and that's what everything else goes by:
//!
//! ```text
//! SELECT (SELECT max(v) FROM unnest(g.l) AS u (v)) FROM g
//!
//! values = SELECT DISTINCT l FROM g, with the number of each row
//! g Left values on g.l = values.l Left (SELECT number, max(v) FROM values, unnest(values.l) AS u (v) GROUP BY number) on values.number = number
//! ```
//!
//! That way, each value is only looked up once for each outer row, and a subquery only runs once for equal ones. If all it does is to look for a value in a list, even that's
//! not worth it. Then the rows get the numbers. If a subquery in there uses the same list again, or together with others, there's a number for it
//! already.

use super::{
    level::Level,
    subqueries::{Context, Values},
    tables::Inputs,
    types,
};
use crate::{Comparison, Expr, Origin, Plan, Query, Type};
use sqlparser::ast;

/// A column with a different number for all different values that some others have together.
#[derive(Clone, Debug)]
pub struct Number {
    pub column: Expr,
    /// The columns that it stands for.
    pub of: Vec<Expr>,
    /// The query that returns the numbers, and then what each of them stands for.
    pub query: usize,
    /// Whether each row has a number of its own, also if its values aren't different from others.
    pub is_of_row: bool,
}

/// What a subquery does with the values that it uses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unnests {
    /// It takes them as they are.
    Never,
    /// There can be many rows for a long one.
    Somewhere,
    /// The same, but all that it does is to look for something in them.
    ToLook,
}

impl Number {
    pub fn map(&self, change: &dyn Fn(usize) -> usize) -> Number {
        Number { column: self.column.map_columns(change), of: self.of.iter().map(|value| value.map_columns(change)).collect(), ..*self }
    }

    /// For values that some rows have.
    fn new(rows: &Level, context: &Context, of: Vec<Expr>) -> Number {
        let (stored, position) = rows.stored(context, &of);
        let query = with_number(context, stored, of.iter().map(|value| value.map_columns(&position)).collect());
        let columns = rows.add(context, query, &|new| are_same(&of, &new[1..]));
        let number = Number { column: columns[0].clone(), of, query, is_of_row: false };
        rows.remember_numbers([number.clone()]);
        number
    }

    /// A number for each row, which stands for some of its values.
    fn of_rows(rows: &Level, context: &Context, of: &[Expr]) -> Option<Number> {
        let column = rows.number_rows(context)?;
        let columns = [std::slice::from_ref(&column), of].concat();
        let (stored, position) = rows.stored(context, &columns);
        let query = context.add(rows_of(context, stored).0.returning(context, columns.iter().map(|value| value.map_columns(&position)).collect()));
        let number = Number { column, of: of.to_vec(), query, is_of_row: true };
        rows.remember_numbers([number.clone()]);
        Some(number)
    }

    /// The same for only some of the values that a number stands for. They are looked up once for each of these numbers, and not for each row.
    fn of_some(&self, rows: &Level, context: &Context, of: Vec<Expr>) -> Number {
        let own: Vec<Expr> = of.iter().map(|value| Expr::column(1 + self.of.iter().position(|other| other == value).expect("it's one of these"), value.ty)).collect();
        let query = with_number(context, self.query, own.clone());
        let (all, first) = rows_of(context, self.query);
        let numbers = all.add(context, query, &|new| are_same(&own, &new[1..]));
        let pairs = context.add(all.returning(context, vec![first[0].clone(), numbers[0].clone()]));
        let columns = rows.add(context, pairs, &|new| is_number(&self.column, &new[0]));
        let number = Number { column: columns[1].clone(), of, query, is_of_row: false };
        rows.remember_numbers([number.clone()]);
        number
    }
}

/// The different values that some rows have for these names. Also returns the columns that these rows have in place of the ones that the values are told apart by.
pub fn values_of(rows: &Level, context: &Context, names: Vec<(ast::Expr, Expr)>, unnests: Unnests) -> (Values, Vec<Expr>) {
    let mut keys: Vec<Expr> = vec![];
    for (_, value) in &names {
        if !keys.contains(value) {
            keys.push(value.clone());
        }
    }
    let is_long = |values: &[Expr]| values.iter().any(|value| value.ty.is_text());
    let named = |columns: &[Expr]| {
        let position = |value: &Expr| columns.iter().position(|column| column == value).expect("they have all of them");
        names.iter().map(|(name, value)| (name.clone(), position(value))).collect::<Vec<(ast::Expr, usize)>>()
    };
    let mut numbers: Vec<Number> = vec![];
    // Others want to know which values are the same.
    let known: Vec<Number> = rows.numbers().into_iter().filter(|number| !number.is_of_row || unnests == Unnests::ToLook).collect();
    for is_whole in [true, false] {
        for number in &known {
            let (own, others): (Vec<Expr>, Vec<Expr>) = keys.iter().cloned().partition(|key| number.of.contains(key));
            if !is_long(&own) || is_whole && own.len() < number.of.len() {
                continue;
            }
            let number = if is_whole { number.clone() } else { number.of_some(rows, context, own) };
            keys = [number.column.clone()].into_iter().chain(others).collect();
            numbers.push(number);
        }
    }
    if unnests != Unnests::Never && is_long(&keys) {
        let of_rows = if unnests == Unnests::ToLook { Number::of_rows(rows, context, &keys) } else { None };
        let number = of_rows.unwrap_or_else(|| Number::new(rows, context, keys));
        keys = vec![number.column.clone()];
        numbers.push(number);
    }

    // The keys, and then everything that numbers stand for.
    let (mut query, mut columns) = match numbers.last() {
        Some(Number { column, of, query, .. }) if keys[..] == [column.clone()] => (*query, [column].into_iter().chain(of).cloned().collect()),
        _ => {
            let (stored, position) = rows.stored(context, &keys);
            (context.add(different(context, stored, keys.iter().map(|key| key.map_columns(&position)).collect())), keys.clone())
        }
    };
    // The last number can stand for others.
    let others: Vec<&Number> = numbers.iter().rev().filter(|number| number.query != query).collect();
    if !others.is_empty() {
        let (level, mut own) = rows_of(context, query);
        for Number { column, of, query, .. } in others {
            let number = own[columns.iter().position(|other| other == column).expect("it's a key, or another number stands for it")].clone();
            own.extend(level.add(context, *query, &|new| is_number(&number, &new[0])).into_iter().skip(1));
            columns.extend(of.iter().cloned());
        }
        query = context.add(level.returning(context, own));
    }
    let own = |value: &Expr| Expr::column(columns.iter().position(|other| other == value).expect("it's one of these"), value.ty);
    let numbers = numbers.iter().map(|number| Number { column: own(&number.column), of: number.of.iter().map(own).collect(), is_of_row: false, ..*number }).collect();
    (Values { query, types: columns.iter().map(|column| column.ty).collect(), names: named(&columns), keys: keys.len(), numbers }, keys)
}

/// Whether some rows have the same values, where null is one of them.
fn are_same(values: &[Expr], others: &[Expr]) -> Expr {
    values.iter().zip(others).map(|(value, other)| types::same_or_null(value.clone(), other.clone())).reduce(types::and).expect("there are some")
}

/// Whether that's the same number, and there's one.
pub fn is_number(number: &Expr, other: &Expr) -> Expr {
    Expr::compare(Comparison::Eq, number.clone(), other.clone())
}

/// The different values that the rows of a query have.
fn different(context: &Context, query: usize, values: Vec<Expr>) -> Query {
    let types: Vec<Type> = values.iter().map(|value| value.ty).collect();
    let rows = Plan::Scan { origin: Origin::Query(query), facts: context.schema_of(query).facts };
    Query::of_all(Plan::Aggregate { input: Box::new(rows), keys: values, sets: vec![], aggregates: vec![] }, &types)
}

/// The same with a number for each of them, which comes first.
fn with_number(context: &Context, query: usize, values: Vec<Expr>) -> usize {
    context.add(different(context, query, values).with_number(0))
}

/// The rows that a query returns, and their columns.
pub fn rows_of(context: &Context, query: usize) -> (Level, Vec<Expr>) {
    let mut inputs = Inputs::default();
    let (columns, tree) = inputs.add_table(Origin::Query(query), context.schema_of(query));
    (Level::new(inputs, tree), columns.supported.into_iter().map(|column| column.expr).collect())
}
