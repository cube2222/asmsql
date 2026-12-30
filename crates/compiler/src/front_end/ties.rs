//! `FETCH FIRST 3 ROWS WITH TIES`: the first rows, and all others that come at the same place as the last one of them. That's a condition about the rank:
//!
//! ```text
//! SELECT name FROM t ORDER BY score DESC FETCH FIRST 3 ROWS WITH TIES
//! SELECT name FROM t QUALIFY rank() OVER (ORDER BY score DESC) <= 3 ORDER BY score DESC
//! ```
//!
//! If the rank is about something else than the rows of a table or groups, such as those of a `UNION`, that's a subquery. The same goes for `SELECT TOP 3 WITH TIES`.

use super::{expression::integer, statement::{parsed, parsed_expr}, unsupported};
use crate::Result;
use sqlparser::{
    ast::{self, Expr, Ident, LimitClause, OrderByKind, SelectItem, SetExpr, TableFactor},
    tokenizer::Location,
};

/// How many rows it's about, if it keeps ties.
fn taken(query: &mut ast::Query) -> Option<Expr> {
    if let Some(fetch) = query.fetch.take_if(|fetch| fetch.with_ties && !fetch.percent) {
        return Some(fetch.quantity.unwrap_or_else(|| parsed_expr("1")));
    }
    let SetExpr::Select(select) = &mut *query.body else { return None };
    let top = select.top.take_if(|top| top.with_ties && !top.percent && top.quantity.is_some())?;
    Some(match top.quantity.expect("that's a condition") {
        ast::TopQuantity::Expr(rows) => rows,
        ast::TopQuantity::Constant(rows) => parsed_expr(&rows.to_string()),
    })
}

/// What an item of the `SELECT` is called.
fn name_of(item: &SelectItem) -> Option<&Ident> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(alias),
        SelectItem::UnnamedExpr(Expr::Identifier(name)) => Some(name),
        SelectItem::UnnamedExpr(Expr::CompoundIdentifier(names)) => names.last(),
        _ => None,
    }
}

/// The first `SELECT` of a query, which has the names of its columns.
fn first_select(body: &SetExpr) -> Option<&ast::Select> {
    match body {
        SetExpr::Select(select) => Some(select),
        SetExpr::Query(query) => first_select(&query.body),
        SetExpr::SetOperation { left, .. } => first_select(left),
        _ => None,
    }
}

/// What a key of the order stands for, if that's an item of the `SELECT`.
fn item_of(key: &Expr, select: &ast::Select, written: &str) -> Result<Option<Expr>> {
    Ok(match (key, integer(key)) {
        (_, Some(number)) => match usize::try_from(number - 1).ok().and_then(|number| select.projection.get(number)) {
            Some(SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) => Some(expr.clone()),
            _ => return unsupported(format!("`{written}` with `ORDER BY {number}`, because it isn't clear which column that is")),
        },
        (Expr::Identifier(name), None) => select.projection.iter().find_map(|item| match item {
            SelectItem::ExprWithAlias { expr, alias } if alias.value.eq_ignore_ascii_case(&name.value) => Some(expr.clone()),
            _ => None,
        }),
        _ => None,
    })
}

/// Makes a subquery of everything that comes before the order.
fn put_around(query: &mut ast::Query, place: Location) {
    let mut around = parsed("SELECT * FROM (SELECT 1)");
    std::mem::swap(&mut around.body, &mut query.body);
    let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
    select.select_token.0.span.start = place;
    let TableFactor::Derived { subquery, .. } = &mut select.from[0].relation else { unreachable!("it's a subquery") };
    *subquery = around;
}

/// Turns it into a condition about the rank. `new_place` returns a place that nothing else has.
pub fn as_condition(query: &mut ast::Query, new_place: &mut dyn FnMut() -> Location) -> Result<()> {
    let written = query.fetch.as_ref().map_or("TOP ... WITH TIES".to_string(), |fetch| fetch.to_string());
    let Some(rows) = taken(query) else { return Ok(()) };
    let Some(OrderByKind::Expressions(keys)) = query.order_by.as_ref().map(|order| &order.kind) else {
        return unsupported(format!("`{written}` without an `ORDER BY` that says which rows are the same"));
    };
    let mut keys = keys.clone();
    if !matches!(&query.limit_clause, None | Some(LimitClause::LimitOffset { limit: None, .. })) {
        return unsupported(format!("`{written}` with a `LIMIT`"));
    }
    let is_simple = matches!(&*query.body, SetExpr::Select(select) if select.distinct.is_none());
    if is_simple {
        let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
        // A window doesn't know the names and numbers of the items.
        for key in &mut keys {
            if let Some(item) = item_of(&key.expr, select, &written)? {
                key.expr = item;
            }
        }
        if select.qualify.is_some() {
            // The other condition comes first, so the rank is about what's left after it. That's a subquery, which also returns the keys.
            let names: Vec<Ident> = (0..keys.len()).map(|number| Ident::with_quote('"', format!("key {number} of the order"))).collect();
            for (key, name) in keys.iter_mut().zip(&names) {
                let expr = std::mem::replace(&mut key.expr, Expr::Identifier(name.clone()));
                select.projection.push(SelectItem::ExprWithAlias { expr, alias: name.clone() });
            }
            put_around(query, new_place());
            let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
            let exclude = ast::ExcludeSelectItem::Multiple(names.into_iter().map(|name| vec![name].into()).collect());
            select.projection = vec![SelectItem::Wildcard(ast::WildcardAdditionalOptions { opt_exclude: Some(exclude), ..Default::default() })];
            query.order_by.as_mut().expect("there are keys").kind = OrderByKind::Expressions(keys.clone());
        }
    } else {
        let select = first_select(&query.body);
        for key in &mut keys {
            if let Some(number) = integer(&key.expr) {
                let name = usize::try_from(number - 1).ok().and_then(|number| name_of(select?.projection.get(number)?));
                let Some(name) = name else { return unsupported(format!("`{written}` with `ORDER BY {number}`, because that column has no name")) };
                key.expr = Expr::Identifier(name.clone());
            }
        }
        put_around(query, new_place());
        query.order_by.as_mut().expect("there are keys").kind = OrderByKind::Expressions(keys.clone());
    }
    let SetExpr::Select(select) = &mut *query.body else { unreachable!("it's a `SELECT`") };
    let mut condition = parsed_expr("rank() OVER (ORDER BY 1) <= (1)");
    let Expr::BinaryOp { left, right, .. } = &mut condition else { unreachable!("it's a comparison") };
    let Expr::Function(ast::Function { over: Some(ast::WindowType::WindowSpec(window)), .. }) = &mut **left else { unreachable!("it's a window function") };
    window.order_by = keys;
    let offset = if let Some(LimitClause::LimitOffset { offset: Some(offset), .. }) = &query.limit_clause { Some(offset.value.clone()) } else { None };
    // Rows that are skipped have a rank as well.
    **right = match offset {
        Some(offset) => Expr::BinaryOp { left: Box::new(Expr::Nested(Box::new(rows))), op: ast::BinaryOperator::Plus, right: Box::new(Expr::Nested(Box::new(offset))) },
        None => Expr::Nested(Box::new(rows)),
    };
    select.qualify = Some(condition);
    Ok(())
}
