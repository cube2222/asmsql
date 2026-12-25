//! Window functions. They run after `WHERE`, groups and `HAVING`, and each of them adds a column to the rows. Everything that comes later
//! finds it there: `QUALIFY`, `DISTINCT`, `ORDER BY` and `LIMIT`.
//!
//! An aggregate over whole partitions is a grouping that's joined with its own rows, where null is the same as null:
//!
//! ```text
//! SELECT x, sum(x) OVER (PARTITION BY p) FROM t
//!
//! t ─┬───────────────────────────────────────→ joined by p → x, sum
//!    └→ SELECT p, sum(x) FROM t GROUP BY p ──┘
//! ```

use super::{
    Clauses,
    expression::{Scope, aggregate_value, aggregates, expression, is_aggregate},
    level::Level,
    unsupported,
    walk::{walk, walk_mut},
};
use crate::{Aggregate, Error, Expr, Result};
use sqlparser::ast::{self, NamedWindowExpr, SetExpr, Visit, Visitor, VisitorMut, WindowFrameBound, WindowSpec, WindowType};
use std::ops::ControlFlow;

// ---- Names from `WINDOW` ----

/// Puts what the names from `WINDOW` stand for in their place, also in all subqueries.
pub fn without_names(query: &mut ast::Query) -> Result<()> {
    struct EachQuery(Result<()>);
    impl VisitorMut for EachQuery {
        type Break = ();

        fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<()> {
            self.0 = replace_names(query);
            if self.0.is_err() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    let mut each = EachQuery(Ok(()));
    _ = walk_mut(query, &mut each);
    each.0
}

/// The same for a single query without its subqueries.
fn replace_names(query: &mut ast::Query) -> Result<()> {
    let SetExpr::Select(select) = &mut *query.body else { return Ok(()) };
    let mut names = Names::default();
    for ast::NamedWindowDefinition(name, window) in std::mem::take(&mut select.named_window) {
        let NamedWindowExpr::WindowSpec(window) = window else { return unsupported(format!("`WINDOW {name} AS {window}`")) };
        let window = names.resolved(window)?;
        if names.find(&name).is_ok() {
            return unsupported(format!("two windows with the name `{name}`"));
        }
        names.known.push((name, window));
    }
    _ = walk_mut(&mut select.projection, &mut names);
    _ = walk_mut(&mut select.qualify, &mut names);
    _ = walk_mut(&mut query.order_by, &mut names);
    names.error.map_or(Ok(()), Err)
}

#[derive(Default)]
struct Names {
    known: Vec<(ast::Ident, WindowSpec)>,
    /// How many subqueries it's in.
    subqueries: usize,
    /// The first one.
    error: Option<Error>,
}

impl Names {
    fn find(&self, name: &ast::Ident) -> Result<&WindowSpec> {
        let found = self.known.iter().find(|(other, _)| other.value.eq_ignore_ascii_case(&name.value));
        found.map(|(_, window)| window).ok_or_else(|| Error::UnknownWindow(name.value.clone()))
    }

    /// A window that may start with the name of another one. As in PostgreSQL, it can only add an order and a frame, if that one has none.
    fn resolved(&self, window: WindowSpec) -> Result<WindowSpec> {
        let Some(name) = &window.window_name else { return Ok(window) };
        let WindowSpec { partition_by, order_by, window_frame, .. } = self.find(name)?.clone();
        if !window.partition_by.is_empty() || window_frame.is_some() || !order_by.is_empty() && !window.order_by.is_empty() {
            return unsupported(format!("`({window})`, because `{name}` can only be followed by what it doesn't have itself"));
        }
        let order_by = if order_by.is_empty() { window.order_by } else { order_by };
        Ok(WindowSpec { window_name: None, partition_by, order_by, window_frame: window.window_frame })
    }
}

impl VisitorMut for Names {
    type Break = ();

    fn pre_visit_query(&mut self, _: &mut ast::Query) -> ControlFlow<()> {
        self.subqueries += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut ast::Query) -> ControlFlow<()> {
        self.subqueries -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
        if let ast::Expr::Function(ast::Function { over: Some(over), .. }) = expr
            && self.subqueries == 0
        {
            let window = match over {
                WindowType::NamedWindow(name) => self.find(name).cloned(),
                WindowType::WindowSpec(window) => self.resolved(window.clone()),
            };
            match window {
                Ok(window) => *over = WindowType::WindowSpec(window),
                Err(error) => {
                    self.error.get_or_insert(error);
                    return ControlFlow::Break(());
                }
            }
        }
        ControlFlow::Continue(())
    }
}

// ---- Finding them ----

/// The value of a window function, which is a column of the rows by now.
pub fn value(expr: &ast::Expr, scope: &dyn Scope) -> Result<Expr> {
    let known = scope.around().level.and_then(|level| level.known(expr));
    known.map_or_else(|| unsupported(format!("`{expr}` here, because window functions can only be in `SELECT`, `QUALIFY` and `ORDER BY`, and not within each other")), Ok)
}

/// The window functions of a query, each of them once, but not those in its subqueries.
#[derive(Default)]
pub struct FindWindows {
    /// How many subqueries and other window functions it's in.
    within: usize,
    pub found: Vec<ast::Expr>,
}

fn is_window(expr: &ast::Expr) -> bool {
    matches!(expr, ast::Expr::Function(ast::Function { over: Some(_), .. }))
}

impl Visitor for FindWindows {
    type Break = ();

    fn pre_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
        self.within += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &ast::Query) -> ControlFlow<()> {
        self.within -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
        if is_window(expr) {
            if self.within == 0 && !self.found.contains(expr) {
                self.found.push(expr.clone());
            }
            self.within += 1;
        }
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
        self.within -= is_window(expr) as usize;
        ControlFlow::Continue(())
    }
}

pub fn has_window(part: &impl Visit) -> bool {
    let mut windows = FindWindows::default();
    _ = walk(part, &mut windows);
    !windows.found.is_empty()
}

// ---- Adding them to the rows ----

/// A window function whose expressions are resolved.
struct Call {
    /// What it's called in the query.
    expr: ast::Expr,
    /// Each key once. The order makes no difference.
    partition: Vec<Expr>,
    /// Most aggregates are a single one, but a median can be between two values.
    aggregates: Vec<Aggregate>,
}

impl Clauses<'_> {
    /// Adds the values of all window functions to the rows. Those that have to be the same as in the rows of an outer query are `own`, and
    /// belong to every partition.
    pub(super) fn add_windows(&self, scope: &mut dyn Scope, level: &Level, own: &[Expr]) -> Result<()> {
        let windows = self.windows();
        if windows.is_empty() {
            // Then it's most likely a mistake.
            return self.select.qualify.as_ref().map_or(Ok(()), |qualify| unsupported(format!("`QUALIFY {qualify}` without any window function")));
        }
        let calls = windows.into_iter().map(|expr| Call::new(expr, scope, own)).collect::<Result<Vec<Call>>>()?;
        let context = scope.around().context;
        let mut left = calls;
        while let Some(first) = left.first() {
            let partition = first.partition.clone();
            let is_same = |call: &mut Call| call.partition.len() == partition.len() && call.partition.iter().all(|key| partition.contains(key));
            let calls: Vec<Call> = left.extract_if(.., is_same).collect();
            let mut aggregates: Vec<Aggregate> = vec![];
            for aggregate in calls.iter().flat_map(|call| &call.aggregates) {
                if !aggregates.contains(aggregate) {
                    aggregates.push(aggregate.clone());
                }
            }
            let columns = level.join_groups(context, &partition, &aggregates);
            for Call { expr, aggregates: own, .. } in calls {
                let columns = own.iter().map(|aggregate| columns[aggregates.iter().position(|other| other == aggregate).expect("it was added")].clone());
                level.remember(&expr, &aggregate_value(&own, columns));
            }
        }
        Ok(())
    }

    fn windows(&self) -> Vec<ast::Expr> {
        let mut windows = FindWindows::default();
        _ = walk(&self.select.projection, &mut windows);
        _ = walk(&self.select.qualify, &mut windows);
        _ = self.order_by.map(|keys| walk(keys, &mut windows));
        windows.found
    }

    /// Whether some of what it returns depends on other rows, although it has no groups.
    pub(super) fn has_windows(&self) -> bool {
        self.select.qualify.is_some() || !self.windows().is_empty()
    }
}

impl Call {
    fn new(expr: ast::Expr, scope: &mut dyn Scope, own: &[Expr]) -> Result<Call> {
        let ast::Expr::Function(function) = &expr else { unreachable!("it's a window function") };
        let Some(WindowType::WindowSpec(window)) = &function.over else { unreachable!("names were replaced") };
        if !is_aggregate_name(function) || !is_whole_partition(window) {
            return unsupported(&expr);
        }
        let mut partition = own.to_vec();
        for key in &window.partition_by {
            let key = expression(key, scope)?;
            // One that's the same for all rows makes no difference.
            if !key.columns().is_empty() && !partition.contains(&key) {
                partition.push(key);
            }
        }
        let aggregate = ast::Function { over: None, ..function.clone() };
        let aggregates = aggregates(&ast::Expr::Function(aggregate.clone()), &aggregate, scope)?;
        Ok(Call { partition, aggregates, expr })
    }
}

fn is_aggregate_name(function: &ast::Function) -> bool {
    is_aggregate(&ast::Function { over: None, ..function.clone() })
}

/// Whether all rows of a partition have the same frame.
fn is_whole_partition(window: &WindowSpec) -> bool {
    match &window.window_frame {
        None => window.order_by.is_empty(),
        Some(frame) => matches!((&frame.start_bound, &frame.end_bound), (WindowFrameBound::Preceding(None), Some(WindowFrameBound::Following(None)))),
    }
}
