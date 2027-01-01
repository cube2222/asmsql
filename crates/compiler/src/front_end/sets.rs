//! `UNION`, `INTERSECT` and `EXCEPT`. Each side is a query of its own, and what happens with their rows depends on how often each row
//! comes on each side:
//!
//! ```text
//! a UNION ALL b       SELECT x FROM <a and b>
//! a UNION b           SELECT x FROM <a and b> GROUP BY x
//! a INTERSECT b       SELECT x FROM <a and b, with a number for the side> GROUP BY x HAVING min(side) < max(side)
//! a EXCEPT b          the same with HAVING max(side) = 0
//! a INTERSECT ALL b   the same, but each row comes several times, as often as the side with fewer of them has it
//! a EXCEPT ALL b      as often as the first side has it more than the second one
//! ```

use super::{Clauses, Output, columns_of, intervals::{check_key, grouped}, recursion::{Named, Recursion, RoundOf, from_inside}, structs, subqueries::{Carried, Context, Outer}, types, unsupported};
use crate::{Aggregate, Arithmetic, Compared, Comparison, Error, Expr, Facts, Origin, Plan, Query, Result, Type};
use sqlparser::ast::{self, SetExpr, SetOperator, SetQuantifier};

/// What's in a subquery.
pub enum Body<'a> {
    Select(Clauses<'a>),
    Set(SetOperation<'a>),
    Recursion(Recursion<'a>),
}

pub struct SetOperation<'a> {
    op: SetOperator,
    /// Whether rows that are the same count each time.
    is_all: bool,
    /// Whether columns belong together if they have the same name, instead of the same position.
    is_by_name: bool,
    /// Only `UNION` can have more than two.
    sides: Vec<Side<'a>>,
}

pub struct Side<'a> {
    pub query: &'a ast::Query,
    pub body: Body<'a>,
}

impl<'a> Body<'a> {
    /// For a query within another one, whose `named` are those that it can use from `WITH`.
    pub fn new(query: &'a ast::Query, named: &[Named<'a>]) -> Result<Self> {
        Body::on_same_level(query, &from_inside(named))
    }

    /// The same for one that isn't further in, such as a side of a `UNION`.
    fn on_same_level(query: &'a ast::Query, named: &[Named<'a>]) -> Result<Self> {
        match &*query.body {
            SetExpr::SetOperation { op, set_quantifier, left, right } => Ok(Body::Set(SetOperation::new(*op, *set_quantifier, [left, right], named)?)),
            _ => Ok(Body::Select(Clauses::new(query, named)?)),
        }
    }

    /// If it only chooses, calculates and filters rows, so that it can be merged into the query around it.
    pub fn about_rows(&self) -> Option<&Clauses<'a>> {
        match self {
            Body::Select(clauses) if clauses.is_only_about_rows() => Some(clauses),
            _ => None,
        }
    }

    /// The query that returns its columns.
    pub fn resolve(&self, context: &Context, outer: Option<&dyn Outer>) -> Result<Query> {
        match self {
            Body::Select(clauses) => clauses.resolve(context, outer, &Carried::default()),
            Body::Set(operation) => operation.resolve(context, 0, &mut |side| side.body.resolve(context, outer)),
            Body::Recursion(recursion) => recursion.resolve(context, None, &mut |side| side.body.resolve(context, outer)),
        }
    }

    /// The recursions around it whose last round it reads. If it's one itself, that doesn't count.
    pub fn last_rounds(&self) -> Vec<RoundOf<'a>> {
        match self {
            Body::Select(clauses) => clauses.from.last_rounds().to_vec(),
            Body::Set(operation) => operation.last_rounds(),
            Body::Recursion(recursion) => recursion.last_rounds(),
        }
    }
}

impl<'a> SetOperation<'a> {
    fn new(op: SetOperator, quantifier: SetQuantifier, sides: [&'a SetExpr; 2], named: &[Named<'a>]) -> Result<Self> {
        let [mut rest, last] = sides;
        let mut exprs = vec![last];
        while let SetExpr::SetOperation { left, right, .. } = rest {
            exprs.push(right);
            rest = left;
        }
        exprs.push(rest);
        let side = |side: &'a SetExpr| {
            let SetExpr::Query(query) = side else { unreachable!("all others were turned into queries") };
            Ok(Side { query, body: Body::on_same_level(query, named)? })
        };
        let operation = SetOperation {
            op: if op == SetOperator::Minus { SetOperator::Except } else { op },
            is_all: matches!(quantifier, SetQuantifier::All | SetQuantifier::AllByName),
            is_by_name: matches!(quantifier, SetQuantifier::ByName | SetQuantifier::AllByName | SetQuantifier::DistinctByName),
            sides: exprs.into_iter().rev().map(side).collect::<Result<_>>()?,
        };
        if operation.op == SetOperator::Except && let Some(round) = operation.sides[1].body.last_rounds().first() {
            return round.unsupported("a right side of `EXCEPT` that reads");
        }
        Ok(operation)
    }

    /// If it's a `UNION`, the same with only some of its sides, and then with all others.
    pub fn split(self, is_first: impl Fn(&Side<'a>) -> bool) -> Option<[Self; 2]> {
        let SetOperation { op: op @ SetOperator::Union, is_all, is_by_name, sides } = self else { return None };
        let (first, others) = sides.into_iter().partition(is_first);
        Some([first, others].map(|sides| SetOperation { op, is_all, is_by_name, sides }))
    }

    /// Whether it has no sides.
    pub fn is_empty(&self) -> bool {
        self.sides.is_empty()
    }

    pub fn is_all(&self) -> bool {
        self.is_all
    }

    /// See [`Body::last_rounds`].
    pub fn last_rounds(&self) -> Vec<RoundOf<'a>> {
        self.sides.iter().flat_map(|side| side.body.last_rounds()).collect()
    }

    /// `resolve` makes the query for a side. The last columns, which are as many as `carried`, are the same on all of them.
    pub fn resolve(&self, context: &Context, carried: usize, resolve: &mut dyn FnMut(&Side<'a>) -> Result<Query>) -> Result<Query> {
        Ok(self.combined(context, self.sides(carried, resolve)?))
    }

    /// The query for each side. All of them have the same types.
    pub fn sides(&self, carried: usize, resolve: &mut dyn FnMut(&Side<'a>) -> Result<Query>) -> Result<Vec<Query>> {
        let mut sides = self.sides.iter().map(resolve).collect::<Result<Vec<Query>>>()?;
        if self.is_by_name {
            match_names(&mut sides, carried)?;
        }
        with_same_types(&mut sides, carried)?;
        if self.op != SetOperator::Union || !self.is_all {
            sides[0].result().into_iter().try_for_each(|(_, ty)| structs::check(ty))?;
            sides[0].types().into_iter().try_for_each(check_key)?;
        }
        Ok(sides)
    }

    pub fn combined(&self, context: &Context, mut sides: Vec<Query>) -> Query {
        let is_union = self.op == SetOperator::Union;
        let result = sides[0].result();
        if !is_union {
            // At the start, because the ones that are carried have to be the last ones.
            for (number, side) in sides.iter_mut().enumerate() {
                let columns = [Expr::constant(number as i64, Type::Int32)].into_iter().chain(side.columns().iter().cloned()).collect();
                side.set_columns(columns, ["side".into()].into_iter().chain(side.names.iter().cloned()).collect());
            }
        }
        let types = sides[0].types();
        let of_all = Facts::unknown(types.iter().copied());
        let sides = sides.into_iter().flat_map(|side| match self.rows_of(&side) {
            Some(sides) => sides.to_vec(),
            None => vec![crate::Side::whole(Origin::Query(context.add(side)), of_all.clone())],
        });
        let compared = match self.op {
            SetOperator::Union => None,
            SetOperator::Intersect => Some(Compared::WithEachOther),
            _ => Some(Compared::WithFirst),
        };
        let origin = Origin::Union { sides: sides.collect(), compared };
        let rows = Plan::Scan { origin, facts: of_all };
        let columns: Vec<Expr> = types.iter().enumerate().map(|(number, ty)| Expr::column(number, *ty)).collect();
        if is_union {
            let plan = if self.is_all { rows } else { grouped(context, rows, columns.clone(), vec![], vec![]) };
            return Query::returning(plan, columns_of(result));
        }
        let [side, columns @ ..] = &columns[..] else { unreachable!("it was added") };
        let groups = |aggregates: Vec<Aggregate>| grouped(context, rows, columns.to_vec(), vec![], aggregates);
        let keys: Vec<Expr> = columns.iter().enumerate().map(|(number, key)| Expr::column(number, key.ty)).collect();
        let is_intersection = self.op == SetOperator::Intersect;
        if !self.is_all {
            let of_groups = |number: usize| Expr::column(keys.len() + number, Type::Int32);
            let (aggregates, condition) = if is_intersection {
                (vec![Aggregate::Min(side.clone()), Aggregate::Max(side.clone())], Expr::compare(Comparison::Lt, of_groups(0), of_groups(1)))
            } else {
                (vec![Aggregate::Max(side.clone())], Expr::compare(Comparison::Eq, of_groups(0), Expr::constant(0, Type::Int32)))
            };
            return Query::returning(groups(aggregates).filtered(Some(condition)), columns_of(result));
        }
        let [all, right] = [0, 1].map(|number| Expr::column(keys.len() + number, Type::Int64));
        let minus = |from: Expr, number: Expr| Expr::arithmetic(Arithmetic::Subtract, from, number, Type::Int64);
        let left = minus(all, right.clone());
        let times = if is_intersection { Expr::case(Expr::compare(Comparison::Lt, left.clone(), right.clone()), left, right) } else { minus(left, right) };
        let some = groups(vec![Aggregate::CountRows, Aggregate::Sum(side.clone())]).filtered(Some(Expr::compare(Comparison::Gt, times.clone(), Expr::constant(0, Type::Int64))));
        let count = keys.len();
        let names = (0..=count).map(|number| number.to_string()).collect();
        let query = Query { is_repeated: true, ..Query::new(Plan::Project { input: Box::new(some), columns: keys.into_iter().chain([times]).collect() }, names) };
        // Without that number.
        let facts = Facts::unknown(query.types());
        Query::returning(Plan::Scan { origin: Origin::Query(context.add(query)), facts }, columns_of(result))
    }

    /// The sides whose rows a side has, if it's a `UNION` as well, so that it doesn't need a query of its own.
    fn rows_of<'q>(&self, side: &'q Query) -> Option<&'q [crate::Side]> {
        let (Plan::Project { input, .. }, columns) = (&side.plan, side.columns()) else { unreachable!("the front end picks columns at the end") };
        let are_same = |exprs: &[Expr]| exprs.iter().enumerate().all(|(number, expr)| *expr == Expr::column(number, expr.ty));
        let rows = match &**input {
            // Whoever wants different rows doesn't care whether they were different before.
            Plan::Aggregate { input, keys, sets, aggregates } if self.op == SetOperator::Union && !self.is_all && sets.is_empty() && aggregates.is_empty() && are_same(keys) => input,
            rows => rows,
        };
        match rows {
            Plan::Scan { origin: Origin::Union { sides, compared: None }, facts } if columns.len() == facts.columns.len() && are_same(columns) => Some(sides),
            _ => None,
        }
    }
}

/// Puts the columns of all sides in the same order, by their names. The ones that a side doesn't have are null there.
fn match_names(sides: &mut [Query], carried: usize) -> Result<()> {
    let own = |side: &[Output]| side[..side.len() - carried].iter().map(|output| output.name.clone()).collect::<Vec<String>>();
    let outputs: Vec<Vec<Output>> = sides.iter().map(Query::all_outputs).collect();
    let is_same = |a: &String, b: &String| a.eq_ignore_ascii_case(b);
    let mut names: Vec<String> = vec![];
    for side in &outputs {
        let own = own(side);
        if let Some((_, name)) = own.iter().enumerate().find(|(number, name)| own[..*number].iter().any(|other| is_same(other, name))) {
            return unsupported(format!("`BY NAME` with two columns that are called `{name}`"));
        }
        names.extend(own.into_iter().filter(|name| !names.iter().any(|other| is_same(other, name))).collect::<Vec<_>>());
    }
    for (side, outputs) in sides.iter_mut().zip(outputs) {
        let own = own(&outputs);
        let value = |name: &String| own.iter().position(|other| is_same(other, name)).map_or(Expr::null(Type::Int32), |number| outputs[number].expr.clone());
        let columns = names.iter().map(|name| Output { expr: value(name), name: name.clone() });
        side.set_outputs(columns.chain(outputs[own.len()..].iter().cloned()).collect());
    }
    Ok(())
}

/// Gives each column the same type on all sides, unless it's carried.
fn with_same_types(sides: &mut [Query], carried: usize) -> Result<()> {
    let mut outputs: Vec<Vec<Output>> = sides.iter().map(Query::all_outputs).collect();
    let widths: Vec<usize> = outputs.iter().map(|side| side.len() - carried).collect();
    if let Some(other) = widths.iter().find(|other| **other != widths[0]) {
        return Err(Error::DifferentColumns(widths[0], *other));
    }
    for number in 0..widths[0] {
        let same = types::same_type_in_rows(outputs.iter().map(|side| side[number].expr.clone()).collect())?;
        same.into_iter().zip(&mut outputs).for_each(|(value, side)| side[number].expr = value);
    }
    sides.iter_mut().zip(outputs).for_each(|(side, outputs)| side.set_outputs(outputs));
    Ok(())
}
