//! What follows from the filter: which parts of the table can be skipped, and what's known about the
//! columns of the rows that pass.

use crate::{Bounds, Comparison, Condition, Expr, ExprKind, Facts, KeyCondition, TextCondition, TextFunction, TextKeyCondition, TextRange, Type};
use std::{collections::{BTreeMap, BTreeSet}, sync::Arc};

/// The conditions that all have to be true, first the simple ones that can't fail, whatever the data is, and then the
/// others, which are protected by these.
pub fn conjuncts(predicate: &Expr, input: &dyn Fn(usize) -> Bounds) -> [Vec<Expr>; 2] {
    let (others, safe): (Vec<&Expr>, Vec<&Expr>) = predicate.conjuncts().into_iter().partition(|expr| expr.is_fallible());
    // This can split them further, but which ones come first must not depend on statistics.
    let simplified = |all: Vec<&Expr>| -> Vec<Expr> {
        let all = all.into_iter().flat_map(|expr| expr.as_filter().simplified(input).conjuncts().into_iter().cloned().collect::<Vec<_>>());
        all.filter(|expr| expr.kind != ExprKind::Constant(1)).collect()
    };
    [simplified(safe), simplified(others)]
}

/// Conditions of a form that the scan can use. Not from anything after a part that can fail, because then it
/// would depend on what's skipped whether that happens.
pub fn conditions(filter: &[Expr], input: &dyn Fn(usize) -> Bounds) -> Vec<Condition> {
    let mut conditions = vec![];
    for expr in filter.iter().take_while(|expr| !expr.can_fail(input)) {
        if expr.kind == ExprKind::Constant(0) {
            // Nothing passes, so it can be said about any column.
            conditions.push(Condition { column: 0, op: Comparison::Lt, constant: i64::MIN });
        }
        if let Some(condition) = comparison(expr) {
            conditions.push(condition);
            continue;
        }
        for (column, (min, max)) in ranges(expr) {
            conditions.push(Condition { column, op: Comparison::Ge, constant: min });
            conditions.push(Condition { column, op: Comparison::Le, constant: max });
        }
    }
    conditions
}

/// The same for lists of numbers. [`conditions`] only knows the smallest and the largest one of each.
pub fn key_conditions(filter: &[Expr], input: &dyn Fn(usize) -> Bounds) -> Vec<KeyCondition> {
    let condition = |expr: &Expr| {
        let ExprKind::In { value, list } = &expr.kind else { return None };
        // Some files don't mention NaN in their statistics.
        let can_be_nan = |of: &Expr| list.last().is_some_and(|last| *last > of.ty.stored().infinity());
        match &value.kind {
            ExprKind::FloatOrder(of) if can_be_nan(of) => None,
            _ => Some(KeyCondition { column: column(value)?, numbers: list.clone() }),
        }
    };
    filter.iter().take_while(|expr| !expr.can_fail(input)).filter_map(condition).collect()
}

/// The same for texts, also for a single one.
pub fn text_key_conditions(filter: &[Expr], input: &dyn Fn(usize) -> Bounds) -> Vec<TextKeyCondition> {
    let condition = |(column, texts): (usize, BTreeSet<Arc<[u8]>>)| TextKeyCondition { column, texts: texts.into_iter().collect() };
    filter.iter().take_while(|expr| !expr.can_fail(input)).flat_map(only_texts).map(condition).collect()
}

/// The only texts that a column can have where the condition is true. Columns that aren't in there can have any.
fn only_texts(expr: &Expr) -> BTreeMap<usize, BTreeSet<Arc<[u8]>>> {
    match &expr.kind {
        ExprKind::OfText { function, value } => {
            let texts = match function {
                TextFunction::Equals(text) => std::slice::from_ref(text),
                TextFunction::In(list) => list.texts(),
                _ => return BTreeMap::new(),
            };
            column(value).map(|column| (column, texts.iter().cloned().collect())).into_iter().collect()
        }
        ExprKind::And(parts) => {
            let mut all: BTreeMap<usize, BTreeSet<Arc<[u8]>>> = BTreeMap::new();
            for (column, texts) in parts.iter().flat_map(only_texts) {
                all.entry(column).and_modify(|other| *other = &*other & &texts).or_insert(texts);
            }
            all
        }
        ExprKind::Or(parts) => {
            let either = |left: BTreeMap<usize, BTreeSet<Arc<[u8]>>>, right: BTreeMap<usize, BTreeSet<Arc<[u8]>>>| {
                left.into_iter().filter_map(|(column, texts)| Some((column, &texts | right.get(&column)?))).collect()
            };
            parts.iter().map(only_texts).reduce(either).expect("there are at least two")
        }
        _ => BTreeMap::new(),
    }
}

/// The same for columns with text.
pub fn text_conditions(filter: &[Expr], input: &dyn Fn(usize) -> Bounds) -> Vec<TextCondition> {
    let mut conditions = vec![];
    for expr in filter.iter().take_while(|expr| !expr.can_fail(input)) {
        if let ExprKind::Not(inner) = &expr.kind
            && let Some((column, (range, true))) = text_range(inner)
        {
            conditions.push(TextCondition { column, range, negated: true });
        }
        conditions.extend(text_ranges(expr).into_iter().map(|(column, range)| TextCondition { column, range, negated: false }));
    }
    conditions
}

/// See [`Scan::about_texts`](crate::Scan::about_texts).
pub fn about_texts(filter: &[Expr], facts: &Facts) -> Vec<(usize, Expr)> {
    let about = |expr: &Expr| {
        let numbers = expr.column_numbers();
        let number = numbers.first().filter(|number| numbers.len() == 1 && facts.columns[**number].ty == Type::Text)?;
        Some((*number, expr.clone()))
    };
    filter.iter().take_while(|expr| !expr.can_fail(&|number| facts.of(number))).filter_map(about).collect()
}

/// The column that a function of text is about, for which strings it can be true, and whether it's true for all of them.
fn text_range(expr: &Expr) -> Option<(usize, (TextRange, bool))> {
    let ExprKind::OfText { function, value } = &expr.kind else { return None };
    let ExprKind::Column(number) = value.kind else { return None };
    Some((number, function.range()?))
}

/// Like [`ranges`], for text.
fn text_ranges(expr: &Expr) -> BTreeMap<usize, TextRange> {
    match &expr.kind {
        ExprKind::And(parts) => {
            let mut all: BTreeMap<usize, TextRange> = BTreeMap::new();
            for (column, range) in parts.iter().flat_map(text_ranges) {
                let other = all.remove(&column).unwrap_or_default();
                all.insert(column, range.and(other));
            }
            all
        }
        ExprKind::Or(parts) => {
            let either = |left: BTreeMap<usize, TextRange>, mut right: BTreeMap<usize, TextRange>| left.into_iter().filter_map(|(column, range)| Some((column, range.or(right.remove(&column)?)))).collect();
            parts.iter().map(text_ranges).reduce(either).expect("there are at least two")
        }
        _ => text_range(expr).map(|(column, (range, _))| (column, range)).into_iter().collect(),
    }
}

/// What's known about each column in the rows that pass.
pub fn narrow(filter: &[Expr], mut columns: Vec<Bounds>) -> Vec<Bounds> {
    for expr in filter {
        for (column, (min, max)) in ranges(expr) {
            let before = columns[column];
            let (min, max) = (min.max(before.min), max.min(before.max));
            // Otherwise no row passes, and anything is right.
            if min <= max {
                columns[column] = Bounds { min, max, ..before };
            }
        }
        not_null(expr).into_iter().for_each(|column| columns[column].nullable = false);
    }
    columns
}

/// A comparison between a column and a constant.
pub fn comparison(expr: &Expr) -> Option<Condition> {
    let ExprKind::Compare { op, left, right } = &expr.kind else { return None };
    match (&left.kind, &right.kind) {
        (_, &ExprKind::Constant(constant)) => Some(Condition { column: column(left)?, op: *op, constant }),
        (&ExprKind::Constant(constant), _) => Some(Condition { column: column(right)?, op: op.swapped(), constant }),
        _ => None,
    }
}

/// The column whose numbers these are, or the order of its floats.
pub fn column(expr: &Expr) -> Option<usize> {
    match &expr.kind {
        ExprKind::Column(number) => Some(*number),
        ExprKind::Cast(value) | ExprKind::FloatOrder(value) => column(value),
        _ => None,
    }
}

/// The smallest and largest number.
type Range = (i64, i64);

/// The values of columns for which the condition can be true. Columns that aren't in there can have any.
pub fn ranges(expr: &Expr) -> BTreeMap<usize, Range> {
    const NONE: Range = (i64::MAX, i64::MIN);
    if let Some(Condition { column, op, constant }) = comparison(expr) {
        let range = match op {
            Comparison::Eq => (constant, constant),
            Comparison::Ne => return BTreeMap::new(),
            Comparison::Lt => constant.checked_sub(1).map_or(NONE, |max| (i64::MIN, max)),
            Comparison::Le => (i64::MIN, constant),
            Comparison::Gt => constant.checked_add(1).map_or(NONE, |min| (min, i64::MAX)),
            Comparison::Ge => (constant, i64::MAX),
        };
        return BTreeMap::from([(column, range)]);
    }
    match &expr.kind {
        // It's true or false, because this is a condition.
        ExprKind::Column(number) => BTreeMap::from([(*number, (1, 1))]),
        ExprKind::Not(value) if let ExprKind::Column(number) = value.kind => BTreeMap::from([(number, (0, 0))]),
        ExprKind::In { value, list } => {
            let range = (list.iter().copied().min().unwrap_or(NONE.0), list.iter().copied().max().unwrap_or(NONE.1));
            column(value).map(|column| (column, range)).into_iter().collect()
        }
        ExprKind::And(parts) => {
            let mut all = BTreeMap::new();
            for (column, (min, max)) in parts.iter().flat_map(ranges) {
                let range = all.entry(column).or_insert((i64::MIN, i64::MAX));
                *range = (range.0.max(min), range.1.min(max));
            }
            all
        }
        ExprKind::Or(parts) => {
            let either = |left: BTreeMap<usize, Range>, right: BTreeMap<usize, Range>| {
                left.into_iter().filter_map(|(column, a)| right.get(&column).map(|b| (column, (a.0.min(b.0), a.1.max(b.1))))).collect()
            };
            parts.iter().map(ranges).reduce(either).expect("there are at least two")
        }
        _ => BTreeMap::new(),
    }
}

/// The columns that can't be null where the condition is true.
fn not_null(expr: &Expr) -> BTreeSet<usize> {
    match &expr.kind {
        ExprKind::And(parts) => parts.iter().flat_map(not_null).collect(),
        ExprKind::Or(parts) => parts.iter().map(not_null).reduce(|a, b| &a & &b).expect("there are at least two"),
        ExprKind::Not(value) => match &value.kind {
            ExprKind::IsNull(value) => value.strict_columns(),
            _ => expr.strict_columns(),
        },
        _ => expr.strict_columns(),
    }
}
