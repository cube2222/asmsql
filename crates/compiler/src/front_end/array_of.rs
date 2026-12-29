//! `ARRAY(SELECT x FROM t ORDER BY y)`: a list with all values of a subquery, in its order. It becomes an aggregate, which takes the place of the value for most subqueries:
//!
//! ```text
//! coalesce((SELECT array_agg(x ORDER BY y) FROM t), [])
//! ```
//!
//! With groups, a `LIMIT` and so on, it's about all rows of the subquery. What they're sorted by comes along:
//!
//! ```text
//! coalesce((SELECT array_agg(x ORDER BY y) FROM (SELECT x, y FROM t ORDER BY y LIMIT 5)), [])
//! ```

use super::{kept_order::{meant, name_of_key}, outside::FindAggregates, statement::{parsed, tokenized, with_syntax}, unnest, walk::walk};
use sqlparser::{
    ast::{self, Expr, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArguments, GroupByExpr, Ident, LimitClause, OrderByExpr, OrderByKind, SelectItem, SetExpr, TableFactor, Visitor},
    tokenizer::Location,
};
use std::ops::ControlFlow;

/// The name of the column within the subquery, which nobody else has by chance.
const VALUE: &str = "a value of the list";

/// The subquery of such a list.
fn subquery_of(expr: &Expr) -> Option<&ast::Query> {
    match expr {
        Expr::Function(ast::Function { name, args: FunctionArguments::Subquery(query), over: None, filter: None, .. }) if name.to_string().eq_ignore_ascii_case("array") => Some(query),
        _ => None,
    }
}

/// Gives the columns of a query the names that they would have if nothing had changed.
pub fn keep_names(select: &mut ast::Select) {
    struct Find;
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if subquery_of(expr).is_some() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    for item in &mut select.projection {
        if let SelectItem::UnnamedExpr(expr) = item && walk(expr, &mut Find).is_break() {
            *item = SelectItem::ExprWithAlias { alias: Ident::with_quote('"', expr.to_string()), expr: expr.clone() };
        }
    }
}

/// Replaces such a list. The queries in it only consist of `SELECT` by now, and new ones get the place of `next`, which nothing else has. If there's something that isn't possible, it
/// stays as it is, and is an error later.
pub fn as_aggregate(expr: &mut Expr, next: &mut dyn FnMut() -> Location) {
    if let Some(new) = subquery_of(expr).and_then(|query| aggregate(query.clone(), next)) {
        *expr = with_argument("coalesce(1, [])", Expr::Subquery(Box::new(new)));
    }
}

/// A key of `ORDER BY`, and whether that's the value itself.
struct Key {
    by: OrderByExpr,
    is_value: bool,
}

fn aggregate(mut query: ast::Query, next: &mut dyn FnMut() -> Location) -> Option<ast::Query> {
    let SetExpr::Select(select) = &mut *query.body else { return None };
    let [item] = &mut select.projection[..] else { return None };
    let value = match item {
        SelectItem::UnnamedExpr(value) | SelectItem::ExprWithAlias { expr: value, .. } => value.clone(),
        // It's an error later if there are several columns.
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => only_expr(&format!("COLUMNS({item})"))?,
        _ => return None,
    };
    let is_star = matches!(item, SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..));
    let is_value = |key: &Expr| meant(key, std::slice::from_ref(item)).is_none_or(|key| key == value);
    let keys: Vec<Key> = match query.order_by.as_ref().map(|order| &order.kind) {
        None => vec![],
        Some(OrderByKind::All(options)) => vec![Key { by: OrderByExpr { expr: value.clone(), options: options.clone(), with_fill: None }, is_value: true }],
        Some(OrderByKind::Expressions(keys)) => {
            let key = |by: &OrderByExpr| {
                let is_value = is_value(&by.expr);
                let expr = if is_value { value.clone() } else { by.expr.clone() };
                Key { by: OrderByExpr { expr, ..by.clone() }, is_value }
            };
            keys.iter().map(key).collect()
        }
    };
    let is_limited = query.fetch.is_some() || query.limit_clause.as_ref().is_some_and(|clause| !matches!(clause, LimitClause::LimitOffset { limit: None, offset: None, limit_by } if limit_by.is_empty()));
    let is_grouped = !matches!(&select.group_by, GroupByExpr::Expressions(keys, others) if keys.is_empty() && others.is_empty()) || select.having.is_some() || select.qualify.is_some();
    if !is_limited && !is_grouped && select.distinct.is_none() && !needs_own_rows(&value) && !keys.iter().any(|key| needs_own_rows(&key.by.expr)) {
        query.order_by = None;
        select.projection = vec![SelectItem::UnnamedExpr(list_of(value, keys.into_iter().map(|key| key.by).collect()))];
        return Some(query);
    }
    // The values of the rows are the columns of another query.
    let of_keys: Vec<Expr> = keys.iter().filter(|key| !key.is_value).map(|key| key.by.expr.clone()).collect();
    if select.distinct.is_some() && !of_keys.is_empty() {
        return None;
    }
    if !is_star {
        select.projection = vec![SelectItem::ExprWithAlias { expr: value, alias: Ident::with_quote('"', VALUE) }];
    }
    select.projection.extend(of_keys.into_iter().enumerate().map(|(number, expr)| SelectItem::ExprWithAlias { expr, alias: name_of_key(number) }));
    let value = if is_star { only_expr("COLUMNS(*)")? } else { Expr::Identifier(Ident::with_quote('"', VALUE)) };
    // Its own order is still there for the `LIMIT`.
    let by_value = |key: Key, number: &mut usize| {
        let expr = if key.is_value { value.clone() } else {
            *number += 1;
            Expr::Identifier(name_of_key(*number - 1))
        };
        OrderByExpr { expr, ..key.by }
    };
    let mut number = 0;
    let keys = keys.into_iter().map(|key| by_value(key, &mut number)).collect();
    let mut all = *parsed("SELECT 1 FROM (SELECT 1) AS \"the rows of the list\"");
    let SetExpr::Select(outer) = &mut *all.body else { unreachable!("it's a `SELECT`") };
    outer.select_token.0.span.start = next();
    outer.projection = vec![SelectItem::UnnamedExpr(list_of(value, keys))];
    let TableFactor::Derived { subquery, .. } = &mut outer.from[0].relation else { unreachable!("it's a subquery") };
    **subquery = query;
    Some(all)
}

/// Whether it's about something else than a single row: groups, windows, or the values of a list.
fn needs_own_rows(expr: &Expr) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            let is_window = matches!(expr, Expr::Function(function) if function.over.is_some());
            if is_window || unnest::is_unnest(expr) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    let mut aggregates = FindAggregates::default();
    _ = walk(expr, &mut aggregates);
    !aggregates.found.is_empty() || walk(expr, &mut Find).is_break()
}

fn list_of(value: Expr, keys: Vec<OrderByExpr>) -> Expr {
    let mut list = with_argument("array_agg(1)", value);
    if let Expr::Function(ast::Function { args: FunctionArguments::List(list), .. }) = &mut list && !keys.is_empty() {
        list.clauses = vec![FunctionArgumentClause::OrderBy(keys)];
    }
    list
}

/// This call with another first argument.
fn with_argument(sql: &str, argument: Expr) -> Expr {
    let mut call = only_expr(sql).expect("it's valid");
    let Expr::Function(ast::Function { args: FunctionArguments::List(list), .. }) = &mut call else { unreachable!("it's a function") };
    list.args[0] = FunctionArg::Unnamed(FunctionArgExpr::Expr(argument));
    call
}

fn only_expr(sql: &str) -> Option<Expr> {
    let SetExpr::Select(mut select) = *tokenized(&format!("SELECT {sql}")).and_then(with_syntax).ok()?.body else { return None };
    if let Some(SelectItem::UnnamedExpr(expr)) = select.projection.pop() { Some(expr) } else { None }
}
