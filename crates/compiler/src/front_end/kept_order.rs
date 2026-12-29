//! If a subquery in `FROM` is sorted, `array_agg`, `string_agg`, `first` and others get its rows in that order, as in PostgreSQL and DuckDB:
//!
//! ```text
//! SELECT array_agg(x) FROM (SELECT x FROM t ORDER BY y) AS q
//! SELECT array_agg(x ORDER BY key) FROM (SELECT x, y AS key FROM t ORDER BY y) AS q
//! ```
//!
//! So the rows themselves don't have to be sorted, and it also works if the subquery is about the rows of another query. The key has a name that nobody else uses, and `*` doesn't have it.
//! That's for the simple case, where one is right around the other. Otherwise, the [optimizer](crate::Planner) keeps the sorted rows.

use super::{best_rows::Which, expression::is_joined, outside::without_marks, walk::walk_mut};
use sqlparser::ast::{self, Expr, FunctionArgumentClause, FunctionArguments, GroupByExpr, Ident, OrderByExpr, OrderByKind, SelectItem, SetExpr, TableFactor, TableWithJoins, VisitorMut};
use std::ops::ControlFlow;

/// How the names of the keys start.
pub const KEY: &str = "what the rows are sorted by";

/// The name of the key with this number.
pub fn name_of_key(number: usize) -> Ident {
    Ident::with_quote('"', format!("{KEY} {number}"))
}

/// What a key in `ORDER BY` stands for, which can be the number or the alias of an item. `None` if nobody knows, because the number is about a `*`.
pub fn meant(key: &Expr, items: &[SelectItem]) -> Option<Expr> {
    let value = |item: &SelectItem| if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item { Some(expr.clone()) } else { None };
    let is_called = |item: &&SelectItem, name: &Ident| matches!(item, SelectItem::ExprWithAlias { alias, .. } if alias.value.eq_ignore_ascii_case(&name.value));
    match key {
        Expr::Value(number) => {
            let number = number.to_string().parse::<usize>().ok()?.checked_sub(1)?;
            items.get(..=number)?.iter().map(value).collect::<Option<Vec<_>>>()?.pop()
        }
        Expr::Identifier(name) if let Some(item) = items.iter().rfind(|item| is_called(item, name)) => value(item),
        key => Some(key.clone()),
    }
}

/// Gives the order of the only table of a query to its aggregates, if that's a sorted subquery.
pub fn give_to_aggregates(query: &mut ast::Query) {
    let SetExpr::Select(select) = &mut *query.body else { return };
    let ast::Select { projection, from, having, qualify, .. } = &mut **select;
    let [TableWithJoins { relation: TableFactor::Derived { subquery, sample: None, .. }, joins }] = &mut from[..] else { return };
    let Some(keys) = keys_of(subquery).filter(|_| joins.is_empty()) else { return };
    let by = keys.iter().enumerate().map(|(number, key)| OrderByExpr { expr: Expr::Identifier(name_of_key(number)), ..key.clone() }).collect();
    let mut give = Give { by, depth: 0, was_needed: false };
    let mut is_needed = false;
    for item in projection {
        let name = without_marks(item.to_string());
        _ = walk_mut(item, &mut give);
        if std::mem::take(&mut give.was_needed) {
            is_needed = true;
            // It's still called as it was written.
            if let SelectItem::UnnamedExpr(expr) = item {
                *item = SelectItem::ExprWithAlias { expr: expr.clone(), alias: Ident::with_quote('"', name) };
            }
        }
    }
    for condition in having.iter_mut().chain(qualify) {
        _ = walk_mut(condition, &mut give);
    }
    if let Some(order_by) = &mut query.order_by {
        _ = walk_mut(order_by, &mut give);
    }
    if is_needed || give.was_needed {
        let SetExpr::Select(sorted) = &mut *subquery.body else { unreachable!("it has keys") };
        sorted.projection.extend(keys.into_iter().enumerate().map(|(number, key)| SelectItem::ExprWithAlias { expr: key.expr, alias: name_of_key(number) }));
    }
}

/// What a query is sorted by, if that can be columns as well.
fn keys_of(query: &ast::Query) -> Option<Vec<OrderByExpr>> {
    let SetExpr::Select(select) = &*query.body else { return None };
    let OrderByKind::Expressions(keys) = &query.order_by.as_ref()?.kind else { return None };
    if select.distinct.is_some() || matches!(select.group_by, GroupByExpr::All(_)) {
        return None;
    }
    keys.iter().map(|key| Some(OrderByExpr { expr: meant(&key.expr, &select.projection)?, ..key.clone() })).collect()
}

struct Give {
    by: Vec<OrderByExpr>,
    /// How many subqueries are around the current place.
    depth: usize,
    was_needed: bool,
}

impl VisitorMut for Give {
    type Break = ();

    fn pre_visit_query(&mut self, _: &mut ast::Query) -> ControlFlow<()> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut ast::Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        let Expr::Function(function) = expr else { return ControlFlow::Continue(()) };
        let name = function.name.to_string().to_lowercase();
        let goes_by_order = is_joined(&name) || matches!(Which::of(&name), Some(Which::First | Which::Last | Which::FirstPresent));
        if let FunctionArguments::List(list) = &mut function.args
            && self.depth == 0
            && goes_by_order
            && function.over.is_none()
            && function.within_group.is_empty()
            && list.duplicate_treatment.is_none()
            && !list.clauses.iter().any(|clause| matches!(clause, FunctionArgumentClause::OrderBy(_)))
        {
            list.clauses.push(FunctionArgumentClause::OrderBy(self.by.clone()));
            self.was_needed = true;
        }
        ControlFlow::Continue(())
    }
}
