//! `WITH RECURSIVE`, for subqueries that use themselves:
//!
//! ```text
//! WITH RECURSIVE r (id, level) AS (
//!     SELECT id, 1 FROM parts WHERE parent IS NULL                                    the first part
//!     UNION ALL SELECT p.id, level + 1 FROM parts AS p JOIN r ON p.parent = r.id      the second part
//! ) SELECT level, count(*) FROM r GROUP BY level
//! ```
//!
//! The first part runs once. The second one runs again and again, and each time, the name stands for the rows of the round before. All rounds together
//! are the result, and the last one is the first that has no rows. With `UNION` instead of `UNION ALL`, rows that came before are left out.
//!
//! Here, both parts only become queries. How they run is up to the [`Planner`](crate::Planner).

use super::{Body, Output, columns_of, intervals::has_parts, sets::{SetOperation, Side}, statement::uses_itself, subqueries::{Context, Outer, Values, id}, tables::{Found, Inputs}, types, unsupported};
use crate::{Error, Expr, Facts, Origin, Plan, Query, Recursion as AllRounds, Result, Rounds, Schema, SubqueryId, Type};
use sqlparser::ast;
use std::rc::Rc;

/// A name from `WITH`, and what it stands for.
#[derive(Clone)]
pub struct Named<'a> {
    pub subquery: &'a ast::Cte,
    pub rows: NamedRows<'a>,
    /// How many queries further out it's written. What the names within it can mean is up to that place, and not to the one that uses it.
    pub further: usize,
}

/// The same ones within a query of this one.
pub fn from_inside<'a>(named: &[Named<'a>]) -> Vec<Named<'a>> {
    named.iter().map(|named| Named { further: named.further + 1, ..named.clone() }).collect()
}

#[derive(Clone)]
pub enum NamedRows<'a> {
    /// All places that use the name share this. If each of them made it again, and it uses another name twice as well, that would double on each level. An error only
    /// matters if something uses the name.
    All(Result<Rc<Body<'a>>>),
    /// Within a subquery that uses itself, those of the round before.
    OfLastRound,
}

impl<'a> Named<'a> {
    /// `is_recursive` says whether it's from `WITH RECURSIVE`, and `before` are the subqueries that it can use.
    pub fn new(subquery: &'a ast::Cte, is_recursive: bool, before: &[Named<'a>]) -> Self {
        let before = &from_inside(before);
        let body = if is_recursive && uses_itself(subquery) { Recursion::new(subquery, before).map(Body::Recursion) } else { Body::new(&subquery.query, before) };
        Named { subquery, rows: NamedRows::All(body.map(Rc::new)), further: 0 }
    }

    pub fn is(&self, name: &str) -> bool {
        self.subquery.alias.name.value.eq_ignore_ascii_case(name)
    }
}

/// The rows of the last round, wherever the second part reads them.
#[derive(Clone, Copy)]
pub struct RoundOf<'a>(pub &'a ast::Cte);

impl RoundOf<'_> {
    pub fn id(&self) -> SubqueryId {
        id(&self.0.query)
    }

    /// For what would only see the last round, although it sounds like all of them. PostgreSQL has an error there as well.
    pub fn unsupported<T>(&self, what: &str) -> Result<T> {
        let name = &self.0.alias.name;
        unsupported(format!("{what} `{name}` within `{name}` itself, where it only has the rows of the round before"))
    }
}

/// What the rows of a round are like while the second part is resolved.
pub struct Round {
    schema: Schema,
    /// If the recursion runs for all different values that some outer rows have, these. What tells them apart comes after the other columns.
    pub values: Option<Values>,
}

/// A subquery that uses itself.
pub struct Recursion<'a> {
    of: RoundOf<'a>,
    /// Everything that doesn't use it, and everything that does.
    first: SetOperation<'a>,
    next: SetOperation<'a>,
}

impl<'a> Recursion<'a> {
    /// `named` are the subqueries that it can use apart from itself.
    pub fn new(subquery: &'a ast::Cte, named: &[Named<'a>]) -> Result<Self> {
        let of = RoundOf(subquery);
        let name = &subquery.alias.name;
        let named = [named, &[Named { subquery, rows: NamedRows::OfLastRound, further: 0 }]].concat();
        let is_first = |side: &Side| side.body.last_rounds().iter().all(|round| round.id() != of.id());
        let parts = if let Body::Set(operation) = Body::new(&subquery.query, &named)? { operation.split(is_first) } else { None };
        let Some([first, next]) = parts else {
            return unsupported(format!("`{name}` within itself, unless it's a `UNION` of a first part and one that uses `{name}`. `ORDER BY` and `LIMIT` have to be in the query around it"));
        };
        if first.is_empty() {
            return unsupported(format!("`{name}` without a first part that doesn't use `{name}` itself"));
        }
        if next.is_empty() {
            return of.unsupported("a subquery in an expression that reads");
        }
        Ok(Recursion { of, first, next })
    }

    /// See [`Body::last_rounds`].
    pub fn last_rounds(&self) -> Vec<RoundOf<'a>> {
        let own = self.of.id();
        [&self.first, &self.next].into_iter().flat_map(|part| part.last_rounds()).filter(|round| round.id() != own).collect()
    }

    /// `resolve` makes the query for one side of the `UNION`. With `outer`, the last columns are these, and each row belongs to some of them.
    pub fn resolve(&self, context: &Context, outer: Option<&Values>, resolve: &mut dyn FnMut(&Side<'a>) -> Result<Query>) -> Result<Query> {
        let (id, carried) = (self.of.id(), outer.map_or(0, |values| values.keys));
        let mut first = self.first.sides(carried, resolve)?;
        let (names, mut types): (Vec<String>, Vec<Type>) = first[0].result().into_iter().unzip();
        let count = types.len() - carried;
        let values = |side: &Query| side.all_outputs().into_iter().map(|output| output.expr).collect::<Vec<Expr>>();
        // If all that's there is null, the second part decides about the type.
        let known: Vec<Vec<Expr>> = first.iter().map(values).collect();
        let mut is_open: Vec<bool> = (0..count).map(|column| known.iter().all(|side| types::is_null(&side[column]))).collect();
        let mut next = loop {
            context.set_round(id, Round { schema: Schema::unknown(names.iter().cloned().zip(types.iter().copied())), values: outer.cloned() });
            let before = context.so_far();
            let next = self.next.sides(carried, resolve)?;
            let known: Vec<Vec<Expr>> = next.iter().map(values).collect();
            if known[0].len() != types.len() {
                return Err(Error::DifferentColumns(count, known[0].len() - carried));
            }
            let mut is_done = true;
            for column in 0..count {
                let Some(ty) = known.iter().map(|side| &side[column]).find(|value| !types::is_null(value)).map(|value| value.ty) else { continue };
                let same = same_type(types[column], ty).or((is_open[column] && ty != types[column]).then_some(ty));
                let Some(same) = same else { return Err(self.other_type(column, &names[column], types[column], ty)) };
                is_open[column] = false;
                is_done &= same == types[column];
                types[column] = same;
            }
            if is_done {
                break next;
            }
            // The second part has to be resolved again, because the types of its own results depend on them.
            context.only_so_far(before);
            context.look_again();
        };
        for side in first.iter_mut().chain(&mut next) {
            let outputs = side.all_outputs().into_iter().zip(&types).map(|(output, ty)| Ok(Output { expr: types::cast(output.expr, *ty)?, ..output })).collect::<Result<_>>()?;
            side.set_outputs(outputs);
        }
        let is_all = self.first.is_all();
        if !is_all && types.iter().any(|ty| ty.stored_types().into_iter().any(has_parts)) {
            return unsupported(format!("`UNION` in `{}`, because it has intervals that can look different although they have the same length. `UNION ALL` works", self.of.0.alias.name));
        }
        let only = |part: &SetOperation, mut sides: Vec<Query>, can_repeat: bool| if can_repeat && sides.len() == 1 { sides.remove(0) } else { part.combined(context, sides) };
        let first = context.add(only(&self.first, first, is_all));
        // Its rows are compared with all others later on, and with each other.
        let next = context.add(only(&self.next, next, true));
        let recursion = AllRounds { id, next, is_distinct: !is_all, rounds: Rounds::First(first) };
        let plan = Plan::Scan { origin: Origin::Recursion(recursion), facts: Facts::unknown(types.iter().flat_map(|ty| ty.stored_types())) };
        Ok(Query::returning(plan, columns_of(names.into_iter().zip(types))))
    }

    fn other_type(&self, number: usize, column: &str, first: Type, next: Type) -> Error {
        let alias = &self.of.0.alias;
        let column = alias.columns.get(number).map_or(column, |column| &column.name.value);
        Error::DifferentRounds(format!("`{column}` of `{}` is {first} in the first part, and {next} in the one that uses `{0}` itself. A `CAST` in one of them can make both the same", alias.name))
    }
}

/// The type for a column that has these ones in the first and in the second part. `None` if they are too different.
///
/// The more often a decimal is added up, the more digits it has. That doesn't make it another type, as long as there are as many after the point. A small integer becomes an
/// `INTEGER` once something is added to it. As in PostgreSQL, the second part can also have a type that fits into the one of the first part.
fn same_type(first: Type, next: Type) -> Option<Type> {
    let common = types::common(first, next).ok();
    match (first, next) {
        _ if first.without_small() == next.without_small() || common == Some(first) => common,
        (Type::Decimal { digits, scale }, Type::Decimal { digits: other, scale: other_scale }) if scale == other_scale => {
            Some(if other <= digits { first } else { Type::Decimal { digits: digits.max(MOST_DIGITS), scale } })
        }
        (Type::Interval(_), Type::Interval(_)) => common,
        _ => None,
    }
}

/// The most that a column can have.
const MOST_DIGITS: u8 = 18;

/// The table with the rows of the last round. If each of them belongs to some values of the outer rows, it's only joined with these.
pub fn last_round(round: RoundOf, context: &Context, inputs: &mut Inputs, outer: Option<&dyn Outer>) -> Result<Found> {
    let Round { schema, values } = &*context.round(round.id());
    let (mut columns, tree) = inputs.add_table(Origin::LastRound(round.id()), schema.clone());
    let Some(values) = values else { return Ok((columns, tree, vec![])) };
    let own = columns.supported.split_off(columns.supported.len() - values.keys);
    if context.is_looking() {
        return Ok((columns, tree, vec![]));
    }
    // A subquery that reads it uses all of these values, and then it runs for the same ones.
    let Some((_, exprs)) = outer.and_then(|outer| outer.values()).filter(|(known, _)| known.query == values.query) else {
        return round.unsupported("a subquery that uses the tables before it, and reads");
    };
    let open = own.into_iter().enumerate().map(|(number, own)| values.is_same(number, exprs[number].clone(), own.expr)).collect();
    Ok((columns, tree, open))
}
