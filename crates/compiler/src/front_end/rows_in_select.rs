//! Functions in `SELECT` that make several rows, as in PostgreSQL. They become [`unnest`](super::unnest) of a list:
//!
//! ```text
//! SELECT generate_series(min(day), max(day), INTERVAL '1 month')::DATE FROM t      →  SELECT unnest(generate_series(...))::DATE FROM t
//! SELECT regexp_split_to_table(s, ',') FROM t                                      →  SELECT unnest(regexp_split_to_array(s, ',')) FROM t
//! ```
//!
//! In DuckDB and DataFusion, `generate_series` is a list in `SELECT`. So it stays one as an argument of a function, unless that function is about numbers, dates or texts. `range` always is
//! a list, because PostgreSQL doesn't have it.

use super::walk::walk_mut;
use sqlparser::ast::{self, BinaryOperator, DataType, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, OrderByKind, SelectItem, VisitorMut};
use std::ops::ControlFlow;

/// Functions that make a row for each value of what another one returns as a list.
const AS_LISTS: [(&str, &str); 2] = [("regexp_split_to_table", "regexp_split_to_array"), ("string_to_table", "string_to_array")];

/// Functions of a single value, in which a list makes no sense.
const OF_ONE_VALUE: [&str; 38] = [
    "date_trunc", "date_part", "date_add", "date", "to_char", "to_date", "to_timestamp", "strftime", "year", "quarter", "month", "week", "day", "hour", "minute", "second", "dayname", "monthname",
    "last_day", "make_date", "chr", "abs", "mod", "sqrt", "power", "floor", "ceil", "round", "sin", "cos", "lpad", "rpad", "md5", "format", "to_days", "to_hours", "make_interval", "epoch",
];

/// The function that returns the same values as a list.
pub fn list_of(name: &str) -> Option<&'static str> {
    AS_LISTS.iter().find(|(other, _)| name.eq_ignore_ascii_case(other)).map(|(_, list)| *list)
}

/// Changes the items of a query, and the keys that it's sorted by.
pub fn as_unnest(query: &mut ast::Query) {
    let ast::SetExpr::Select(select) = &mut *query.body else { return };
    for item in &mut select.projection {
        if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item {
            let before = expr.clone();
            in_expr(expr);
            if *expr != before && let SelectItem::UnnamedExpr(expr) = item {
                // The column is still called as it was written.
                *item = SelectItem::ExprWithAlias { expr: expr.clone(), alias: Ident::with_quote('"', before.to_string()) };
            }
        }
    }
    if let Some(ast::OrderBy { kind: OrderByKind::Expressions(keys), .. }) = &mut query.order_by {
        keys.iter_mut().for_each(|key| in_expr(&mut key.expr));
    }
}

fn in_expr(expr: &mut Expr) {
    let mut change = AsUnnest { rows: vec![], queries: 0 };
    change.has_rows(expr);
    _ = walk_mut(expr, &mut change);
}

struct AsUnnest {
    /// Where the calls are whose values become rows.
    rows: Vec<*const Expr>,
    /// How many subqueries it's in, which have been changed on their own.
    queries: usize,
}

fn is_series(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(function) if function.over.is_none() && function.name.to_string().eq_ignore_ascii_case("generate_series"))
}

impl AsUnnest {
    /// If this is a series, it's one of rows.
    fn has_rows(&mut self, expr: &Expr) {
        match expr {
            Expr::Nested(inner) => self.has_rows(inner),
            _ if is_series(expr) => self.rows.push(expr),
            _ => {}
        }
    }
}

impl VisitorMut for AsUnnest {
    type Break = ();

    fn pre_visit_query(&mut self, _: &mut ast::Query) -> ControlFlow<()> {
        self.queries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut ast::Query) -> ControlFlow<()> {
        self.queries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        use BinaryOperator::*;
        match expr {
            Expr::BinaryOp { left, op: Plus | Minus | Multiply | Divide | Modulo, right } => [left, right].into_iter().for_each(|side| self.has_rows(side)),
            // Lists can be put together like this as well.
            Expr::BinaryOp { left, op: StringConcat, right } if ![&**left, &**right].iter().any(|side| matches!(side, Expr::Array(_))) => {
                [left, right].into_iter().for_each(|side| self.has_rows(side));
            }
            Expr::Cast { expr, data_type, .. } if !matches!(data_type, DataType::Array(_)) => self.has_rows(expr),
            Expr::UnaryOp { expr, .. } | Expr::Extract { expr, .. } | Expr::AtTimeZone { timestamp: expr, .. } => self.has_rows(expr),
            Expr::Interval(interval) => self.has_rows(&interval.value),
            Expr::Function(Function { name, args: FunctionArguments::List(list), .. }) if OF_ONE_VALUE.iter().any(|other| name.to_string().eq_ignore_ascii_case(other)) => {
                for argument in &list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) = argument {
                        self.has_rows(argument);
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        if self.queries > 0 {
            return ControlFlow::Continue(());
        }
        let place: *const Expr = expr;
        let Expr::Function(function) = expr else { return ControlFlow::Continue(()) };
        let list = list_of(&function.name.to_string()).filter(|_| function.over.is_none());
        if let Some(list) = list {
            function.name = vec![Ident::new(list)].into();
        }
        if list.is_some() || self.rows.contains(&place) {
            let mut call = function.clone();
            call.name = vec![Ident::new("unnest")].into();
            if let FunctionArguments::List(list) = &mut call.args {
                list.args = vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(expr.clone()))];
            }
            *expr = Expr::Function(call);
        }
        ControlFlow::Continue(())
    }
}
