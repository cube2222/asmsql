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
//!
//! For everything else, the rows are sorted by the partition and the order, and all functions that need the same one are calculated together,
//! see [`Plan::Window`](crate::Plan::Window). If there are others, they come after that. Each time, the rows are stored in between.

use super::{
    Clauses,
    expression::{Scope, aggregate_value, aggregates, alternatives, expression, is_aggregate, unnamed_arguments},
    level::Level,
    sort_key,
    subqueries::Context,
    types, unsupported,
    walk::{walk, walk_mut},
};
use crate::{Aggregate, Error, Expr, Frame, FrameEnd, FrameUnits, Result, SortKey, Type, WindowFunction, WindowPlace, WindowValue};
use sqlparser::ast::{
    self, FunctionArgumentClause, FunctionArgumentList, FunctionArguments, NamedWindowExpr, NullTreatment, SetExpr, Visit, Visitor, VisitorMut, WindowFrameBound, WindowFrameUnits,
    WindowSpec, WindowType,
};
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
    /// Each key once. The order of these makes no difference.
    partition: Vec<Expr>,
    /// Without keys that are the same for all rows of a partition.
    order: Vec<SortKey>,
    of: Of,
}

enum Of {
    /// Most aggregates are a single one, but a median can be between two values.
    Aggregates(Vec<Aggregate>, Frame),
    /// Everything that isn't an aggregate.
    Function(WindowValue),
}

/// What the rows are sorted by for some functions.
struct Sort {
    partition: Vec<Expr>,
    order: Vec<SortKey>,
    calls: Vec<Call>,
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
        let (whole, others): (Vec<Call>, Vec<Call>) = calls.into_iter().partition(Call::is_whole);
        let mut sorts = Sort::for_all(others);
        // If the rows are sorted by the same partition anyway, that's faster than grouping them.
        let mut groups: Vec<Call> = vec![];
        for call in whole {
            let sort = sorts.iter_mut().find(|sort| !call.needs_groups() && are_same(&sort.partition, &call.partition));
            sort.map_or(&mut groups, |sort| &mut sort.calls).push(call);
        }
        // Everything reads the rows once more. If they have to be stored for that, it's better if that's the result of the last sort.
        if level.is_cheap(context) {
            add_groups(level, context, groups);
            sorts.into_iter().for_each(|sort| sort.add(level, context));
        } else {
            sorts.into_iter().for_each(|sort| sort.add(level, context));
            add_groups(level, context, groups);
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

/// Whether both have the same keys, in any order.
fn are_same(a: &[Expr], b: &[Expr]) -> bool {
    a.len() == b.len() && a.iter().all(|key| b.contains(key))
}

/// Joins the rows with the aggregates of their partitions.
fn add_groups(level: &Level, context: &Context, mut calls: Vec<Call>) {
    while let Some(first) = calls.first() {
        let partition = first.partition.clone();
        let same: Vec<Call> = calls.extract_if(.., |call| are_same(&call.partition, &partition)).collect();
        let mut all: Vec<Aggregate> = vec![];
        for aggregate in same.iter().flat_map(Call::aggregates) {
            if !all.contains(aggregate) {
                all.push(aggregate.clone());
            }
        }
        let columns = level.join_groups(context, &partition, &all);
        for call in same {
            let columns = call.aggregates().iter().map(|aggregate| columns[all.iter().position(|other| other == aggregate).expect("it was added")].clone());
            level.remember(&call.expr, &aggregate_value(call.aggregates(), columns));
        }
    }
}

impl Sort {
    /// Finds out which functions can share one.
    fn for_all(mut calls: Vec<Call>) -> Vec<Sort> {
        // Longer orders first, because these can also be good for shorter ones.
        calls.sort_by_key(|call| std::cmp::Reverse(call.order.len()));
        let mut sorts: Vec<Sort> = vec![];
        for call in calls {
            let fits = |sort: &&mut Sort| {
                let is_same = sort.order.len() == call.order.len() || !call.depends_on_ties();
                is_same && are_same(&sort.partition, &call.partition) && sort.order.starts_with(&call.order)
            };
            match sorts.iter_mut().find(fits) {
                Some(sort) => sort.calls.push(call),
                None => sorts.push(Sort { partition: call.partition.clone(), order: call.order.clone(), calls: vec![call] }),
            }
        }
        sorts
    }

    fn add(self, level: &Level, context: &Context) {
        let Sort { partition, order, calls } = self;
        let mut functions: Vec<WindowFunction> = vec![];
        let of_calls: Vec<usize> = calls.iter().map(|call| {
            let value = match &call.of {
                Of::Aggregates(aggregates, frame) => WindowValue::Aggregate(aggregates[0].clone(), *frame),
                Of::Function(value) => value.clone(),
            };
            let function = WindowFunction { partition: partition.len(), order: partition.len() + call.order.len(), value };
            functions.iter().position(|other| *other == function).unwrap_or_else(|| {
                functions.push(function);
                functions.len() - 1
            })
        }).collect();
        let keys = partition.into_iter().map(|expr| SortKey { expr, descending: false, nulls_first: false }).chain(order).collect();
        let columns = level.sort_for(context, keys, functions);
        calls.iter().zip(of_calls).for_each(|(call, number)| level.remember(&call.expr, &columns[number]));
    }
}

impl Call {
    fn new(expr: ast::Expr, scope: &mut dyn Scope, own: &[Expr]) -> Result<Call> {
        let ast::Expr::Function(function) = &expr else { unreachable!("it's a window function") };
        let Some(WindowType::WindowSpec(window)) = &function.over else { unreachable!("names were replaced") };
        let mut partition = own.to_vec();
        for key in &window.partition_by {
            let key = expression(key, scope)?;
            // One that's the same for all rows makes no difference.
            if !key.columns().is_empty() && !partition.contains(&key) {
                partition.push(key);
            }
        }
        let mut order: Vec<SortKey> = vec![];
        for ast::OrderByExpr { expr, options, .. } in &window.order_by {
            let key = sort_key(expression(expr, scope)?, options)?;
            let is_new = !partition.contains(&key.expr) && order.iter().all(|other| other.expr != key.expr);
            if !key.expr.columns().is_empty() && is_new {
                order.push(key);
            }
        }
        let frame = frame(window, scope)?;
        // The same without a window, and without what says whether nulls count.
        let mut plain = ast::Function { over: None, ..function.clone() };
        let nulls = take_null_treatment(&mut plain);
        let of = if is_aggregate(&plain) {
            if nulls.is_some() {
                return unsupported(&expr);
            }
            let aggregates = aggregates(&ast::Expr::Function(plain.clone()), &plain, scope)?;
            check_frame(&expr, &aggregates[0], frame)?;
            Of::Aggregates(aggregates, frame)
        } else {
            Of::Function(value_of(&expr, plain, nulls, frame, scope)?)
        };
        Ok(Call { partition, order, of, expr })
    }

    /// Whether it's the same for all rows of a partition, in any order.
    fn is_whole(&self) -> bool {
        matches!(self.of, Of::Aggregates(_, Frame::WHOLE))
    }

    fn aggregates(&self) -> &[Aggregate] {
        if let Of::Aggregates(aggregates, _) = &self.of { aggregates } else { &[] }
    }

    /// Whether it's not enough to go through the rows once.
    fn needs_groups(&self) -> bool {
        self.aggregates().iter().any(needs_groups)
    }

    /// Whether it makes a difference in which order rows are that have the same place.
    fn depends_on_ties(&self) -> bool {
        match &self.of {
            Of::Aggregates(_, frame) => frame.units == FrameUnits::Rows,
            Of::Function(value) => !matches!(value, WindowValue::Rank | WindowValue::DenseRank | WindowValue::PercentRank | WindowValue::CumeDist),
        }
    }
}

fn needs_groups(aggregate: &Aggregate) -> bool {
    aggregate.distinct_value().is_some() || aggregate.middle_value().is_some()
}

/// Some aggregates only work for some frames.
fn check_frame(expr: &ast::Expr, aggregate: &Aggregate, frame: Frame) -> Result<()> {
    if frame != Frame::WHOLE && needs_groups(aggregate) {
        return unsupported(format!("`{expr}`, because medians and different values are only possible for whole partitions"));
    }
    let is_exact = match aggregate {
        Aggregate::CountRows | Aggregate::Count(_) => true,
        Aggregate::Sum(value) | Aggregate::Average(value) => !value.ty.is_float(),
        _ => false,
    };
    if frame.start != FrameEnd::Unbounded && !is_exact {
        return unsupported(expr);
    }
    Ok(())
}

/// `IGNORE NULLS` or `RESPECT NULLS`, which can be after the arguments, or after the brackets.
fn take_null_treatment(function: &mut ast::Function) -> Option<NullTreatment> {
    let within = match &mut function.args {
        FunctionArguments::List(FunctionArgumentList { clauses, .. }) if let [FunctionArgumentClause::IgnoreOrRespectNulls(nulls)] = clauses[..] => {
            clauses.clear();
            Some(nulls)
        }
        _ => None,
    };
    function.null_treatment.take().or(within)
}

/// A window function that isn't an aggregate. `plain` is only its name and its arguments.
fn value_of(expr: &ast::Expr, plain: ast::Function, nulls: Option<NullTreatment>, frame: Frame, scope: &mut dyn Scope) -> Result<WindowValue> {
    let name = plain.name.to_string().to_lowercase();
    let plain = ast::Expr::Function(plain);
    let ast::Expr::Function(function) = &plain else { unreachable!("it was just made") };
    let arguments = unnamed_arguments(&plain, function)?;
    let ignores_nulls = nulls == Some(NullTreatment::IgnoreNulls);
    let simple = match (&name[..], &arguments[..]) {
        ("row_number", []) => Some(WindowValue::RowNumber),
        ("rank", []) => Some(WindowValue::Rank),
        ("dense_rank", []) => Some(WindowValue::DenseRank),
        ("percent_rank", []) => Some(WindowValue::PercentRank),
        ("cume_dist", []) => Some(WindowValue::CumeDist),
        ("ntile", [parts]) => {
            let parts = expression(parts, scope)?;
            match types::constant(&parts) {
                Some(parts @ 1..) => Some(WindowValue::Ntile(parts)),
                _ => return unsupported(format!("`{expr}`, because the number of parts has to be a constant that's larger than 0")),
            }
        }
        _ => None,
    };
    if let Some(simple) = simple {
        return if nulls.is_some() { unsupported(expr) } else { Ok(simple) };
    }
    let of = |place: WindowPlace, value: &ast::Expr, scope: &mut dyn Scope| Ok(WindowValue::Of { place, value: expression(value, scope)?, frame, ignores_nulls });
    let whole = |number: &ast::Expr, scope: &mut dyn Scope| {
        let number = expression(number, scope)?;
        if types::is_null(&number) || matches!(number.ty, Type::Int32 | Type::Int64) { Ok(number) } else { unsupported(format!("`{expr}`, because it needs a whole number")) }
    };
    match (&name[..], &arguments[..]) {
        ("first_value", [value]) => of(WindowPlace::First, value, scope),
        ("last_value", [value]) => of(WindowPlace::Last, value, scope),
        ("nth_value", [value, number]) => {
            let number = whole(number, scope)?;
            if types::constant(&number).is_some_and(|number| number < 1) {
                return unsupported(format!("`{expr}`, because rows are counted from 1"));
            }
            of(WindowPlace::Nth(number), value, scope)
        }
        ("lag" | "lead", [value, others @ ..]) if others.len() <= 2 => {
            let rows = others.first().map_or(Ok(Expr::constant(1, Type::Int32)), |rows| whole(rows, scope))?;
            let otherwise = others.get(1).copied();
            if ignores_nulls && types::constant(&rows).is_none() {
                return unsupported(format!("`{expr}`, because the number of rows has to be a constant if nulls are ignored"));
            }
            let rows = if name == "lag" { rows } else { types::negative(rows)? };
            let mut values = alternatives(&[Some(*value), otherwise], scope)?.into_iter();
            let (value, otherwise) = (values.next().expect("there are two"), values.next().expect("there are two"));
            Ok(WindowValue::Before { value, rows, otherwise, ignores_nulls })
        }
        _ => unsupported(expr),
    }
}

// ---- Frames ----

/// The frame of a window. All functions check it, also those that don't have one.
fn frame(window: &WindowSpec, scope: &mut dyn Scope) -> Result<Frame> {
    let has_order = !window.order_by.is_empty();
    let Some(frame) = &window.window_frame else {
        return Ok(if has_order { Frame { units: FrameUnits::Range, start: FrameEnd::Unbounded, end: FrameEnd::Offset(0) } } else { Frame::WHOLE });
    };
    let units = match frame.units {
        WindowFrameUnits::Rows => FrameUnits::Rows,
        WindowFrameUnits::Range => FrameUnits::Range,
        WindowFrameUnits::Groups => FrameUnits::Groups,
    };
    if units == FrameUnits::Groups && !has_order {
        return unsupported(format!("`({window})`, because groups need an order"));
    }
    let last = frame.end_bound.as_ref().unwrap_or(&WindowFrameBound::CurrentRow);
    // As in standard SQL, this doesn't depend on the numbers.
    let place = |bound: &WindowFrameBound| match bound {
        WindowFrameBound::Preceding(None) => 0,
        WindowFrameBound::Preceding(_) => 1,
        WindowFrameBound::CurrentRow => 2,
        WindowFrameBound::Following(Some(_)) => 3,
        WindowFrameBound::Following(None) => 4,
    };
    if place(&frame.start_bound) > place(last) || place(&frame.start_bound) == 4 || place(last) == 0 {
        return unsupported(format!("`({window})`, because the frame ends before it starts"));
    }
    let mut end = |bound: &WindowFrameBound| {
        let (offset, sign) = match bound {
            WindowFrameBound::Preceding(None) | WindowFrameBound::Following(None) => return Ok(FrameEnd::Unbounded),
            WindowFrameBound::CurrentRow => return Ok(FrameEnd::Offset(0)),
            WindowFrameBound::Preceding(Some(offset)) => (offset, -1),
            WindowFrameBound::Following(Some(offset)) => (offset, 1),
        };
        if units == FrameUnits::Range {
            return unsupported(format!("`({window})`"));
        }
        let value = expression(offset, scope)?;
        match types::constant(&value).filter(|_| matches!(value.ty, Type::Int32 | Type::Int64)) {
            Some(offset @ 0..) => Ok(FrameEnd::Offset(sign * offset)),
            _ => unsupported(format!("`({window})`, because the number of rows has to be a constant that isn't negative")),
        }
    };
    let (start, end) = (end(&frame.start_bound)?, end(last)?);
    let is_whole = |end: FrameEnd| end == FrameEnd::Unbounded || units == FrameUnits::Range && !has_order;
    Ok(if is_whole(start) && is_whole(end) { Frame::WHOLE } else { Frame { units, start, end } })
}
