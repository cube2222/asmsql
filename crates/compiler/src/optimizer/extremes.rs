//! Queries that only ask for the smallest and largest values of some columns, or for how many there are. Files say that for each of their
//! parts, so these don't have to be read:
//!
//! ```text
//! SELECT min(x), max(y), count(*), count(z) FROM t WHERE day >= 5
//! SELECT min(x), max(y), sum(rows), sum(values of z) FROM <extremes of t>
//! ```
//!
//! For each part of the table where all rows pass the filter, there's a row with the smallest value of every column, and one with the largest. Each
//! part is only counted in the first one of them. All parts that have to be read are like a single one. Then comes a row with only nulls and zeros,
//! so that a table without any rows still has a count.

use crate::{Aggregate, Bounds, Column, Condition, Expr, ExprKind, Facts, Origin, Plan, Type, build::filter};

/// The same query over that table.
#[derive(Debug)]
pub struct OverExtremes {
    pub plan: Plan,
    /// What its columns are.
    pub columns: Vec<ExtremeColumn>,
    /// All rows for which these are true pass the filter, and no others.
    pub conditions: Vec<Condition>,
    /// The same for all parts that have to be read: a row with the smallest and the largest value of each column, or how many there are.
    pub rest: Plan,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExtremeColumn {
    /// Of a column, by its number in the table.
    Values(usize),
    /// How many rows there are, or how many of them have a value in a column.
    Rows,
    Present(usize),
}

impl OverExtremes {
    /// Whether to go by what files say about these rows, although others have to be read as well. That takes a scan of its own for them, so it's
    /// only worth it if at least `enough` don't have to be read, or if every read takes a while.
    pub fn is_worth_it(&self, known: usize, left: usize, enough: usize, is_remote: bool) -> bool {
        left == 0 || known > 0 && (known >= enough || is_remote)
    }
}

impl Plan {
    /// `None` if it needs anything else.
    pub fn over_extremes(&self) -> Option<OverExtremes> {
        let Plan::Scan { facts, .. } = self.source() else { return None };
        let above = self.operators();
        let (input, keys, sets, aggregates, above) = match &above[..] {
            [Plan::Filter { .. }, Plan::Aggregate { input, keys, sets, aggregates }, above @ ..] | [Plan::Aggregate { input, keys, sets, aggregates }, above @ ..] => (input, keys, sets, aggregates, above),
            _ => return None,
        };
        // The total can also be there several times.
        if !keys.is_empty() || !sets.is_empty() {
            return None;
        }
        let conditions = self.table_filter().map_or(Some(vec![]), |filter| only_conditions(filter, facts))?;
        let mut columns: Vec<ExtremeColumn> = vec![];
        let mut column = |wanted: ExtremeColumn| {
            let number = columns.iter().position(|column| *column == wanted).unwrap_or(columns.len());
            if number == columns.len() {
                columns.push(wanted);
            }
            number
        };
        let mut over = |aggregate: &Aggregate| Some(match aggregate {
            Aggregate::CountRows => Aggregate::Sum(Expr::column(column(ExtremeColumn::Rows), Type::Int64)),
            Aggregate::Count(Expr { kind: ExprKind::Column(number), .. }) => Aggregate::Sum(Expr::column(column(ExtremeColumn::Present(*number)), Type::Int64)),
            Aggregate::Min(value) | Aggregate::Max(value) => {
                let number = column(ExtremeColumn::Values(only_column(value)?));
                aggregate.map(&|value| value.map_columns(&|_| number))
            }
            _ => return None,
        });
        let aggregates = aggregates.iter().map(&mut over).collect::<Option<Vec<Aggregate>>>()?;
        let of_column = |column: &ExtremeColumn| match column {
            ExtremeColumn::Values(number) => Column::new(facts.columns[*number].ty, Bounds { nullable: true, ..facts.of(*number) }),
            _ => Column::any(Type::Int64, false),
        };
        let own = Facts { columns: columns.iter().map(of_column).collect(), ..*facts };
        let over = |input: Plan, aggregates: Vec<Aggregate>| Plan::Aggregate { input: Box::new(input), keys: vec![], sets: vec![], aggregates };
        let groups = over(Plan::Scan { origin: Origin::Joined, facts: own }, aggregates);
        let of_rest = |column: &ExtremeColumn| match *column {
            ExtremeColumn::Values(number) => {
                let value = Expr::column(number, facts.columns[number].ty);
                vec![Aggregate::Min(value.clone()), Aggregate::Max(value)]
            }
            ExtremeColumn::Rows => vec![Aggregate::CountRows],
            ExtremeColumn::Present(number) => vec![Aggregate::Count(Expr::column(number, facts.columns[number].ty))],
        };
        let of_rest: Vec<Aggregate> = columns.iter().flat_map(of_rest).collect();
        let outputs = of_rest.iter().enumerate().map(|(number, aggregate)| Expr::column(number, aggregate.ty())).collect();
        let rest = Plan::Project { input: Box::new(over((**input).clone(), of_rest)), columns: outputs };
        Some(OverExtremes { plan: groups.then(above, &Expr::clone), columns, conditions, rest })
    }
}

/// The filter as conditions that statistics can prove for all rows. `None` if there's more to it. Floats are left out, because a file may not say that
/// there's a NaN.
fn only_conditions(predicate: &Expr, facts: &Facts) -> Option<Vec<Condition>> {
    let bounds = |number: usize| -> Bounds { facts.of(number) };
    let [safe, others] = filter::conjuncts(predicate, &bounds);
    let condition = |expr: &Expr| filter::comparison(expr).filter(|condition| !facts.columns[condition.column].ty.is_float());
    if others.is_empty() { safe.iter().map(condition).collect() } else { None }
}

/// The column that a value is, maybe with another type that has the same order. The smallest string can be cut off in a file, and there it may not
/// say that there's a NaN.
fn only_column(value: &Expr) -> Option<usize> {
    match &value.kind {
        ExprKind::Column(number) => (!value.ty.is_text() && !value.ty.is_float()).then_some(*number),
        ExprKind::Cast(value) => only_column(value),
        _ => None,
    }
}
