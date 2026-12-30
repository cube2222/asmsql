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
    best_rows::Which,
    days,
    expression::{Aggregates, Scope, aggregates, alternatives, exact, expression, is_aggregate, unnamed_arguments},
    intervals::{self, Timed},
    key_columns,
    level::Level,
    running_texts,
    sort_key, sort_keys,
    structs::Parts,
    subqueries::Context,
    types, unsupported,
    walk::{walk, walk_mut},
};
use crate::{Aggregate, Arithmetic, Error, Excluded, Expr, Frame, FrameEnd, FrameLimit, FrameUnits, Result, SortKey, Type, WindowFunction, WindowPlace, WindowValue};
use sqlparser::ast::{
    self, FunctionArgumentClause, FunctionArgumentList, FunctionArguments, NamedWindowExpr, NullTreatment, SetExpr, Visit, Visitor, VisitorMut, WindowFrameBound, WindowFrameUnits,
    WindowSpec, WindowType,
};
use sqlparser::tokenizer::{Token, TokenWithSpan};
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
    for item in &mut select.projection {
        let before = item.to_string();
        _ = walk_mut(item, &mut names);
        // The column is still called as it was written.
        if std::mem::take(&mut names.is_rewritten) && let ast::SelectItem::UnnamedExpr(expr) = item {
            *item = ast::SelectItem::ExprWithAlias { expr: expr.clone(), alias: ast::Ident::with_quote('"', before) };
        }
    }
    _ = walk_mut(&mut select.qualify, &mut names);
    _ = walk_mut(&mut query.order_by, &mut names);
    names.error.map_or(Ok(()), Err)
}

#[derive(Default)]
struct Names {
    known: Vec<(ast::Ident, WindowSpec)>,
    /// How many subqueries it's in.
    subqueries: usize,
    /// Whether something was [written in another way](running_texts).
    is_rewritten: bool,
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

    fn post_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
        if self.subqueries == 0 && let Some(other) = running_texts::rewritten(expr) {
            (*expr, self.is_rewritten) = (other, true);
        }
        ControlFlow::Continue(())
    }
}

// ---- `EXCLUDE` ----

/// What the end of a frame is within, if something is excluded.
const MARKS: [(&str, Excluded); 3] = [("exclude current row", Excluded::CurrentRow), ("exclude group", Excluded::Group), ("exclude ties", Excluded::Ties)];

/// The parser doesn't know `EXCLUDE` in frames, so it becomes a part of the end:
///
/// ```text
/// ROWS BETWEEN 2 PRECEDING AND 3 FOLLOWING EXCLUDE TIES     ROWS BETWEEN 2 PRECEDING AND "exclude ties"(3) FOLLOWING
/// ROWS 2 PRECEDING EXCLUDE TIES                             ROWS BETWEEN 2 PRECEDING AND "exclude ties"('CURRENT ROW') FOLLOWING
/// ```
pub fn with_marked_exclusions(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    // Hardly any query has this, and others can be long.
    if !tokens.iter().any(|token| is_word(token, "EXCLUDE")) {
        return tokens;
    }
    let mut result: Vec<TokenWithSpan> = Vec::with_capacity(tokens.len());
    let mut at = 0;
    while at < tokens.len() {
        // It could also be about columns, as in `* EXCLUDE a`.
        let found = excluded_at(&tokens[at..]).and_then(|(what, count)| Some((what, count, last_in_brackets(&result, &["ROWS", "RANGE", "GROUPS"])?)));
        let Some((what, count, start)) = found else {
            result.push(tokens[at].clone());
            at += 1;
            continue;
        };
        at += count;
        if what == "NO OTHERS" {
            continue;
        }
        let new = |token: Token| TokenWithSpan::new(token, tokens[at].span);
        let is_between = result[start + 1..].iter().find(|token| !is_space(token)).is_some_and(|token| is_word(token, "BETWEEN"));
        if !is_between {
            result.insert(start + 1, new(Token::make_keyword("BETWEEN")));
            result.extend(["AND", "CURRENT", "ROW"].map(|word| new(Token::make_keyword(word))));
        }
        let last = last_in_brackets(&result, &["AND"]).map_or(result.len(), |and| and + 1);
        let bound: Vec<TokenWithSpan> = result.split_off(last).into_iter().filter(|token| !is_space(token)).collect();
        result.extend([Token::make_word(&format!("exclude {}", what.to_lowercase()), Some('"')), Token::LParen].map(new));
        let mut direction = Token::make_keyword("FOLLOWING");
        match &bound[..] {
            [first, second] if is_word(first, "CURRENT") || is_word(first, "UNBOUNDED") => result.push(new(Token::SingleQuotedString(format!("{first} {second}").to_uppercase()))),
            [offset @ .., last] => {
                result.extend_from_slice(offset);
                direction = last.token.clone();
            }
            [] => {}
        }
        result.extend([Token::RParen, direction].map(new));
    }
    result
}

fn is_word(token: &TokenWithSpan, word: &str) -> bool {
    matches!(&token.token, Token::Word(other) if other.quote_style.is_none() && other.value.eq_ignore_ascii_case(word))
}

fn is_space(token: &TokenWithSpan) -> bool {
    matches!(token.token, Token::Whitespace(_))
}

/// If this starts with what a window excludes: what that is, and how many tokens there are up to the bracket at the end of the window.
fn excluded_at(tokens: &[TokenWithSpan]) -> Option<(&'static str, usize)> {
    if !is_word(&tokens[0], "EXCLUDE") {
        return None;
    }
    ["CURRENT ROW", "GROUP", "TIES", "NO OTHERS"].into_iter().find_map(|what| {
        let mut next = tokens.iter().enumerate().skip(1).filter(|(_, token)| !is_space(token));
        let is_same = what.split(' ').all(|word| next.next().is_some_and(|(_, token)| is_word(token, word)));
        let (end, token) = next.next()?;
        (is_same && token.token == Token::RParen).then_some((what, end))
    })
}

/// The last one of these words, unless a bracket was opened after it that isn't closed yet, or it's in others.
fn last_in_brackets(tokens: &[TokenWithSpan], words: &[&str]) -> Option<usize> {
    let mut depth = 0;
    for (number, token) in tokens.iter().enumerate().rev() {
        match token.token {
            Token::RParen => depth += 1,
            Token::LParen if depth == 0 => return None,
            Token::LParen => depth -= 1,
            _ if depth == 0 && words.iter().any(|word| is_word(token, word)) => return Some(number),
            _ => {}
        }
    }
    None
}

/// Whether something is excluded from a frame with this end.
pub fn is_marked(end: &WindowFrameBound) -> bool {
    without_mark(end).1 != Excluded::Nothing
}

/// The end of a frame, and what's excluded from it.
fn without_mark(bound: &WindowFrameBound) -> (WindowFrameBound, Excluded) {
    let (WindowFrameBound::Preceding(Some(offset)) | WindowFrameBound::Following(Some(offset))) = bound else { return (bound.clone(), Excluded::Nothing) };
    let ast::Expr::Function(function) = &**offset else { return (bound.clone(), Excluded::Nothing) };
    let name = function.name.to_string();
    let Some((_, excluded)) = MARKS.into_iter().find(|(mark, _)| name == format!("\"{mark}\"")) else { return (bound.clone(), Excluded::Nothing) };
    let Ok(arguments) = unnamed_arguments(offset, function) else { unreachable!("it was put there") };
    let end = match arguments[..] {
        [ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::SingleQuotedString(text), .. })] => match &text[..] {
            "CURRENT ROW" => WindowFrameBound::CurrentRow,
            "UNBOUNDED PRECEDING" => WindowFrameBound::Preceding(None),
            _ => WindowFrameBound::Following(None),
        },
        [offset] if let WindowFrameBound::Preceding(_) = bound => WindowFrameBound::Preceding(Some(Box::new(offset.clone()))),
        [offset] => WindowFrameBound::Following(Some(Box::new(offset.clone()))),
        _ => unreachable!("it has a single one"),
    };
    (end, excluded)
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
    /// Whether its frame has any, see [`FrameLimit`].
    has_limits: bool,
    of: Of,
}

enum Of {
    Aggregates(Aggregates, Frame),
    /// Everything that isn't an aggregate. A struct has several values.
    Function(Vec<WindowValue>, Parts),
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
        let (whole, mut others): (Vec<Call>, Vec<Call>) = calls.into_iter().partition(Call::is_whole);
        share_order(&mut others);
        let mut sorts = Sort::for_all(others);
        // If the rows are sorted by the same partition anyway, that's faster than grouping them.
        let mut groups: Vec<Call> = vec![];
        for call in whole {
            let sort = sorts.iter_mut().find(|sort| !call.needs_groups() && are_same(&sort.partition, &call.partition));
            sort.map_or(&mut groups, |sort| &mut sort.calls).push(call);
        }
        // If rows have the same place in the order, some functions go by the one that they have in the table. But each sort leaves them in another order
        // for the next one. That only makes no difference if the next one has the same keys and more, because then these are the same in such rows as
        // well. Otherwise, the order before decides, so the result is still the same each time.
        sorts.sort_by_key(|sort| (!sort.depends_on_ties(), sort.partition.len() + sort.order.len()));
        // Everything reads the rows once more. If they have to be stored for that, it's better if that's the result of the last sort.
        if level.is_cheap(context) {
            let keeps_order = sorts.iter().any(Sort::depends_on_ties);
            // A sort stores its rows with everything that they have by then. That would be another copy of the whole text of a partition for each of its rows.
            let texts = if sorts.is_empty() { vec![] } else { groups.extract_if(.., |call| call.collects_in_order()).collect() };
            add_groups(level, context, groups, keeps_order);
            sorts.into_iter().for_each(|sort| sort.add(level, context));
            add_groups(level, context, texts, false);
        } else {
            sorts.into_iter().for_each(|sort| sort.add(level, context));
            add_groups(level, context, groups, false);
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
        self.select.qualify.is_some() || matches!(self.select.distinct, Some(ast::Distinct::On(_))) || !self.windows().is_empty()
    }
}

/// Some functions are sorted by whether the key is null before anything else, see [`frame`]. That makes no difference for others with the same key, so
/// they can have the same order.
fn share_order(calls: &mut [Call]) {
    let with_nulls: Vec<(Vec<Expr>, Vec<SortKey>)> = calls.iter().filter(|call| call.has_limits).map(|call| (call.partition.clone(), call.order.clone())).collect();
    for call in calls.iter_mut().filter(|call| !call.has_limits) {
        let same = with_nulls.iter().find(|(partition, order)| are_same(partition, &call.partition) && call.order.first() == Some(&order[1]));
        if let Some((_, order)) = same {
            call.order.insert(0, order[0].clone());
        }
    }
}

/// Whether both have the same keys, in any order.
fn are_same(a: &[Expr], b: &[Expr]) -> bool {
    a.len() == b.len() && a.iter().all(|key| b.contains(key))
}

/// Joins the rows with the aggregates of their partitions. For `keeps_order`, see [`Level::join_groups`].
fn add_groups(level: &Level, context: &Context, mut calls: Vec<Call>, keeps_order: bool) {
    while let Some(first) = calls.first() {
        let partition = first.partition.clone();
        let same: Vec<Call> = calls.extract_if(.., |call| are_same(&call.partition, &partition)).collect();
        let mut all: Vec<Aggregate> = vec![];
        for aggregate in same.iter().flat_map(Call::aggregates) {
            if !all.contains(aggregate) {
                all.push(aggregate.clone());
            }
        }
        let columns = level.join_groups(context, &partition, &all, keeps_order);
        for call in same {
            let columns = call.aggregates().iter().map(|aggregate| columns[all.iter().position(|other| other == aggregate).expect("it was added")].clone());
            level.remember(&call.expr, &call.value(columns));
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

    fn depends_on_ties(&self) -> bool {
        self.calls.iter().any(Call::depends_on_ties)
    }

    fn add(self, level: &Level, context: &Context) {
        let Sort { partition, order, calls } = self;
        let mut functions: Vec<WindowFunction> = vec![];
        let of_calls: Vec<Vec<usize>> = calls.iter().map(|call| {
            let values = match &call.of {
                Of::Aggregates(aggregates, frame) => aggregates.parts.iter().map(|part| WindowValue::Aggregate(part.clone(), frame.clone())).collect(),
                Of::Function(values, _) => values.clone(),
            };
            let functions = values.into_iter().map(|value| {
                let function = WindowFunction { partition: partition.len(), order: partition.len() + call.order.len(), value };
                functions.iter().position(|other| *other == function).unwrap_or_else(|| {
                    functions.push(function);
                    functions.len() - 1
                })
            });
            functions.collect()
        }).collect();
        let keys = partition.into_iter().map(|expr| SortKey { expr, descending: false, nulls_first: false }).chain(order).collect();
        let columns = level.sort_for(context, keys, functions);
        calls.iter().zip(of_calls).for_each(|(call, numbers)| level.remember(&call.expr, &call.value(numbers.into_iter().map(|number| columns[number].clone()))));
    }
}

impl Call {
    fn new(expr: ast::Expr, scope: &mut dyn Scope, own: &[Expr]) -> Result<Call> {
        let ast::Expr::Function(function) = &expr else { unreachable!("it's a window function") };
        let Some(WindowType::WindowSpec(window)) = &function.over else { unreachable!("names were replaced") };
        let mut partition = own.to_vec();
        for key in &window.partition_by {
            for key in key_columns(expression(key, scope)?)? {
                let key = intervals::sortable(key);
                // One that's the same for all rows makes no difference.
                if !key.columns().is_empty() && !partition.contains(&key) {
                    partition.push(key);
                }
            }
        }
        let mut order: Vec<SortKey> = vec![];
        let frame = if has_limits(window) {
            // Also if the key is the same in all rows of a partition, because they can still be outside of the frame.
            let [key] = &window.order_by[..] else { return unsupported(format!("`({window})`, because offsets of `RANGE` need a single key to add them to")) };
            let key = sort_key(expression(&key.expr, scope)?, &key.options)?;
            // Nulls are only in the frame of each other.
            order.push(SortKey { expr: key.expr.clone().is_null(), descending: key.nulls_first, nulls_first: false });
            order.push(key.clone());
            frame(window, scope, Some((&key, partition.len() + 1)))?
        } else {
            frame(window, scope, None)?
        };
        for ast::OrderByExpr { expr, options, .. } in &window.order_by {
            for key in sort_keys(expression(expr, scope)?, options)? {
                let is_new = !partition.contains(&key.expr) && order.iter().all(|other| other.expr != key.expr);
                if !key.expr.columns().is_empty() && is_new {
                    order.push(key);
                }
            }
        }
        // The same without a window, and without what says whether nulls count.
        let mut plain = ast::Function { over: None, ..function.clone() };
        let nulls = take_null_treatment(&mut plain);
        let of = if is_aggregate(&plain) && !goes_by_window(&plain, window, &frame) {
            if nulls.is_some() {
                return unsupported(&expr);
            }
            let mut aggregates = aggregates(&ast::Expr::Function(plain.clone()), &plain, scope)?;
            if frame != Frame::WHOLE {
                aggregates.parts = aggregates.parts.into_iter().map(Aggregate::in_frame).collect();
                if aggregates.parts[0].needs_groups() {
                    return unsupported(format!("`{expr}`, because that's only possible for whole partitions"));
                }
            }
            Of::Aggregates(aggregates, frame)
        } else {
            let (values, parts) = value_of(&expr, plain, nulls, frame, scope)?;
            Of::Function(values, parts)
        };
        Ok(Call { partition, order, has_limits: has_limits(window), of, expr })
    }

    /// Whether it's the same for all rows of a partition, in any order.
    fn is_whole(&self) -> bool {
        matches!(self.of, Of::Aggregates(_, Frame::WHOLE))
    }

    fn aggregates(&self) -> &[Aggregate] {
        if let Of::Aggregates(aggregates, _) = &self.of { &aggregates.parts } else { &[] }
    }

    /// Its value, given the columns of what it's calculated from.
    fn value(&self, mut columns: impl Iterator<Item = Expr>) -> Expr {
        match &self.of {
            Of::Aggregates(aggregates, _) => aggregates.value(columns),
            Of::Function(_, parts) => parts.value(&mut columns),
        }
    }

    /// Whether it's not enough to go through the rows once.
    fn needs_groups(&self) -> bool {
        self.aggregates().iter().any(Aggregate::needs_groups)
    }

    /// Whether it puts texts or lists together, and says itself in which order.
    fn collects_in_order(&self) -> bool {
        self.aggregates().iter().any(|aggregate| matches!(aggregate, Aggregate::Concat(of) if !of.order.is_empty()))
    }

    /// Whether it makes a difference in which order rows are that have the same place.
    fn depends_on_ties(&self) -> bool {
        match &self.of {
            Of::Aggregates(_, frame) => frame.units == FrameUnits::Rows || frame.excluded == Excluded::CurrentRow,
            Of::Function(values, _) => !matches!(values[0], WindowValue::Rank | WindowValue::DenseRank | WindowValue::PercentRank | WindowValue::CumeDist),
        }
    }
}

/// Whether it's about a row that depends on the order of the window, so that `first` is the same as `first_value`. Otherwise, it's an aggregate.
fn goes_by_window(plain: &ast::Function, window: &WindowSpec, frame: &Frame) -> bool {
    let name = plain.name.to_string().to_lowercase();
    let has_own_order = matches!(&plain.args, FunctionArguments::List(list) if !list.clauses.is_empty());
    match Which::of(&name) {
        None | Some(Which::Extreme { .. }) => false,
        Some(_) if ["first_value", "last_value"].contains(&&name[..]) => true,
        Some(_) => !has_own_order && (!window.order_by.is_empty() || *frame != Frame::WHOLE),
    }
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
fn value_of(expr: &ast::Expr, plain: ast::Function, nulls: Option<NullTreatment>, frame: Frame, scope: &mut dyn Scope) -> Result<(Vec<WindowValue>, Parts)> {
    let name = plain.name.to_string().to_lowercase();
    let plain = ast::Expr::Function(plain);
    let ast::Expr::Function(function) = &plain else { unreachable!("it was just made") };
    let Ok(arguments) = unnamed_arguments(&plain, function) else { return unsupported(expr) };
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
        return if nulls.is_some() { unsupported(expr) } else { Ok((vec![simple], Parts::Itself)) };
    }
    let of = |place: WindowPlace, value: &ast::Expr, ignores_nulls: bool, scope: &mut dyn Scope| {
        let (values, parts) = Parts::of(exact(value, scope)?, ignores_nulls)?;
        Ok((values.into_iter().map(|value| WindowValue::Of { place: place.clone(), value, frame: frame.clone(), ignores_nulls }).collect(), parts))
    };
    let whole = |number: &ast::Expr, scope: &mut dyn Scope| {
        let number = expression(number, scope)?;
        if types::is_null(&number) || matches!(number.ty, Type::Int32 | Type::Int64) { Ok(number) } else { unsupported(format!("`{expr}`, because it needs a whole number")) }
    };
    match (&name[..], &arguments[..]) {
        ("first_value" | "first" | "arbitrary", [value]) => of(WindowPlace::First, value, ignores_nulls, scope),
        ("last_value" | "last", [value]) => of(WindowPlace::Last, value, ignores_nulls, scope),
        ("any_value", [value]) => of(WindowPlace::First, value, true, scope),
        ("nth_value", [value, number]) => {
            let number = whole(number, scope)?;
            if types::constant(&number).is_some_and(|number| number < 1) {
                return unsupported(format!("`{expr}`, because rows are counted from 1"));
            }
            of(WindowPlace::Nth(number), value, ignores_nulls, scope)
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
            let (values, parts) = Parts::of(value, ignores_nulls)?;
            let (others, _) = Parts::of(otherwise, ignores_nulls)?;
            let before = |(value, otherwise)| WindowValue::Before { value, rows: rows.clone(), otherwise, ignores_nulls };
            Ok((values.into_iter().zip(others).map(before).collect(), parts))
        }
        _ => unsupported(expr),
    }
}

// ---- Frames ----

/// Whether an end of the frame depends on the values of the key.
fn has_limits(window: &WindowSpec) -> bool {
    let is_limit = |bound: &WindowFrameBound| matches!(bound, WindowFrameBound::Preceding(Some(_)) | WindowFrameBound::Following(Some(_)));
    let is_end_limit = |frame: &ast::WindowFrame| frame.end_bound.as_ref().is_some_and(|end| is_limit(&without_mark(end).0));
    window.window_frame.as_ref().is_some_and(|frame| frame.units == WindowFrameUnits::Range && (is_limit(&frame.start_bound) || is_end_limit(frame)))
}

/// The frame of a window. All functions check it, also those that don't have one. `key` is what limits are about, with how many of the first keys
/// the rows have in common that it grows in.
fn frame(window: &WindowSpec, scope: &mut dyn Scope, key: Option<(&SortKey, usize)>) -> Result<Frame> {
    let has_order = !window.order_by.is_empty();
    let Some(frame) = &window.window_frame else {
        return Ok(if has_order { Frame { end: FrameEnd::Offset(0), ..Frame::WHOLE } } else { Frame::WHOLE });
    };
    let units = match frame.units {
        WindowFrameUnits::Rows => FrameUnits::Rows,
        WindowFrameUnits::Range => FrameUnits::Range,
        WindowFrameUnits::Groups => FrameUnits::Groups,
    };
    if units == FrameUnits::Groups && !has_order {
        return unsupported(format!("`({window})`, because groups need an order"));
    }
    let (last, excluded) = without_mark(frame.end_bound.as_ref().unwrap_or(&WindowFrameBound::CurrentRow));
    // As in standard SQL, this doesn't depend on the numbers.
    let place = |bound: &WindowFrameBound| match bound {
        WindowFrameBound::Preceding(None) => 0,
        WindowFrameBound::Preceding(_) => 1,
        WindowFrameBound::CurrentRow => 2,
        WindowFrameBound::Following(Some(_)) => 3,
        WindowFrameBound::Following(None) => 4,
    };
    if place(&frame.start_bound) > place(&last) || place(&frame.start_bound) == 4 || place(&last) == 0 {
        return unsupported(format!("`({window})`, because the frame ends before it starts"));
    }
    let mut end = |bound: &WindowFrameBound, is_start: bool| {
        let (offset, is_before) = match bound {
            WindowFrameBound::Preceding(None) | WindowFrameBound::Following(None) => return Ok(FrameEnd::Unbounded),
            WindowFrameBound::CurrentRow => return Ok(FrameEnd::Offset(0)),
            WindowFrameBound::Preceding(Some(offset)) => (offset, true),
            WindowFrameBound::Following(Some(offset)) => (offset, false),
        };
        if let Some((key, among)) = key {
            let has_current_row = is_before == is_start;
            let Some((key, limit, is_next)) = limit(key, offset, is_before, has_current_row, scope)? else {
                return unsupported(format!("`({window})`, because offsets of `RANGE` have to be constants that aren't negative, and that can be added to the key"));
            };
            return Ok(FrameEnd::Limit(Box::new(FrameLimit { key, among, limit, is_after: is_start == is_next, has_current_row })));
        }
        let value = expression(offset, scope)?;
        match types::constant(&value).filter(|_| matches!(value.ty, Type::Int32 | Type::Int64)) {
            Some(offset @ 0..) => Ok(FrameEnd::Offset(if is_before { -offset } else { offset })),
            _ => unsupported(format!("`({window})`, because the number of rows has to be a constant that isn't negative")),
        }
    };
    let (start, end) = (end(&frame.start_bound, true)?, end(&last, false)?);
    let is_whole = |end: &FrameEnd| *end == FrameEnd::Unbounded || units == FrameUnits::Range && !has_order;
    Ok(if is_whole(&start) && is_whole(&end) { Frame { excluded, ..Frame::WHOLE } } else { Frame { units, start, end, excluded } })
}

/// The number for a key that grows with the order, and the same for the value that's this far before the current one, or after it. As in PostgreSQL,
/// nulls are next to each other, and nothing else is next to them. Also returns whether it's one closer, and rows with exactly this value don't belong to
/// the frame, although they are between it and the current one. `None` if there's no such value.
fn limit(key: &SortKey, offset: &ast::Expr, is_before: bool, has_current_row: bool, scope: &mut dyn Scope) -> Result<Option<(Expr, Expr, bool)>> {
    let value = key.expr.clone();
    // In a descending order, values are larger before the current one.
    let op = if is_before != key.descending { Arithmetic::Subtract } else { Arithmetic::Add };
    let number = |value: Expr| if value.ty == Type::Int64 { value } else { value.cast(Type::Int64) };
    let mut is_next = false;
    let timed = intervals::timed(offset, scope)?;
    let (value, limit) = if let Timed::Interval(interval) = &timed && intervals::is_interval(value.ty) && let Some(length @ 0..) = types::constant(&interval.length()) {
        // They are sorted by their length as well.
        (number(value.clone()), types::limited_sum(op, number(value), length))
    } else if let Timed::Interval(interval) = timed {
        let is_positive = interval.known().is_some_and(|known| known.months >= 0 && known.days >= 0 && known.micros >= 0);
        if !is_positive || !types::is_moment(value.ty) {
            return Ok(None);
        }
        // Around a change of the offset, a day before a moment can be later than a day before the next one. So the frame would have to move back.
        let has_days = interval.known().is_some_and(|known| known.months != 0 || known.days != 0);
        if has_days && value.ty.zone().is_some_and(|zone| zone.only_offset().is_none()) {
            return unsupported(format!("a frame with `{offset}` for timestamps with a time zone, because not all days have the same length. A number of hours works, and so does casting them to TIMESTAMP"));
        }
        let limit = days::moved(value.clone(), if op == Arithmetic::Subtract { interval.negated() } else { interval });
        // A date becomes a timestamp if the interval has a time.
        (number(types::cast(value, limit.ty)?), number(limit))
    } else {
        let offset = expression(offset, scope)?;
        // Dates are numbers of days.
        let value = if value.ty == Type::Date { number(value) } else { value };
        if [value.ty, offset.ty].into_iter().any(|ty| !types::is_number(ty) && !ty.is_float()) {
            return Ok(None);
        }
        let mut both = types::alternatives(vec![Some(value), Some(offset)])?.into_iter();
        let (value, offset) = (both.next().expect("there are two"), both.next().expect("there are two"));
        if value.ty.is_float() {
            let (value, offset) = (types::cast(value, Type::Float64)?, types::cast(offset, Type::Float64)?);
            if !types::constant(&offset).is_some_and(|bits| (0.0..f64::INFINITY).contains(&f64::from_bits(bits as u64))) {
                return Ok(None);
            }
            (value.clone().ordered(), types::arithmetic(op, value, offset)?.ordered())
        } else {
            let Some(offset @ 0..) = types::constant(&offset) else { return Ok(None) };
            // If that's beyond the largest number, the limit is the largest one, but rows with that aren't far enough away.
            is_next = !has_current_row && offset > 0;
            (number(value.clone()), types::limited_sum(op, number(value), offset - is_next as i64))
        }
    };
    let constant = |number: i64| Expr::constant(number, Type::Int64);
    let growing = |number: Expr, of_null: i64| {
        let number = if key.descending { Expr::arithmetic(Arithmetic::Subtract, constant(-1), number, Type::Int64) } else { number };
        types::first_present(vec![number, constant(of_null)])
    };
    // All nulls have the same number, and are always in the frame of each other.
    let limit_of_null = match (is_next, is_before) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) => -1,
    };
    Ok(Some((growing(value, 0), growing(limit, limit_of_null), is_next)))
}
