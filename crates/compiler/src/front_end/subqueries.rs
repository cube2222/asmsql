//! Subqueries in expressions, and the names that they can use from the queries around them.
//!
//! One that doesn't use any becomes a constant. All others are joined with the rows of the query around them, see [`Level`]. There
//! are three ways to do that, and the first one that's possible is taken:
//!
//! 1. **Its tables become a part of the join,** if it only chooses, calculates and filters rows: `EXISTS (SELECT * FROM b WHERE b.k = a.k)`
//!    is a join with `b` that only says whether there's a match.
//! 2. **It's grouped by its own keys,** if all that connects it are equalities: `(SELECT max(y) FROM b WHERE b.k = a.k)` is a join with
//!    `SELECT k, max(y) FROM b GROUP BY k`.
//! 3. **It runs for all different values that the outer rows have.** This works for all others, apart from a few rare kinds that are an error. The outer rows are stored first, the values are
//!    one more table of the subquery, and everything in there is grouped by them.
//!
//! In the last two, whatever comes after the aggregates is calculated in the query around it.
//!
//! If it only returns its best row by an order that's also in one of its conditions, its tables become a part of the join as well, see [`BestRowOf`].

use super::{
    AliasScope, Body, Clauses, Columns, NoColumns, Output, as_of,
    expression::{Results, Scope, aliased, exact, expression, is_count, not, passes, predicate},
    intervals::{self, Interval},
    level::Level,
    numbers::{Number, Unnests, is_number, rows_of, values_of},
    outside::{is_name, known, name_outside, names, seen_from_inside, seen_from_outside},
    over_list::{self, Rows},
    recursion::{self, Round},
    star::Expanded,
    tables::{Found, Inputs, inner},
    json, outputs_of, random, types, unnest, unsupported, walk::walk,
};
use crate::{BestMatch, Column, Comparison, Error, Expr, ExprKind, Facts, First, IntervalKind, JoinKind, JoinTree, Known, Named, Origin, Plan, Program, Query, Result, Schema, SortKey, SubqueryId, Type, Wanted, Zone};
use sqlparser::{
    ast::{self, InTarget, SetExpr, Visitor},
    tokenizer::Location,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, HashSet},
    ops::ControlFlow,
    rc::Rc,
};

/// What's asked about a subquery.
enum Asked {
    /// The value of its only row.
    Value,
    /// Whether there's a row.
    Exists,
    /// Whether this holds for some row, for these values and its columns.
    Any(Vec<Expr>, Comparison),
}

/// The value of an expression that has a subquery next to an operator, or is one.
pub fn value(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let level = scope.around().level;
    if let Some(value) = level.and_then(|level| level.known(expr)) {
        return Ok(value);
    }
    let value = resolved(expr, scope)?;
    // It's not worth it for constants, and they can still change.
    if let Some(level) = level.filter(|_| !value.columns().is_empty()) {
        level.remember(expr, &value);
    }
    Ok(value)
}

fn resolved(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    match expr {
        ast::Expr::Subquery(query) => of(query, Asked::Value, scope),
        ast::Expr::Exists { subquery, negated } => {
            let exists = of(subquery, Asked::Exists, scope)?;
            Ok(if *negated { not(exists) } else { exists })
        }
        ast::Expr::In { expr: value, target: InTarget::Subquery(query), negated, global: false } => {
            let is_in = any(value, Comparison::Eq, query, scope)?;
            Ok(if *negated { not(is_in) } else { is_in })
        }
        ast::Expr::AnyOp { left, compare_op, right, .. } if let (Some(op), Some(query)) = (comparison(compare_op), subquery(right)) => any(left, op, query, scope),
        // It holds for all rows if the opposite doesn't for any of them.
        ast::Expr::AllOp { left, compare_op, right } if let (Some(op), Some(query)) = (comparison(compare_op), subquery(right)) => {
            Ok(not(any(left, op.negated(), query, scope)?))
        }
        _ => unsupported(expr),
    }
}

/// Whether [`value`] is for this kind of expression.
pub fn is_about_subquery(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Subquery(_) | ast::Expr::Exists { .. } | ast::Expr::In { target: InTarget::Subquery(_), .. } => true,
        ast::Expr::AnyOp { right, .. } | ast::Expr::AllOp { right, .. } => subquery(right).is_some(),
        _ => false,
    }
}

/// The largest parts of an expression that [`value`] is for.
pub fn within(expr: &ast::Expr) -> Vec<ast::Expr> {
    #[derive(Default)]
    struct Within {
        depth: usize,
        found: Vec<ast::Expr>,
    }
    impl Visitor for Within {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if is_about_subquery(expr) {
                if self.depth == 0 {
                    self.found.push(expr.clone());
                }
                self.depth += 1;
            }
            ControlFlow::Continue(())
        }

        fn post_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            self.depth -= is_about_subquery(expr) as usize;
            ControlFlow::Continue(())
        }
    }
    let mut within = Within::default();
    _ = walk(expr, &mut within);
    within.found
}

fn subquery(expr: &ast::Expr) -> Option<&ast::Query> {
    match expr {
        ast::Expr::Subquery(query) => Some(query),
        ast::Expr::Nested(inner) => subquery(inner),
        _ => None,
    }
}

pub fn comparison(op: &ast::BinaryOperator) -> Option<Comparison> {
    match op {
        ast::BinaryOperator::Eq => Some(Comparison::Eq),
        ast::BinaryOperator::NotEq => Some(Comparison::Ne),
        ast::BinaryOperator::Lt => Some(Comparison::Lt),
        ast::BinaryOperator::LtEq => Some(Comparison::Le),
        ast::BinaryOperator::Gt => Some(Comparison::Gt),
        ast::BinaryOperator::GtEq => Some(Comparison::Ge),
        _ => None,
    }
}

/// The left side can also be several values in brackets.
fn any(left: &ast::Expr, op: Comparison, query: &ast::Query, scope: &mut dyn Scope) -> Result<Expr> {
    // The join with that subquery needs them, so it's as if they were used in there.
    let outer = scope.around().outer;
    outer.inspect(|outer| outer.nest(true));
    let values = match left {
        ast::Expr::Tuple(values) if op == Comparison::Eq => values.iter().map(|value| expression(value, scope)).collect::<Result<_>>(),
        value => expression(value, scope).map(|value| vec![value]),
    };
    outer.inspect(|outer| outer.nest(false));
    let values = values?;
    of(query, Asked::Any(values, op), scope)
}

/// What a subquery stands for.
fn of(query: &ast::Query, asked: Asked, scope: &mut dyn Scope) -> Result<Expr> {
    let Around { context, level, outer, .. } = scope.around();
    if let Some(value) = context.known.values.get(&id(query)) {
        // A plain `NULL` takes the type of whatever is next to it, but this one has a type of its own.
        let is_plain = types::is_null(value) && !types::is_typed_null(value);
        return Ok(if is_plain { value.clone().cast(value.ty) } else { value.clone() });
    }
    // Whatever it uses is used by a subquery of this query, and not by the query itself.
    outer.inspect(|outer| outer.nest(true));
    let body = Body::new(query, scope.around().named)?;
    if let Some(round) = body.last_rounds().first() {
        return round.unsupported("a subquery in an expression that reads");
    }
    let look = context.look(query, &body, scope);
    outer.inspect(|outer| outer.nest(false));
    let look = look?;
    let ty = match &asked {
        Asked::Exists | Asked::Any(..) => Type::Boolean,
        Asked::Value => look.types.first().copied().unwrap_or(Type::Boolean),
    };
    let columns = match &asked {
        Asked::Exists => look.types.len(),
        Asked::Value => 1,
        Asked::Any(values, _) => values.len(),
    };
    if look.types.len() != columns {
        let what = if columns == 1 { "a value".into() } else { format!("{columns} values") };
        return unsupported(format!("a subquery with {} columns as {what}", look.types.len()));
    }
    if look.outer.is_empty() {
        match asked {
            Asked::Value => return context.constant(query, Wanted::Value, ty, scope),
            Asked::Exists => return context.constant(query, Wanted::Exists, ty, scope),
            Asked::Any(..) => {}
        }
    }
    if context.is_looking() {
        // Names that weren't looked up just now, because the subquery was known already.
        outer.inspect(|outer| outer.nest(true));
        let names = look.outer.iter().try_for_each(|used| scope.column(&name_outside(&used.name, context)?).map(|_| ()));
        outer.inspect(|outer| outer.nest(false));
        return names.map(|()| Expr::unknown(ty));
    }
    if let Body::Select(clauses) = &body && let Some(value) = context.function_of_list(id(query), clauses, &look, &asked, scope)?.filter(|value| value.ty == ty) {
        return Ok(value);
    }
    let Some(level) = level.filter(|level| !level.is_closed()) else {
        return unsupported("a subquery here that depends on the query around it, or one in `IN`");
    };
    let Body::Select(clauses) = &body else { unreachable!("all others were turned into a `SELECT`") };
    Joining { context, level, look: &look, clauses, id: id(query) }.join(asked, scope)
}

/// A subquery that's about to be joined with the rows of the query around it.
struct Joining<'s, 'a> {
    context: &'s Context<'s>,
    level: &'s Level,
    look: &'s Look,
    clauses: &'s Clauses<'a>,
    id: SubqueryId,
}

/// What a subquery that has a query of its own returns, apart from its own columns, so that its rows can be matched with the outer
/// ones.
#[derive(Default)]
pub struct Carried<'a> {
    /// The positions of conditions in its `WHERE` that connect it with the query around it. They are left out.
    pub left_out: BTreeSet<usize>,
    /// The side of each of them that is about its own tables. The rows are grouped by these.
    pub own: Vec<&'a ast::Expr>,
    /// The different values that the outer rows have.
    pub outer: Option<Values>,
    /// Whether the columns are the aggregates of the only group, and not what's calculated from them.
    pub only_aggregates: bool,
}

/// All different values that some rows have for the names that a subquery uses.
#[derive(Clone)]
pub struct Values {
    /// The query that returns them.
    pub query: usize,
    pub types: Vec<Type>,
    /// Which column each of the names is, or which ones if it's a struct.
    pub names: Vec<(ast::Expr, Expr)>,
    /// How many of the first columns tell them apart. The others follow from these.
    pub keys: usize,
    /// Those of the columns that stand for others.
    pub numbers: Vec<Number>,
}

impl Values {
    /// A query about these.
    fn rows(&self) -> (Level, FromValues<'_>) {
        let mut inputs = Inputs::default();
        let (columns, tree) = inputs.add_table(Origin::Query(self.query), self.schema());
        let columns = columns.supported.into_iter().map(|column| column.expr).collect();
        let outer = FromValues { values: self, columns, table: 0 };
        (Level::new(inputs, tree).with_numbers_of(Some(&outer)), outer)
    }

    pub fn schema(&self) -> Schema {
        Schema::unknown(self.types.iter().enumerate().map(|(number, ty)| (number.to_string(), *ty)))
    }

    /// The numbers where these are the columns.
    pub fn numbers_in(&self, columns: &[Expr]) -> Vec<Number> {
        self.numbers.iter().map(|number| number.map(&|column| columns[column].column_number())).collect()
    }

    /// Whether something is the same as a key.
    pub fn is_same(&self, key: usize, value: Expr, other: Expr) -> Expr {
        let is_it = |number: &Number| number.column.column_number() == key;
        // Null is one of the values that the outer rows have, but its number isn't null.
        if self.numbers.iter().any(is_it) { is_number(&value, &other) } else { types::same_or_null(value, other) }
    }
}

/// A subquery of which only the best row is needed:
///
/// ```text
/// (SELECT price FROM prices WHERE symbol = t.symbol AND time <= t.time ORDER BY time DESC LIMIT 1)     the price in the best match of `t ASOF JOIN prices`
/// (SELECT max(time) FROM prices WHERE symbol = t.symbol AND time <= t.time)                            the time in there
/// ```
pub struct BestRowOf {
    /// The best row of these is the one that's joined.
    tree: JoinTree,
    pub on: Option<Expr>,
    pub best: BestMatch,
    columns: Vec<Output>,
}

/// Which row is the best one.
#[derive(Clone, Copy)]
enum BestBy<'a> {
    Order,
    Extreme { value: &'a ast::Expr, is_largest: bool },
}

impl<'a> BestBy<'a> {
    /// `None` if it needs more than one row, or if there's no order.
    fn of(clauses: &Clauses<'a>, aggregates: &'a [ast::Expr]) -> Option<Self> {
        if !clauses.from.last_rounds().is_empty() || clauses.has_windows() || clauses.has_unnests() || clauses.select.distinct.is_some() || clauses.offset.is_some() {
            return None;
        }
        if clauses.is_grouped() {
            let [ast::Expr::Function(function)] = aggregates else { return None };
            let is_largest = match &function.name.to_string().to_lowercase()[..] {
                "max" => true,
                "min" => false,
                _ => return None,
            };
            let ast::FunctionArguments::List(list) = &function.args else { return None };
            let [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(value))] = &list.args[..] else { return None };
            // Without a filter or anything else.
            let is_plain = function.to_string().eq_ignore_ascii_case(&format!("{}({value})", function.name));
            return (is_plain && clauses.has_only_total()).then_some(BestBy::Extreme { value, is_largest });
        }
        let is_first = matches!(clauses.limit, Some(limit) if limit.to_string() == "1");
        let has_key = matches!(clauses.order_by, Some(ast::OrderByKind::Expressions(keys)) if !keys.is_empty());
        (is_first && has_key).then_some(BestBy::Order)
    }
}

impl Context<'_> {
    /// `None` if a subquery isn't like that. Its tables become new inputs, and the conditions that use the query around it say what a match is.
    fn best_row(&self, clauses: &Clauses, by: BestBy, look: &Look, level: &Level, inputs: &mut Inputs, scope: &mut dyn Scope) -> Result<Option<BestRowOf>> {
        if look.outer.iter().any(|used| used.elsewhere) {
            return Ok(None);
        }
        let so_far = self.so_far();
        let outer = Direct::new(scope, look);
        let around = Around { context: self, named: &clauses.named, outer: Some(&outer), level: None, filters: &clauses.early_filters() };
        let tables = clauses.tables(None, inputs, around)?;
        if tables.tree.tables().is_empty() {
            return Ok(None);
        }
        let own = Level::new(std::mem::replace(inputs, inputs.after()), tables.tree.clone());
        let around = Around { level: Some(&own), ..around };
        let mut on = vec![];
        for condition in clauses.conditions() {
            let passes = passes(condition, &mut clauses.scope(&tables, around))?;
            if look.uses(condition) { on.push(passes) } else { own.filter(passes) }
        }
        let on = on.into_iter().reduce(types::and);
        let (value, is_largest, then, columns) = match by {
            BestBy::Order => {
                let (columns, mut sort) = clauses.outputs(&mut clauses.scope(&tables, around))?;
                let SortKey { expr, descending, .. } = sort.remove(0);
                (expr, descending, sort, columns)
            }
            BestBy::Extreme { value, is_largest } => {
                let value = exact(value, &mut clauses.scope(&tables, around))?;
                (value.clone().without_small(), is_largest, vec![], vec![Output { expr: value, name: String::new() }])
            }
        };
        let (own_inputs, tree) = own.into_parts();
        let own_columns = own_inputs.columns_in(&tree);
        *inputs = own_inputs;
        // All others are from the query around it.
        let outer_columns: BTreeSet<usize> = on.iter().flat_map(|on| on.column_numbers()).filter(|column| !own_columns.contains(column)).collect();
        let is_possible = |expr: &Expr| !expr.is_fallible() && expr.column_numbers().is_subset(&own_columns);
        let is_possible = (value.ty == Type::Text || !value.ty.is_text()) && is_possible(&value) && then.iter().all(|key| !key.expr.ty.is_text() && is_possible(&key.expr));
        let Some(by) = as_of::in_range(&value.ordered(), on.as_ref(), [&outer_columns, &own_columns]).filter(|_| is_possible) else {
            self.only_so_far(so_far);
            *inputs = level.next_inputs();
            return Ok(None);
        };
        Ok(Some(BestRowOf { tree, on, best: BestMatch { by, is_largest, then, keeps_left: false, keeps_right: false }, columns }))
    }
}

impl Joining<'_, '_> {
    fn join(&self, asked: Asked, scope: &mut dyn Scope) -> Result<Expr> {
        if self.can_merge(&asked) {
            return self.merged(asked, scope);
        }
        if matches!(asked, Asked::Value) && !self.clauses.is_grouped() && let Some(value) = self.best_value(&[], scope)? {
            return Ok(value);
        }
        if self.clauses.has_only_total() && !self.look.outer.is_empty() {
            let (columns, exists) = self.only_group(!matches!(asked, Asked::Exists), scope)?;
            return only_row(&asked, columns.into_iter().map(|column| column.expr).collect(), exists);
        }
        let unnests = if !matches!(asked, Asked::Value) && self.only_looks() { Unnests::ToLook } else { self.look.unnests };
        let (columns, inputs, tree, on) = self.table(false, unnests, scope)?;
        Ok(match asked {
            Asked::Value => {
                self.level.join(JoinKind::Single, inputs, tree, on);
                columns.into_iter().next().expect("it has a column")
            }
            Asked::Exists => self.level.mark(JoinKind::Mark, inputs, tree, on),
            Asked::Any(values, op) => {
                let holds = compare_all(values, op, columns)?;
                self.level.mark(|input| JoinKind::In(input, holds), inputs, tree, on)
            }
        })
    }

    /// The only column of its best row, if that's all it returns. Then it's joined with that.
    fn best_value(&self, aggregates: &[ast::Expr], scope: &mut dyn Scope) -> Result<Option<Expr>> {
        let Joining { context, level, look, clauses, .. } = *self;
        let Some(by) = BestBy::of(clauses, aggregates).filter(|_| !look.outer.is_empty()) else { return Ok(None) };
        // That can add inputs, so it has to happen first.
        look.outer.iter().try_for_each(|used| scope.column(&seen_from_outside(&used.name)).map(|_| ()))?;
        let mut inputs = level.next_inputs();
        let Some(BestRowOf { tree, on, best, columns }) = context.best_row(clauses, by, look, level, &mut inputs, scope)? else { return Ok(None) };
        let value = columns.into_iter().next().expect("it has a column").expr;
        Ok(Some(level.joined_value(JoinKind::Best(Box::new(BestMatch { keeps_left: true, ..best })), inputs, tree, on, value)))
    }

    /// Makes a query for it, whose result is a table. Returns its columns, and what has to be true for its rows to match the outer ones.
    fn table(&self, only_aggregates: bool, unnests: Unnests, scope: &mut dyn Scope) -> Result<(Vec<Expr>, Inputs, JoinTree, Option<Expr>)> {
        let (carried, on) = match self.own_keys(only_aggregates).filter(|_| !self.has_failed()) {
            Some(keys) => self.with_own_keys(keys, scope)?,
            None => self.with_outer_values(unnests, scope)?,
        };
        // It runs for all keys, and the outer rows may not have the one that fails.
        let has_own_keys = carried.outer.is_none() && !on.is_empty();
        let carried = Carried { only_aggregates, ..carried };
        let query = self.clauses.resolve(self.context, None, &carried)?;
        let query = Query { can_fail_without_reason: has_own_keys.then_some(self.id), ..query };
        let mut inputs = self.level.next_inputs();
        let schema = query.schema();
        let (Columns { supported: mut columns, .. }, tree) = inputs.add_table(Origin::Query(self.context.add(query)), schema);
        let keys = columns.split_off(columns.len() - on.len());
        let same = |(number, (outer, own)): (usize, (Expr, Output))| match &carried.outer {
            Some(values) => Ok(values.is_same(number, outer, own.expr)),
            None => types::compare(Comparison::Eq, outer, own.expr),
        };
        let on = on.into_iter().zip(keys).enumerate().map(same).collect::<Result<Vec<Expr>>>()?.into_iter().reduce(types::and);
        Ok((columns.into_iter().map(|column| column.expr).collect(), inputs, tree, on))
    }

    /// Whether it can't run for all of its own keys.
    fn has_failed(&self) -> bool {
        let known = self.context.known;
        !self.look.outer.is_empty() && (known.all_failed || known.failed.contains(&self.id))
    }

    /// Whether it only goes through lists. Then finding out which ones are equal takes longer than looking at each of them.
    fn only_looks(&self) -> bool {
        let Clauses { from, limit, offset, .. } = self.clauses;
        let is_about_values = !self.clauses.is_grouped() && !self.clauses.has_windows() && limit.is_none() && offset.is_none();
        self.look.unnests != Unnests::Never && is_about_values && from.has_only_lists() && !self.clauses.has_subqueries()
    }

    /// Whether its tables can become a part of the join.
    fn can_merge(&self, asked: &Asked) -> bool {
        let Clauses { select, limit, offset, .. } = self.clauses;
        let is_about_rows = !self.clauses.is_grouped() && !self.clauses.has_windows() && !self.clauses.has_unnests() && limit.is_none() && offset.is_none();
        // If it's the same row twice, that only matters for a value.
        let is_possible = is_about_rows && (select.distinct.is_none() || !matches!(asked, Asked::Value));
        is_possible && self.look.outer.iter().all(|used| !used.elsewhere)
    }

    fn merged(&self, asked: Asked, scope: &mut dyn Scope) -> Result<Expr> {
        let Joining { context, level, look, clauses, .. } = *self;
        // Groups get some values of the outer rows only once they're needed. That adds inputs, so it has to happen before this adds its own.
        look.outer.iter().try_for_each(|used| scope.column(&seen_from_outside(&used.name)).map(|_| ()))?;
        let outer = Direct::new(scope, look);
        let around = Around { context, named: &clauses.named, outer: Some(&outer), level: None, filters: &clauses.early_filters() };
        let mut inputs = level.next_inputs();
        let mut tables = clauses.tables(None, &mut inputs, around)?;
        // Without tables, it has a single row.
        let is_row = tables.tree.tables().is_empty();
        tables.with_input(&mut inputs);
        let own = Level::new(inputs, tables.tree.clone());
        let around = Around { level: Some(&own), ..around };
        let (mut on, mut filters): (Vec<Expr>, Vec<Expr>) = (vec![], vec![]);
        for condition in clauses.conditions() {
            if look.uses(condition) { &mut on } else { &mut filters }.push(passes(condition, &mut clauses.scope(&tables, around))?);
        }
        let columns = match asked {
            Asked::Exists => vec![],
            _ => outputs_of(clauses, &mut clauses.scope(&tables, around))?,
        };
        if is_row && own.is_only_table() {
            // Nothing has to be joined for that.
            return only_row(&asked, columns, filters.into_iter().chain(on).reduce(types::and));
        }
        filters.into_iter().for_each(|condition| own.filter(condition));
        let on = on.into_iter().reduce(types::and);
        let (inputs, tree) = own.into_parts();
        Ok(match asked {
            Asked::Exists => level.mark(JoinKind::Mark, inputs, tree, on),
            Asked::Any(values, op) => {
                let holds = compare_all(values, op, columns)?;
                level.mark(|input| JoinKind::In(input, holds), inputs, tree, on)
            }
            Asked::Value => {
                level.joined_value(JoinKind::Single, inputs, tree, on, columns.into_iter().next().expect("it has a column"))
            }
        })
    }

    /// The conditions that connect it with the query around it, if all of them are equalities between something of its own and
    /// something from outside: their positions in `WHERE`, and both sides.
    fn own_keys(&self, is_single: bool) -> Option<Vec<(usize, &ast::Expr, &ast::Expr)>> {
        let (look, clauses) = (self.look, self.clauses);
        if look.outer.is_empty() {
            return Some(vec![]);
        }
        let is_possible = |used: &Used| !used.elsewhere && (is_single || !used.in_results);
        // With several groupings, there can be a row for each of the outer ones, also if nothing matches.
        let has_other_total = clauses.group_by.has_total() && !clauses.group_by.is_total();
        if has_other_total || !look.outer.iter().all(is_possible) {
            return None;
        }
        let mut keys = vec![];
        for (number, condition) in clauses.conditions().into_iter().enumerate().filter(|(_, condition)| look.uses(condition)) {
            let ast::Expr::BinaryOp { left, op: ast::BinaryOperator::Eq, right } = condition else { return None };
            let sides = [left, right].map(|side| (look.uses(side), names(side).iter().any(|name| !look.is_outer(name))));
            // A subquery on the outer side can be about its own tables.
            let is_outside = |side: &ast::Expr| within(side).is_empty();
            keys.push(match sides {
                [(true, false), (false, true)] if is_outside(left) => (number, &**right, &**left),
                [(false, true), (true, false)] if is_outside(right) => (number, &**left, &**right),
                _ => return None,
            });
        }
        Some(keys)
    }

    fn with_own_keys<'k>(&self, keys: Vec<(usize, &'k ast::Expr, &'k ast::Expr)>, scope: &mut dyn Scope) -> Result<(Carried<'k>, Vec<Expr>)> {
        let on = keys.iter().map(|(_, _, outer)| expression(&seen_from_outside(outer), scope)).collect::<Result<_>>()?;
        let carried = Carried { left_out: keys.iter().map(|(number, ..)| *number).collect(), own: keys.iter().map(|(_, own, _)| *own).collect(), ..Carried::default() };
        Ok((carried, on))
    }

    /// Stores the outer rows, and finds the different values that they have.
    fn with_outer_values<'k>(&self, unnests: Unnests, scope: &mut dyn Scope) -> Result<(Carried<'k>, Vec<Expr>)> {
        let value = |used: &Used| known(&used.name, scope.column(&seen_from_outside(&used.name))?);
        let names = self.look.outer.iter().map(value).collect::<Result<Vec<_>>>()?;
        let names = self.look.outer.iter().map(|used| used.name.clone()).zip(names).collect();
        let (values, exprs) = values_of(self.level, self.context, names, unnests);
        Ok((Carried { outer: Some(values), ..Carried::default() }, exprs))
    }

    /// Joins the outer rows with its aggregates. The query around it calculates what comes after these, and can use its own columns for
    /// that. Returns the columns of its only row, and a condition if that one doesn't always exist.
    fn only_group(&self, needs_columns: bool, scope: &mut dyn Scope) -> Result<(Vec<Output>, Option<Expr>)> {
        if self.clauses.has_windows() {
            return unsupported("window functions over the only group of a subquery that depends on the query around it");
        }
        if self.clauses.has_unnests() {
            return unsupported("`unnest` of the only group of a subquery that depends on the query around it");
        }
        let clauses = self.clauses;
        let of_clauses = clauses.aggregates();
        let of_list = self.context.over_list(self.id, clauses, self.look, scope, |rows, around| rows.aggregates(&of_clauses, around))?;
        let aggregates = if let Some(aggregates) = of_list { aggregates } else if let Some(value) = self.best_value(&of_clauses, scope)? { vec![value] } else {
            let (aggregates, inputs, tree, on) = self.table(true, self.look.unnests, scope)?;
            self.level.join(JoinKind::Left, inputs, tree, on);
            aggregates
        };
        of_only_group(clauses, of_clauses, aggregates, needs_columns, scope)
    }
}

/// The columns of a subquery with a single group, given its aggregates, and whether that group passes `HAVING`. See [`Joining::only_group`].
fn of_only_group(clauses: &Clauses, of_clauses: Vec<ast::Expr>, aggregates: Vec<Expr>, needs_columns: bool, scope: &mut dyn Scope) -> Result<(Vec<Output>, Option<Expr>)> {
    let known = of_clauses.into_iter().zip(aggregates).map(|(aggregate, value)| {
        // The count of nothing is 0, and all others are null.
        let zero = Expr::constant(0, value.ty);
        let value = if matches!(&aggregate, ast::Expr::Function(function) if is_count(function)) { types::first_present(vec![value, zero]) } else { value };
        (aggregate, value)
    });
    let results = Results { items: &clauses.select.projection, count: clauses.select.projection.len() };
    let mut scope = OnlyGroup { aggregates: known.collect(), outer: scope, named: &clauses.named, results };
    let columns = if needs_columns || clauses.select.having.is_some() { clauses.columns(&mut scope)?.supported } else { vec![] };
    let having = clauses.select.having.as_ref().map(|having| predicate(having, &mut AliasScope { input: &mut scope, outputs: &columns, alias_first: false }));
    let (offset, rows) = clauses.numbers_of_rows(scope.around())?;
    let exists = if offset > 0 || rows == Some(0) { Some(Expr::constant(0, Type::Boolean)) } else { having.transpose()? };
    Ok((columns, exists))
}

/// What's asked about a subquery that has a single row, or none if a condition isn't true.
fn only_row(asked: &Asked, columns: Vec<Expr>, exists: Option<Expr>) -> Result<Expr> {
    let no = || Expr::constant(0, Type::Boolean);
    let (value, otherwise) = match asked {
        Asked::Exists => (Expr::constant(1, Type::Boolean), no()),
        Asked::Any(values, op) => (compare_all(values.clone(), *op, columns)?, no()),
        Asked::Value => {
            let value = columns.into_iter().next().expect("it has a column");
            let ty = value.ty;
            (value, Expr::null(ty))
        }
    };
    Ok(match exists {
        Some(exists) => Expr::case_if_needed(exists, value, otherwise),
        None => value,
    })
}

pub fn compare_all(values: Vec<Expr>, op: Comparison, columns: Vec<Expr>) -> Result<Expr> {
    let all = values.into_iter().zip(columns).map(|(value, column)| types::compare(op, value, column)).collect::<Result<Vec<Expr>>>()?;
    Ok(all.into_iter().reduce(types::and).expect("there's at least one"))
}

/// What comes after the aggregates of a subquery with a single group, in the query around it.
struct OnlyGroup<'s, 'a, 'b> {
    aggregates: HashMap<ast::Expr, Expr>,
    outer: &'s mut dyn Scope<'a>,
    named: &'b [recursion::Named<'b>],
    results: Results<'b>,
}

impl<'b, 'a: 'b> Scope<'b> for OnlyGroup<'_, 'a, 'b> {
    fn around(&self) -> Around<'b> {
        Around { named: self.named, ..self.outer.around() }
    }

    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        if let Some(value) = self.aggregates.get(expr) {
            return Ok(Some(value.clone()));
        }
        let context = self.outer.around().context;
        let is_result = !context.is_about_columns() && self.results.find(expr).is_some();
        match expr {
            _ if is_result && let Err(Error::UnknownColumn(_)) = context.only_columns(|| self.outer.column(expr)) => aliased(expr, self).map(Some),
            // Its own columns are only there within aggregates.
            _ if is_name(expr) => match self.outer.column(&seen_from_outside(expr)) {
                Err(Error::UnknownColumn(name)) => Err(Error::NotGrouped(name)),
                column => column,
            },
            _ => Ok(None),
        }
    }

    fn results(&mut self) -> Option<&mut Results<'b>> {
        Some(&mut self.results)
    }

    fn rows(&mut self) -> Result<Vec<Expr>> {
        // There's one for each of the outer ones.
        Ok(vec![random::any_row(&mut *self.outer)?])
    }

    fn outer_row(&mut self) -> Result<Option<Expr>> {
        Ok(None)
    }
}

// ---- What's known about a subquery before it's joined ----

/// What a subquery is like from outside.
struct Look {
    /// The names that it uses from the queries around it.
    outer: Vec<Used>,
    /// The types of its columns, and their names.
    types: Vec<Type>,
    names: Vec<String>,
    unnests: Unnests,
    /// The names of what it has in `SELECT` that need something from outside.
    results: Vec<String>,
}

/// A name from outside.
#[derive(Clone)]
struct Used {
    name: ast::Expr,
    /// Whether it's used after the aggregates, or after `WHERE` if there are none.
    in_results: bool,
    /// Whether it's used anywhere else but there and in `WHERE`, or by a subquery within this one.
    elsewhere: bool,
}

impl Look {
    fn is_outer(&self, name: &ast::Expr) -> bool {
        self.outer.iter().any(|used| used.name == *name)
    }

    /// Whether an expression needs anything from outside.
    fn uses(&self, expr: &ast::Expr) -> bool {
        // `n.x` can also be a field of a column with a struct or JSON.
        let is_outer = |name: &ast::Expr| self.is_outer(name) || self.is_result(name);
        let starts_outside = |name: &ast::Expr| match name {
            ast::Expr::CompoundIdentifier(names) => (1..names.len()).any(|count| is_outer(&json::first_names(names, count))),
            _ => false,
        };
        names(expr).iter().any(|name| is_outer(name) || starts_outside(name))
    }

    fn is_result(&self, name: &ast::Expr) -> bool {
        matches!(name, ast::Expr::Identifier(name) if self.results.iter().any(|result| result.eq_ignore_ascii_case(&name.value)))
    }

    /// Looks for these. An item can use the names of those before it.
    fn with_results(mut self, clauses: &Clauses) -> Self {
        for item in &clauses.select.projection {
            if let ast::SelectItem::ExprWithAlias { expr, alias } = item && !self.outer.is_empty() && self.uses(expr) {
                self.results.push(alias.value.clone());
            }
        }
        self
    }
}

/// The parts of a query, in the order in which they are resolved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Tables,
    Conditions,
    /// The keys of groups, and what aggregates are about.
    Groups,
    Results,
}

/// The query around a subquery.
pub trait Outer {
    /// What a name means there.
    fn column(&self, name: &ast::Expr) -> Result<Expr>;

    /// What comes next. This matters while a subquery is only looked at.
    fn start(&self, _part: Part) {}

    /// Whether the names that come now are used by a subquery within the subquery.
    fn nest(&self, _starts: bool) {}

    /// What the query with these rows can use from around itself. Only known while a subquery is looked at, because after that, one table can have all values from outside.
    fn further(&self) -> Option<&dyn Outer> {
        None
    }

    /// Whether a name is about the tables of that query.
    fn has(&self, _name: &ast::Expr) -> bool {
        false
    }

    /// Whether it's not really a query around, but the one that an expression is in.
    fn is_same_query(&self) -> bool {
        false
    }

    /// The input that has the values of the outer rows, if they are a table.
    fn table(&self) -> Option<usize> {
        None
    }

    /// These values, and the columns that they are.
    fn values(&self) -> Option<(&Values, &[Expr])> {
        None
    }

    /// The different values of that table for some names, given the columns that these are. See [`values_of`] for `unnests`. Also returns a table if one was
    /// added to the inputs, which says which of the values belong to which ones of these, and how it's joined with that table.
    fn some_values(&self, _: &Context, _: Vec<(ast::Expr, Expr)>, _unnests: Unnests, _: &mut Inputs) -> (Values, Vec<Expr>, Option<(JoinTree, Vec<Expr>)>) {
        unreachable!("there's no table");
    }
}

/// Remembers which names a subquery uses.
struct Recorder<'s, 'a> {
    scope: RefCell<&'s mut dyn Scope<'a>>,
    used: RefCell<Vec<Used>>,
    part: Cell<Part>,
    nested: Cell<usize>,
    /// Whether that's an expression of the query that the scope is about, and not a subquery.
    is_expression: bool,
}

impl Outer for Recorder<'_, '_> {
    fn column(&self, name: &ast::Expr) -> Result<Expr> {
        let mut scope = self.scope.borrow_mut();
        let outside = name_outside(name, scope.around().context)?;
        let column = known(name, scope.column(&outside)?)?;
        let (part, is_nested) = (self.part.get(), self.nested.get() > 0);
        let mut used = self.used.borrow_mut();
        let known = used.iter().position(|other| other.name == *name).unwrap_or_else(|| {
            used.push(Used { name: name.clone(), in_results: false, elsewhere: false });
            used.len() - 1
        });
        used[known].in_results |= part == Part::Results;
        used[known].elsewhere |= is_nested || matches!(part, Part::Tables | Part::Groups);
        Ok(Expr::unknown(column.ty))
    }

    fn start(&self, part: Part) {
        if self.nested.get() == 0 {
            self.part.set(part);
        }
    }

    fn nest(&self, starts: bool) {
        self.nested.set(if starts { self.nested.get() + 1 } else { self.nested.get() - 1 });
    }

    fn further(&self) -> Option<&dyn Outer> {
        let next = self.scope.borrow().around().outer?;
        if next.is_same_query() { next.further() } else { Some(next) }
    }

    fn has(&self, name: &ast::Expr) -> bool {
        let scope = self.scope.borrow();
        scope.has(name) || scope.around().outer.is_some_and(|outer| outer.is_same_query() && outer.has(name))
    }

    fn is_same_query(&self) -> bool {
        self.is_expression
    }
}

/// Uses the columns of the query around it as they are, because both are joined.
struct Direct<'s, 'a> {
    scope: RefCell<&'s mut dyn Scope<'a>>,
    /// Whether it needs to know which row that is.
    uses_row: bool,
}

impl<'s, 'a> Direct<'s, 'a> {
    fn new(scope: &'s mut dyn Scope<'a>, look: &Look) -> Self {
        Direct { scope: RefCell::new(scope), uses_row: look.outer.iter().any(|used| random::is_row(&used.name)) }
    }
}

impl Outer for Direct<'_, '_> {
    fn column(&self, name: &ast::Expr) -> Result<Expr> {
        if random::is_row(name) && !self.uses_row {
            return Err(Error::UnknownColumn(name.to_string()));
        }
        let mut scope = self.scope.borrow_mut();
        let outside = name_outside(name, scope.around().context)?;
        known(name, scope.column(&outside)?)
    }
}

/// What a subquery in `FROM` can use, if all that it's asked for are names from outside. An aggregate can still need another mark, which only the outer query knows.
struct OnlyOuter<'a>(Around<'a>);

impl<'a> Scope<'a> for OnlyOuter<'a> {
    fn around(&self) -> Around<'a> {
        self.0
    }

    fn column(&mut self, name: &ast::Expr) -> Result<Option<Expr>> {
        match self.0.outer {
            Some(outer) => outer.column(name).map(Some),
            // There's nothing that an aggregate could belong to, so its columns are what's unknown.
            None => Err(Error::UnknownColumn(names(name).first().unwrap_or(name).to_string())),
        }
    }
}

/// For a subquery in `FROM`, whose names from outside can only be about the query around the one that it's in.
pub struct Further<'a> {
    pub outer: &'a dyn Outer,
    pub context: &'a Context<'a>,
}

impl Outer for Further<'_> {
    fn column(&self, name: &ast::Expr) -> Result<Expr> {
        if random::is_row(name) {
            // The rows of the subquery that it's in have that already.
            return Err(Error::UnknownColumn(name.to_string()));
        }
        self.outer.column(&name_outside(name, self.context)?)
    }

    fn start(&self, part: Part) {
        self.outer.start(part);
    }

    fn nest(&self, starts: bool) {
        self.outer.nest(starts);
    }

    fn further(&self) -> Option<&dyn Outer> {
        Some(self.outer)
    }

    fn table(&self) -> Option<usize> {
        self.outer.table()
    }

    fn values(&self) -> Option<(&Values, &[Expr])> {
        self.outer.values()
    }

    fn some_values(&self, context: &Context, names: Vec<(ast::Expr, Expr)>, unnests: Unnests, inputs: &mut Inputs) -> (Values, Vec<Expr>, Option<(JoinTree, Vec<Expr>)>) {
        self.outer.some_values(context, names, unnests, inputs)
    }
}

/// What's around the place where a subquery from `WITH` is written, for a query that uses it further in. The queries in between pass the names on.
pub struct WhereWritten<'a> {
    outer: &'a dyn Outer,
    /// How many queries are in between.
    further: usize,
}

impl<'a> WhereWritten<'a> {
    /// Without the queries in between.
    fn itself(&self) -> Option<&'a dyn Outer> {
        (0..self.further).try_fold(self.outer, |outer, _| outer.further())
    }
}

impl Outer for WhereWritten<'_> {
    fn column(&self, name: &ast::Expr) -> Result<Expr> {
        self.outer.column(&seen_from_inside(name, self.further))
    }

    fn start(&self, part: Part) {
        self.outer.start(part);
    }

    fn nest(&self, starts: bool) {
        self.outer.nest(starts);
    }

    fn further(&self) -> Option<&dyn Outer> {
        self.itself()?.further()
    }

    fn has(&self, name: &ast::Expr) -> bool {
        self.itself().is_some_and(|outer| outer.has(name))
    }

    fn table(&self) -> Option<usize> {
        self.outer.table()
    }

    fn values(&self) -> Option<(&Values, &[Expr])> {
        self.outer.values()
    }

    fn some_values(&self, context: &Context, names: Vec<(ast::Expr, Expr)>, unnests: Unnests, inputs: &mut Inputs) -> (Values, Vec<Expr>, Option<(JoinTree, Vec<Expr>)>) {
        self.outer.some_values(context, names, unnests, inputs)
    }
}

/// Uses the values that the outer rows have, which are a table of the subquery.
pub struct FromValues<'a> {
    pub values: &'a Values,
    pub columns: Vec<Expr>,
    /// The number of the input that has them.
    pub table: usize,
}

impl FromValues<'_> {
    pub fn keys(&self) -> &[Expr] {
        &self.columns[..self.values.keys]
    }
}

impl Outer for FromValues<'_> {
    fn column(&self, name: &ast::Expr) -> Result<Expr> {
        let found = self.values.names.iter().find(|(other, _)| other == name);
        found.map(|(_, value)| value.map_columns(&|number| self.columns[number].column_number())).ok_or_else(|| Error::UnknownColumn(name.to_string()))
    }

    fn table(&self) -> Option<usize> {
        Some(self.table)
    }

    fn values(&self) -> Option<(&Values, &[Expr])> {
        Some((self.values, &self.columns))
    }

    fn some_values(&self, context: &Context, names: Vec<(ast::Expr, Expr)>, unnests: Unnests, inputs: &mut Inputs) -> (Values, Vec<Expr>, Option<(JoinTree, Vec<Expr>)>) {
        let FromValues { values, columns, .. } = self;
        let is_number = |column: &Expr| values.numbers_in(columns).iter().any(|number| number.column == *column);
        if columns.iter().all(|column| is_number(column) || names.iter().any(|(_, value)| value.columns().contains(&column))) {
            // It uses all of them.
            let position = |number: usize| columns.iter().position(|column| column.column_number() == number).expect("it's one of these");
            let names = names.iter().map(|(name, value)| (name.clone(), value.map_columns(&position))).collect();
            return (Values { names, ..(*values).clone() }, self.keys().to_vec(), None);
        }
        let (rows, own) = rows_of(context, values.query);
        rows.remember_numbers(values.numbers_in(&own));
        let (first, end) = (columns[0].column_number(), own.len());
        let names = names.into_iter().map(|(name, value)| (name, value.map_columns(&|column| column - first))).collect();
        let (some, keys) = values_of(&rows, context, names, unnests);
        if keys.iter().flat_map(|key| key.column_numbers()).all(|column| column < end) {
            return (some, keys.into_iter().map(|key| key.map_columns(&|column| column + first)).collect(), None);
        }
        // They got numbers of their own, so these have to be looked up.
        let pairs = context.add(rows.returning(context, [&own[..values.keys], &keys].concat()));
        let (found, tree) = inputs.add_table(Origin::Query(pairs), context.schema_of(pairs));
        let mut found: Vec<Expr> = found.supported.into_iter().map(|column| column.expr).collect();
        let keys = found.split_off(values.keys);
        let links = self.keys().iter().zip(found).enumerate().map(|(number, (key, other))| values.is_same(number, key.clone(), other)).collect();
        (some, keys, Some((tree, links)))
    }
}

// ---- What all queries of a statement share ----

/// What all queries of a statement have in common while they are resolved.
pub struct Context<'a> {
    /// The tables of the statement.
    names: &'a [String],
    schemas: &'a [Schema],
    known: &'a Known,
    /// What `now()` returns.
    pub now: i64,
    /// What random numbers are made from.
    pub seed: i64,
    /// The time zone of the session.
    pub zone: Zone,
    /// Whether there's still a `COLUMNS` in it.
    pub has_columns: bool,
    /// See [`Self::only_columns`].
    is_about_columns: Cell<bool>,
    /// Whether there are any intervals.
    pub has_intervals: Cell<bool>,
    state: RefCell<State>,
}

#[derive(Default)]
struct State {
    queries: Vec<Query>,
    first: Vec<First>,
    /// The queries for names from `WITH`.
    named: HashMap<SubqueryId, usize>,
    looks: HashMap<SubqueryId, Rc<Look>>,
    /// Subqueries that can't be a [function of a list](over_list), so that nobody has to try that again.
    not_over_list: HashSet<SubqueryId>,
    /// Whether a subquery from `WITH` uses the query around the one that it's written in.
    uses_outer: HashMap<SubqueryId, bool>,
    /// What a round is like, for the recursions around what's resolved right now.
    rounds: HashMap<SubqueryId, Rc<Round>>,
    /// Whether a subquery is just looked at, so that everything that's made for it goes away again.
    is_looking: bool,
    /// What has to change in the statement before it's resolved again.
    change: Option<Change>,
}

/// Something that's only known once a part of a statement is resolved.
pub enum Change {
    /// The place of an aggregate that belongs to a query further out than it says so far.
    Outside(Location),
    /// A query without `COLUMNS`.
    Expanded(Expanded),
    /// Nothing changes yet. This has to run first, because the columns of a [pivot](super::pivots) depend on it.
    Waits(Program),
}

/// How many queries there are.
#[derive(Clone, Copy)]
pub struct SoFar {
    queries: usize,
    first: usize,
}

/// Goes by the place of a `SELECT`, which stays the same if a part of the statement is copied. For `UNION` and so on, it's the one after
/// that, with a column that doesn't exist.
pub fn id(query: &ast::Query) -> SubqueryId {
    let mut body = &*query.body;
    let mut operations = 0;
    loop {
        body = match body {
            SetExpr::Select(select) => {
                let Location { line, column } = select.select_token.0.span.start;
                return (line as usize, (operations << 32) + column as usize);
            }
            SetExpr::SetOperation { right, .. } => {
                operations += 1;
                right
            }
            SetExpr::Query(query) => &query.body,
            // Those in `FROM` stay as they are, and all others were turned into a `SELECT`.
            _ => return (0, 0),
        };
    }
}

/// What a query can use apart from its own tables.
#[derive(Clone, Copy)]
pub struct Around<'a> {
    pub context: &'a Context<'a>,
    /// The subqueries from `WITH`.
    pub named: &'a [recursion::Named<'a>],
    pub outer: Option<&'a dyn Outer>,
    /// The rows that an expression is about, if subqueries can be joined with them.
    pub level: Option<&'a Level>,
    /// For joins that do much work for each row.
    pub filters: &'a [EarlyFilter<'a>],
}

/// A condition that all rows of the query have to pass in the end. If a table has all of its names, its rows can be filtered right away.
pub struct EarlyFilter<'a> {
    pub condition: &'a ast::Expr,
    /// The names in it that are from the query around this one, as far as that's certain before all tables are known.
    pub outer: Vec<ast::Expr>,
}

impl<'a> Context<'a> {
    pub fn new(names: &'a [String], schemas: &'a [Schema], known: &'a Known, (now, zone): (i64, Zone), seed: i64, has_columns: bool) -> Self {
        Context { names, schemas, known, now, seed, zone, has_columns, is_about_columns: Cell::new(false), has_intervals: Cell::new(false), state: RefCell::default() }
    }

    /// All queries that were made, and those that have to run first.
    pub fn into_queries(self) -> (Vec<Query>, Vec<First>) {
        let State { queries, first, .. } = self.state.into_inner();
        (queries, first)
    }

    pub fn is_outside(&self, aggregate: Location) {
        self.state.borrow_mut().change.get_or_insert(Change::Outside(aggregate));
    }

    /// Nobody sees the error.
    pub fn expand(&self, expanded: Expanded) -> Error {
        self.state.borrow_mut().change.get_or_insert(Change::Expanded(expanded));
        Error::Unsupported("`COLUMNS` here".into())
    }

    /// The value of a subquery that's needed to know which columns there are. If it isn't known yet, everything else waits for it, and whoever asks has to stop with any error.
    pub fn known_or_first(&self, query: &ast::Query, named: &[recursion::Named]) -> Result<Option<Expr>> {
        if let Some(value) = self.known.values.get(&id(query)) {
            return Ok(Some(value.clone()));
        }
        // It's really going to run, also if nothing else here does.
        let was_looking = std::mem::replace(&mut self.state.borrow_mut().is_looking, false);
        let resolved = Body::new(query, named).and_then(|body| body.resolve(self, None));
        self.state.borrow_mut().is_looking = was_looking;
        let root = self.add(resolved?);
        let state = &mut *self.state.borrow_mut();
        let first = First { query: root, subquery: id(query), wanted: Wanted::Value };
        let program = Program { queries: state.queries.clone(), root, first: [&state.first[..], &[first]].concat(), has_intervals: self.has_intervals.get() };
        state.change.get_or_insert(Change::Waits(program));
        Ok(None)
    }

    pub fn change(&self) -> Option<Change> {
        self.state.borrow_mut().change.take()
    }

    /// In there, names are only those of columns, and not of [what's in `SELECT`](super::expression::Results), in this query and those around it.
    pub fn only_columns<T>(&self, run: impl FnOnce() -> T) -> T {
        let before = self.is_about_columns.replace(true);
        let result = run();
        self.is_about_columns.set(before);
        result
    }

    pub fn is_about_columns(&self) -> bool {
        self.is_about_columns.get()
    }

    pub fn table(&self, name: &str) -> (Origin, Schema) {
        let number = self.names.iter().position(|other| other == name).expect("all tables of the statement were found before");
        let (origin, schema) = (Origin::Table(number), &self.schemas[number]);
        if !schema.facts.columns.iter().any(|column| column.ty == intervals::PARTS) || self.type_of_intervals() == intervals::PARTS {
            return (origin, schema.clone());
        }
        // From here on, all of its intervals can be large.
        let large = |(number, column): (usize, &Column)| {
            let value = Expr::column(number, column.ty);
            if column.ty == intervals::PARTS { intervals::as_kind(value, IntervalKind::Large).expect("it's always possible") } else { value }
        };
        let columns: Vec<Expr> = schema.facts.columns.iter().enumerate().map(large).collect();
        let names = (0..columns.len()).map(|number| number.to_string()).collect();
        let scan = Plan::Scan { origin, facts: schema.facts.clone() };
        let query = self.add(Query::new(Plan::Project { input: Box::new(scan), columns }, names));
        // The query has all columns that are stored, and the table still says which of them belong to a struct, for example.
        let composite = schema.composite.iter().map(|(number, ty)| (*number, intervals::with_large(*ty))).collect();
        (Origin::Query(query), Schema { facts: self.schema_of(query).facts, composite, ..schema.clone() })
    }

    /// Whether [some of them](Known::large_intervals) didn't fit.
    pub fn has_large_intervals(&self) -> bool {
        self.known.large_intervals
    }

    /// The type for an interval of which nothing is known. Whoever asks has one.
    pub fn type_of_intervals(&self) -> Type {
        self.has_intervals.set(true);
        if self.has_large_intervals() { intervals::LARGE } else { intervals::PARTS }
    }

    /// An interval in this statement.
    pub fn interval(&self, interval: Interval) -> Interval {
        self.has_intervals.set(true);
        if self.has_large_intervals() { interval.large() } else { interval }
    }

    pub fn add(&self, query: Query) -> usize {
        let queries = &mut self.state.borrow_mut().queries;
        queries.push(query);
        queries.len() - 1
    }

    /// Stores the rows of a query, for several others that read them.
    pub fn stored(&self, query: Query) -> Plan {
        let facts = Facts::unknown(query.types());
        Plan::Scan { origin: Origin::Query(self.add(query)), facts }
    }

    /// A subquery in `FROM` that needs a query of its own. There's only one for all places where it's used. Those are several ones if it has a name from `WITH`, or
    /// if it's within such a subquery that becomes a part of the queries that use it.
    pub fn table_of(&self, query: &ast::Query, body: &Body, label: Option<&str>, outer: Option<&dyn Outer>) -> Result<(Origin, Schema)> {
        let id = id(query);
        let before = self.state.borrow().named.get(&id).copied();
        let number = if let Some(number) = before { number } else {
            let number = self.add(Query { named: Some(Named::Subquery(id)), label: label.map(String::from), ..body.resolve(self, outer)? });
            self.state.borrow_mut().named.insert(id, number);
            number
        };
        Ok((Origin::Query(number), self.state.borrow().queries[number].schema()))
    }

    /// What a subquery from `WITH` can use from outside, where it's used in another query than the one that it's written in, which is so many queries `further` out. It never sees the queries that use it,
    /// so its names mean the same everywhere, as in standard SQL:
    ///
    /// ```text
    /// WITH w AS (SELECT i, i * 2 AS f FROM t WHERE f > 10) SELECT f, (SELECT count(*) FROM w) FROM w                  the `f` in `w` isn't the one of the outer rows
    /// SELECT (WITH w AS (SELECT x FROM b WHERE b.k = a.k) SELECT count(*) FROM (SELECT * FROM w) AS q) FROM a         but `a.k` is
    /// ```
    ///
    /// `None` if it doesn't use anything.
    pub fn where_written<'o>(&self, query: &ast::Query, body: &Body, around: Around<'o>, further: usize) -> Result<Option<WhereWritten<'o>>> {
        let Some(outer) = around.outer else { return Ok(None) };
        let written = WhereWritten { outer, further };
        // Rows of a round can belong to some values from outside, whatever their names are.
        if !body.last_rounds().is_empty() {
            return Ok(Some(written));
        }
        let known = self.state.borrow().uses_outer.get(&id(query)).copied();
        if !self.is_looking() {
            return Ok(Some(written).filter(|_| known.expect("the subquery that it's in was looked at before")));
        }
        let uses = if let Some(known) = known { known } else {
            let itself = written.itself();
            let uses = itself.is_some() && !self.look(query, body, &mut OnlyOuter(Around { outer: itself, ..around }))?.outer.is_empty();
            self.state.borrow_mut().uses_outer.insert(id(query), uses);
            uses
        };
        if !uses {
            return Ok(None);
        }
        // The queries in between pass on names, so they can't have the same ones.
        let look = self.look(query, body, &mut OnlyOuter(Around { outer: Some(&written), ..around }))?;
        for between in std::iter::successors(Some(outer), |outer| outer.further()).take(further) {
            if let Some(name) = look.outer.iter().map(|used| &used.name).find(|name| !random::is_row(name) && between.has(name)) {
                return unsupported(format!("`{name}` from around a `WITH` if a query that uses it has a column with that name as well"));
            }
        }
        Ok(Some(written))
    }

    /// Whether a subquery in `FROM` uses values of the outer rows, which are a table of the query that it's in.
    pub fn depends(&self, query: &ast::Query, body: &Body, around: Around) -> Result<bool> {
        if around.outer.is_none_or(|outer| outer.table().is_none()) {
            return Ok(false);
        }
        Ok(!self.outer_names(query, body, around)?.is_empty())
    }

    /// The names that such a subquery uses from the outer rows. Each row of a round belongs to some of their values, so it uses these as well.
    pub fn outer_names(&self, query: &ast::Query, body: &Body, around: Around) -> Result<Vec<ast::Expr>> {
        let mut names: Vec<ast::Expr> = self.look(query, body, &mut NoColumns(around))?.outer.iter().map(|used| used.name.clone()).collect();
        for (name, _) in body.last_rounds().iter().flat_map(|round| self.round(round.id()).values.clone()).flat_map(|values| values.names) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        Ok(names)
    }

    /// Whether a subquery in `FROM` uses some of these names, and also others. Somebody has to have looked at the query that it's in.
    pub fn is_about_both(&self, query: &ast::Query, names: &[ast::Expr]) -> bool {
        let state = self.state.borrow();
        let is_one = |used: &Used| names.contains(&seen_from_outside(&used.name));
        state.looks.get(&id(query)).is_some_and(|look| look.outer.iter().any(is_one) && !look.outer.iter().all(is_one))
    }

    /// From now on, this is what a round of a recursion is like.
    pub fn set_round(&self, recursion: SubqueryId, round: Round) {
        self.state.borrow_mut().rounds.insert(recursion, Rc::new(round));
    }

    pub fn round(&self, recursion: SubqueryId) -> Rc<Round> {
        self.state.borrow().rounds[&recursion].clone()
    }

    /// Such a subquery runs for all of these values as well, and is joined with them.
    pub fn dependent_table(&self, query: &ast::Query, body: &Body, inputs: &mut Inputs, around: Around) -> Result<Found> {
        let outer = around.outer.expect("it depends on something");
        let names = self.outer_names(query, body, around)?.into_iter().map(|name| Ok((name.clone(), outer.column(&seen_from_outside(&name))?))).collect::<Result<Vec<_>>>()?;
        let unnests = self.look(query, body, &mut NoColumns(around))?.unnests;
        let (values, exprs, added) = outer.some_values(self, names, unnests, inputs);
        let (columns, tree, on) = self.joined_with(query, body, values, exprs, inputs)?;
        Ok(match added {
            // That one is joined with the outer values.
            Some((added, links)) => (columns, inner([added, tree], Some(on)), links),
            None => (columns, tree, vec![on]),
        })
    }

    /// The names that a subquery in `FROM` uses from the tables before it, or from the query around these.
    pub fn names_from(&self, query: &ast::Query, body: &Body, scope: &mut dyn Scope) -> Result<Vec<ast::Expr>> {
        let names: Vec<ast::Expr> = self.look(query, body, scope)?.outer.iter().map(|used| seen_from_outside(&used.name)).collect();
        if self.is_looking() {
            // If the subquery was known already, nobody has asked for them just now.
            names.iter().try_for_each(|name| scope.column(name).map(|_| ()))?;
        }
        Ok(names)
    }

    /// The columns of a subquery in `FROM`, for looking at the query that it's in. This doesn't make anything again that somebody has looked at before, because names
    /// can lead to the same subquery in very many ways.
    pub fn schema_from(&self, query: &ast::Query, body: &Body, around: Around) -> Result<Schema> {
        let mut scope = OnlyOuter(around);
        // The query around it uses the same names from outside.
        self.names_from(query, body, &mut scope)?;
        let look = self.look(query, body, &mut scope)?;
        Ok(Schema::unknown(look.names.iter().cloned().zip(look.types.iter().copied())))
    }

    /// A subquery in `FROM` that uses the tables before it. The scope is theirs, and the level has their rows. If all joins are inner
    /// ones, `can_merge` is set. The filter is for the rows before it. Also returns what has to be true for its rows to match.
    ///
    /// If `can_be_best` is set, it can also be one whose best row is the only match.
    pub fn lateral(&self, query: &ast::Query, body: &Body, [can_merge, can_be_best]: [bool; 2], level: &Level, filter: Option<Expr>, scope: &mut dyn Scope) -> Result<(Inputs, Columns, JoinTree, Option<Expr>, Option<BestMatch>)> {
        let look = self.look(query, body, scope)?;
        let mut inputs = level.next_inputs();
        if self.is_looking() {
            let schema = Schema::unknown(look.names.iter().cloned().zip(look.types.iter().copied()));
            let (columns, tree) = inputs.add_table(Origin::Joined, schema);
            return Ok((inputs, columns, tree, None, None));
        }
        if can_merge
            && look.outer.iter().all(|used| !used.elsewhere)
            && let Some(clauses) = body.about_rows()
            && !clauses.has_subqueries()
            && clauses.from.is_inner()
        {
            let (columns, tree, _) = clauses.columns_of_rows(&mut inputs, self, Some(&Direct::new(scope, &look)))?;
            return Ok((inputs, columns, tree, None, None));
        }
        if can_be_best
            && let Body::Select(clauses) = body
            && let Some(by) = BestBy::of(clauses, &[]).filter(|_| !clauses.is_grouped())
            && let Some(BestRowOf { tree, on, best, columns }) = self.best_row(clauses, by, &look, level, &mut inputs, scope)?
        {
            return Ok((inputs, Columns { supported: columns, ..Columns::default() }, tree, on, Some(best)));
        }
        let names = look.outer.iter().map(|used| Ok((used.name.clone(), known(&used.name, scope.column(&seen_from_outside(&used.name))?)?))).collect::<Result<Vec<_>>>()?;
        // The fewer rows there are, the fewer values it has to run for.
        filter.into_iter().for_each(|filter| level.filter(filter));
        let (values, exprs) = values_of(level, self, names, look.unnests);
        // The rows before it may have been stored just now.
        let mut inputs = level.next_inputs();
        let (columns, tree, on) = self.joined_with(query, body, values, exprs, &mut inputs)?;
        Ok((inputs, columns, tree, Some(on), None))
    }

    /// Adds the result of a subquery for some values. Also returns the condition that these are the same as the ones of the outer rows,
    /// given what they are there.
    fn joined_with(&self, query: &ast::Query, body: &Body, values: Values, exprs: Vec<Expr>, inputs: &mut Inputs) -> Result<(Columns, JoinTree, Expr)> {
        let query = self.for_values(query, body, &values)?;
        let schema = query.schema();
        let (Columns { supported: mut columns, unsupported, hidden, row }, tree) = inputs.add_table(Origin::Query(self.add(query)), schema);
        let own = columns.split_off(columns.len() - exprs.len());
        let on = exprs.into_iter().zip(own).enumerate().map(|(number, (expr, own))| values.is_same(number, expr, own.expr)).reduce(types::and);
        Ok((Columns { supported: columns, unsupported, hidden, row }, tree, on.expect("it depends on something")))
    }

    /// A subquery for each of some values, which are the last columns of its result.
    fn for_values(&self, query: &ast::Query, body: &Body, values: &Values) -> Result<Query> {
        match body {
            Body::Select(clauses) if clauses.has_only_total() => self.only_row(query, body, clauses, values),
            Body::Select(clauses) => clauses.resolve(self, None, &Carried { outer: Some(values.clone()), ..Carried::default() }),
            Body::Set(operation) => operation.resolve(self, values.keys, &mut |side| self.for_values(side.query, &side.body, values)),
            Body::Recursion(recursion) => recursion.resolve(self, Some(values), &mut |side| self.for_values(side.query, &side.body, values)),
        }
    }

    /// What's asked about a subquery over the values of a list, if that's the same as a function of the list. See [`over_list`].
    fn function_of_list(&self, id: SubqueryId, clauses: &Clauses, look: &Look, asked: &Asked, scope: &mut dyn Scope) -> Result<Option<Expr>> {
        if clauses.is_grouped() {
            let of_clauses = clauses.aggregates();
            let Some(aggregates) = self.over_list(id, clauses, look, scope, |rows, around| rows.aggregates(&of_clauses, around))? else { return Ok(None) };
            let (columns, exists) = of_only_group(clauses, of_clauses, aggregates, !matches!(asked, Asked::Exists), scope)?;
            return only_row(asked, columns.into_iter().map(|column| column.expr).collect(), exists).map(Some);
        }
        self.over_list(id, clauses, look, scope, |rows, around| match asked {
            Asked::Value => rows.value(around),
            Asked::Exists => rows.exists(around),
            Asked::Any(values, op) => rows.any(around, values, *op),
        })
    }

    /// The columns of a subquery in `FROM` with the aggregates of a list from the tables before it, which are the scope. Also returns whether its only row passes `HAVING`.
    pub fn total_of_list(&self, query: &ast::Query, body: &Body, clauses: &Clauses, scope: &mut dyn Scope) -> Result<Option<(Vec<Output>, Option<Expr>)>> {
        let (look, of_clauses) = (self.look(query, body, scope)?, clauses.aggregates());
        let Some(aggregates) = self.over_list(id(query), clauses, &look, scope, |rows, around| rows.aggregates(&of_clauses, around))? else { return Ok(None) };
        of_only_group(clauses, of_clauses, aggregates, true, scope).map(Some)
    }

    /// Does something with the rows of a subquery if they are the values of a list. `None` if they aren't, or if it's not possible.
    fn over_list<T>(&self, id: SubqueryId, clauses: &Clauses, look: &Look, scope: &mut dyn Scope, find: impl FnOnce(&Rows, Around) -> Result<Option<T>>) -> Result<Option<T>> {
        let is_possible = !self.known.joins_lists && !self.has_columns && !look.outer.is_empty() && !look.outer.iter().any(|used| random::is_row(&used.name)) && over_list::is_possible(clauses);
        if !is_possible || self.state.borrow().not_over_list.contains(&id) {
            return Ok(None);
        }
        // That can add inputs, which stay there.
        look.outer.iter().try_for_each(|used| scope.column(&seen_from_outside(&used.name)).map(|_| ()))?;
        let so_far = self.so_far();
        let outer = Direct::new(scope, look);
        let around = Around { context: self, named: &clauses.named, outer: Some(&outer), level: None, filters: &[] };
        if let Ok(Some(rows)) = Rows::new(clauses, around) && let Ok(Some(found)) = find(&rows, around) {
            return Ok(Some(found));
        }
        self.only_so_far(so_far);
        self.state.borrow_mut().not_over_list.insert(id);
        Ok(None)
    }

    /// The same for one with aggregates but without groups. There's a row for all of the values.
    fn only_row(&self, query: &ast::Query, body: &Body, clauses: &Clauses, values: &Values) -> Result<Query> {
        // The values are those of a query around it then.
        let names = values.names.iter().map(|(name, value)| (seen_from_outside(name), value.clone())).collect();
        let values = Values { names, ..values.clone() };
        let (level, outer) = values.rows();
        let mut scope = NoColumns(Around { context: self, named: &clauses.named, outer: Some(&outer), level: Some(&level), filters: &[] });
        let look = &self.look(query, body, &mut scope)?;
        let (columns, exists) = Joining { context: self, level: &level, look, clauses, id: id(query) }.only_group(true, &mut scope)?;
        exists.into_iter().for_each(|exists| level.filter(exists));
        let carried = outer.keys().iter().map(|expr| Output { expr: expr.clone(), name: String::new() });
        Ok(Query::returning(level.plan(self), columns.into_iter().chain(carried).collect()))
    }

    /// Finds out what a subquery is like, without keeping anything else of it.
    fn look(&self, query: &ast::Query, body: &Body, scope: &mut dyn Scope) -> Result<Rc<Look>> {
        if let Some(look) = self.state.borrow().looks.get(&id(query)) {
            return Ok(look.clone());
        }
        let (mut outer, resolved) = self.names_used(scope, false, |recorder| body.resolve(self, Some(recorder)))?;
        if outer.iter().all(|used| random::is_row(&used.name)) {
            // As in the other engines, a subquery like `(SELECT random())` only runs once if there's nothing else that depends on the row.
            outer.clear();
        }
        let (names, types) = resolved.result().into_iter().unzip();
        let look = Look { outer, types, names, unnests: if unnest::is_in(query) { Unnests::Somewhere } else { Unnests::Never }, results: vec![] };
        let look = Rc::new(if let Body::Select(clauses) = body { look.with_results(clauses) } else { look });
        self.state.borrow_mut().looks.insert(id(query), look.clone());
        Ok(look)
    }

    /// Resolves a subquery or an expression just to see which names it uses. Everything that's made for it goes away again.
    fn names_used<T>(&self, scope: &mut dyn Scope, is_expression: bool, resolve: impl FnOnce(&Recorder) -> Result<T>) -> Result<(Vec<Used>, T)> {
        let so_far = self.so_far();
        let was_looking = std::mem::replace(&mut self.state.borrow_mut().is_looking, true);
        let recorder = Recorder { scope: RefCell::new(scope), used: RefCell::default(), part: Cell::new(Part::Tables), nested: Cell::new(0), is_expression };
        let resolved = resolve(&recorder);
        self.state.borrow_mut().is_looking = was_looking;
        self.only_so_far(so_far);
        Ok((recorder.used.into_inner(), resolved?))
    }

    /// How much there is right now, for [`Self::only_so_far`].
    pub fn so_far(&self) -> SoFar {
        let state = self.state.borrow();
        SoFar { queries: state.queries.len(), first: state.first.len() }
    }

    /// Forgets all queries that were made since then.
    pub fn only_so_far(&self, SoFar { queries, first }: SoFar) {
        let state = &mut *self.state.borrow_mut();
        state.queries.truncate(queries);
        state.first.truncate(first);
        state.named.retain(|_, number| *number < queries);
    }

    /// Forgets what subqueries are like, because something that they read has other types now.
    pub fn look_again(&self) {
        self.state.borrow_mut().looks.clear();
    }

    /// The names in an expression, also those that its subqueries use from the query that it's in.
    pub fn names_in(&self, expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Vec<ast::Expr>> {
        let named = scope.around().named;
        let (used, _) = self.names_used(scope, true, |recorder| expression(expr, &mut NoColumns(Around { context: self, named, outer: Some(recorder), level: None, filters: &[] })))?;
        Ok(used.into_iter().map(|used| used.name).collect())
    }

    pub fn is_looking(&self) -> bool {
        self.state.borrow().is_looking
    }

    /// Whether reading the same rows again is faster than storing them. These can be stored already.
    pub fn is_cheap(&self, origin: &Origin) -> bool {
        if let Origin::Table(number) = origin { !self.known.slow_tables.contains(number) } else { matches!(origin, Origin::Query(_) | Origin::Constants(_) | Origin::Progression(_) | Origin::LastRound(_)) }
    }

    pub fn schema_of(&self, query: usize) -> Schema {
        self.state.borrow().queries[query].schema()
    }

    /// A subquery that doesn't depend on the query around it. It has to run before the rest is compiled.
    fn constant(&self, query: &ast::Query, wanted: Wanted, ty: Type, scope: &mut dyn Scope) -> Result<Expr> {
        let id = id(query);
        let is_new = !self.is_looking() && self.state.borrow().first.iter().all(|first| first.subquery != id);
        if is_new {
            let resolved = Body::new(query, scope.around().named)?.resolve(self, None)?;
            let query = match wanted {
                Wanted::Value => Query { plan: resolved.plan.with_at_most(2), ..resolved },
                // Its columns don't matter.
                Wanted::Exists => {
                    let Plan::Project { input, .. } = resolved.plan.with_at_most(1) else { unreachable!("the front end picks columns at the end") };
                    Query::new(Plan::Project { input, columns: vec![Expr::constant(1, Type::Int32)] }, vec!["1".into()])
                }
            };
            let query = self.add(query);
            self.state.borrow_mut().first.push(First { query, subquery: id, wanted });
        }
        Ok(Expr::unknown(ty))
    }
}

impl Query {
    /// What's known about its result before it runs.
    pub fn schema(&self) -> Schema {
        Schema::unknown(self.result())
    }
}

/// Whether a value is known without running anything.
pub fn is_constant(expr: &Expr) -> bool {
    if let ExprKind::Composite(columns) = &expr.kind {
        return columns.iter().all(is_constant);
    }
    matches!(expr.kind, ExprKind::Constant(_) | ExprKind::Text(_) | ExprKind::Null | ExprKind::Unknown)
}
