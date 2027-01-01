//! What follows from the filter: which parts of the table can be skipped, and what's known about the
//! columns of the rows that pass.

use crate::{Bounds, Comparison, Condition, Expr, ExprKind, Facts, Hints, KeyCondition, NullCondition, TextCondition, TextFunction, TextKeyCondition, TextRange, Type};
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

/// The same for columns that have to be null, or mustn't be.
pub fn null_conditions(filter: &[Expr], input: &dyn Fn(usize) -> Bounds) -> Vec<NullCondition> {
    filter.iter().take_while(|expr| !expr.can_fail(input)).filter_map(about_null).collect()
}

fn about_null(expr: &Expr) -> Option<NullCondition> {
    let (value, is_null) = match &expr.kind {
        ExprKind::IsNull(value) => (value, true),
        ExprKind::Not(inner) if let ExprKind::IsNull(value) = &inner.kind => (value, false),
        _ => return None,
    };
    if let ExprKind::Column(column) = value.kind { Some(NullCondition { column, is_null }) } else { None }
}

/// With more values than this in a `NOT IN`, there would be too many conditions.
const MOST_OTHERS: usize = 100;

/// The same as a part of a filter, as conditions of single columns that somebody else can check. Nothing is left over, and nothing is only true because of others. `None` if that's not possible, or if
/// it could fail.
pub fn exactly(expr: &Expr, input: &dyn Fn(usize) -> Bounds) -> Option<Hints> {
    let mut all = Hints::default();
    (!expr.can_fail(input) && add_all(expr, &mut all)).then_some(all)
}

/// All that has to be true for each row that passes these parts of a filter. It can also be true for others.
pub fn hints_of(filter: &[Expr], input: &dyn Fn(usize) -> Bounds) -> Hints {
    Hints {
        conditions: conditions(filter, input),
        text_conditions: text_conditions(filter, input),
        key_conditions: key_conditions(filter, input),
        text_key_conditions: text_key_conditions(filter, input),
        null_conditions: null_conditions(filter, input),
        ..Hints::default()
    }
}

/// Adds a condition that's exactly the same as this one, if there is any.
fn add_all(expr: &Expr, to: &mut Hints) -> bool {
    let equal = |column: usize, constant: i64| Condition { column, op: Comparison::Eq, constant };
    if let Some(condition) = comparison(expr) {
        to.conditions.push(condition);
        return true;
    }
    if let Some(condition) = about_null(expr) {
        to.null_conditions.push(condition);
        return true;
    }
    if let Some((column, (range, true))) = text_range(expr) {
        to.text_conditions.push(TextCondition { column, range, negated: false });
        return true;
    }
    match &expr.kind {
        ExprKind::Constant(1) => {}
        // Nothing passes, so it can be said about any column.
        ExprKind::Constant(0) | ExprKind::Null => to.conditions.push(Condition { column: 0, op: Comparison::Lt, constant: i64::MIN }),
        ExprKind::Column(number) => to.conditions.push(equal(*number, 1)),
        ExprKind::In { value, list } if let Some(column) = column(value) => to.key_conditions.push(KeyCondition { column, numbers: list.clone() }),
        ExprKind::OfText { function: TextFunction::In(list), value } if let ExprKind::Column(column) = value.kind => {
            let texts: BTreeSet<Arc<[u8]>> = list.texts().iter().cloned().collect();
            to.text_key_conditions.push(TextKeyCondition { column, texts: texts.into_iter().collect() });
        }
        ExprKind::And(parts) => return parts.iter().all(|part| add_all(part, to)),
        ExprKind::Not(inner) => match &inner.kind {
            ExprKind::Column(number) => to.conditions.push(equal(*number, 0)),
            ExprKind::In { value, list } if list.len() <= MOST_OTHERS && let Some(column) = column(value) => {
                to.conditions.extend(list.iter().map(|constant| Condition { column, op: Comparison::Ne, constant: *constant }));
            }
            ExprKind::OfText { function: TextFunction::In(list), value } if list.texts().len() <= MOST_OTHERS && let ExprKind::Column(column) = value.kind => {
                to.text_conditions.extend(list.texts().iter().map(|text| TextCondition { column, range: TextRange::only(text), negated: true }));
            }
            _ => match text_range(inner) {
                Some((column, (range, true))) => to.text_conditions.push(TextCondition { column, range, negated: true }),
                _ => return false,
            },
        },
        _ => return false,
    }
    true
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, Schema, optimizer::tests::optimized};

    const COLUMNS: [(&str, Type); 6] = [("k", Type::Int64), ("n", Type::Int32), ("s", Type::Text), ("d", Type::Decimal { digits: 10, scale: 2 }), ("b", Type::Boolean), ("day", Type::Date)];

    /// Conditions about one table, and whether they can be taken apart.
    const CONDITIONS: [(&str, bool); 44] = [
        ("k = 5", true),
        ("k <> 5", true),
        ("5 < k", true),
        ("k BETWEEN 3 AND 7", true),
        ("NOT k < 6", true),
        ("k IN (3, 5, 9)", true),
        ("k NOT IN (3, 5, 9)", true),
        ("k = 3 OR k = 9", true),
        ("k IS NULL", true),
        ("k IS NOT NULL", true),
        ("k > 9223372036854775807", true),
        ("k = 5.5", true),
        ("n = 5000000000", true),
        ("n >= 5", true),
        ("s = 'ab'", true),
        ("s <> 'ab'", true),
        ("s < 'b'", true),
        ("s >= 'ab'", true),
        ("s BETWEEN 'a' AND 'b'", true),
        ("s LIKE 'ab%'", true),
        ("s NOT LIKE 'ab%'", true),
        ("s LIKE 'ab'", true),
        ("s IN ('ab', '', 'x')", true),
        ("s NOT IN ('ab', '', 'x')", true),
        ("s IS NULL", true),
        ("s IS NOT NULL", true),
        ("d > 1.5", true),
        ("d <= 1.505", true),
        ("d IN (1.5, 2)", true),
        ("b", true),
        ("NOT b", true),
        ("b IS NOT TRUE", false),
        ("day >= DATE '2024-01-01'", true),
        ("day < TIMESTAMP '2024-01-01 12:00'", true),
        ("day IS NULL", true),
        ("k + 1 = 5", true),
        ("k * 2 = 10", true),
        // Something is left over for these, or there's no such condition.
        ("k % 2 = 1", false),
        ("k = n", false),
        ("k = 5 OR n = 5", false),
        ("k = 5 OR k IS NULL", false),
        ("s LIKE 'a%b'", false),
        ("s LIKE '%b'", false),
        ("length(s) = 2", false),
    ];

    fn rows() -> Vec<[Option<Expr>; 6]> {
        let number = |ty: Type, numbers: &[i64]| -> Vec<Option<Expr>> { numbers.iter().map(|number| Some(Expr::constant(*number, ty))).chain([None]).collect() };
        let values = [
            number(Type::Int64, &[5, 3, 7, 9, 6, 4, i64::MAX, i64::MIN]),
            number(Type::Int32, &[5, -5, i32::MAX as i64]),
            [&b"ab"[..], b"abc", b"a", b"b", b"", b"x", b"aab", b"zb"].iter().map(|text| Some(Expr::text(text))).chain([None]).collect(),
            number(COLUMNS[3].1, &[150, 151, 200, -150]),
            number(Type::Boolean, &[0, 1]),
            number(Type::Date, &[19723, 19722, 0]),
        ];
        // Each value of a column comes with many different ones of the others.
        (0..360).map(|row| std::array::from_fn(|column| values[column][(row / [1, 3, 2, 5, 7, 4][column] + row * column) % values[column].len()].clone())).collect()
    }

    /// Whether a condition is true for a row, or `None` if it's null. Nothing in these has a null as its value if none of its columns has one.
    fn value_of(expr: &Expr, row: &[Option<Expr>; 6]) -> Option<bool> {
        let has_null = |expr: &Expr| expr.column_numbers().iter().any(|column| row[*column].is_none());
        match &expr.kind {
            ExprKind::And(parts) => parts.iter().map(|part| value_of(part, row)).reduce(|a, b| if a == Some(false) || b == Some(false) { Some(false) } else { a.and(b) }).unwrap(),
            ExprKind::Or(parts) => parts.iter().map(|part| value_of(part, row)).reduce(|a, b| if a == Some(true) || b == Some(true) { Some(true) } else { a.and(b) }).unwrap(),
            ExprKind::Not(inner) => value_of(inner, row).map(|value| !value),
            ExprKind::IsNull(inner) => Some(has_null(inner)),
            _ if has_null(expr) => None,
            ExprKind::In { value, list } => Some(list.contains(&number_of(value, row))),
            ExprKind::Compare { op, left, right } if !left.ty.is_text() => Some(op.holds(number_of(left, row), number_of(right, row))),
            _ => Some(number_of(expr, row) != 0),
        }
    }

    fn number_of(expr: &Expr, row: &[Option<Expr>; 6]) -> i64 {
        if let ExprKind::Arithmetic { op, left, right } = &expr.kind {
            return op.apply(number_of(left, row), number_of(right, row)) as i64;
        }
        match expr.with_columns(&|column| row[column].clone().expect("none is null")).simplified(&|_| Bounds::UNKNOWN).kind {
            ExprKind::Constant(number) => number,
            other => panic!("{expr:?} isn't known for {row:?}: {other:?}"),
        }
    }

    fn holds(conditions: &Hints, row: &[Option<Expr>; 6]) -> bool {
        let number = |column: usize| row[column].as_ref().map(|value| if let ExprKind::Constant(number) = value.kind { number } else { panic!("{value:?}") });
        let text = |column: usize| row[column].as_ref().map(|value| if let ExprKind::Text(text) = &value.kind { text.bytes().to_vec() } else { panic!("{value:?}") });
        let nothing = |condition: &Condition| (condition.op, condition.constant) == (Comparison::Lt, i64::MIN);
        conditions.conditions.iter().all(|condition| !nothing(condition) && number(condition.column).is_some_and(|number| condition.op.holds(number, condition.constant)))
            && conditions.key_conditions.iter().all(|condition| number(condition.column).is_some_and(|number| condition.numbers.contains(&number)))
            && conditions.text_conditions.iter().all(|condition| text(condition.column).is_some_and(|text| condition.range.contains(&text) != condition.negated))
            && conditions.text_key_conditions.iter().all(|condition| text(condition.column).is_some_and(|text| condition.texts.iter().any(|other| **other == *text)))
            && conditions.null_conditions.iter().all(|condition| row[condition.column].is_none() == condition.is_null)
    }

    /// If a filter can be taken apart, the parts are true for the same rows. All pairs of conditions are tried, because one can make another one simpler.
    #[test]
    fn nothing_is_left_over() {
        let (rows, facts) = (rows(), Facts::exact(100, COLUMNS.iter().map(|(_, ty)| Column::any(*ty, true)).collect()));
        let before = |column: usize| facts.of(column);
        let (mut passed, mut others) = (0, vec![]);
        for (number, (first, is_possible)) in CONDITIONS.iter().enumerate() {
            for (other, also_possible) in CONDITIONS[number..].iter() {
                let sql = if first == other { first.to_string() } else { format!("({first}) AND ({other})") };
                let program = optimized(&format!("SELECT count(*) FROM t WHERE {sql}"), |_| Schema::new(COLUMNS.map(|(name, _)| name), facts.clone()));
                let predicate = program.queries[program.root].plan.operators().into_iter().find_map(|plan| if let crate::Plan::Filter { predicate, .. } = plan { Some(predicate.clone()) } else { None });
                // Some of them exclude each other, so there's no filter anymore.
                let Some(predicate) = predicate else { continue };
                let (mut conditions, mut left) = (Hints::default(), vec![]);
                for part in conjuncts(&predicate, &before).concat() {
                    match exactly(&part, &before) {
                        Some(exact) => conditions.add_conditions(exact),
                        None => left.push(part),
                    }
                }
                if first == other && left.is_empty() != *is_possible {
                    others.push((sql.clone(), predicate.clone()));
                }
                assert!(left.is_empty() || !is_possible || !also_possible, "{sql}: {predicate:?}");
                let hints = hints_of(&left, &before);
                for row in &rows {
                    let expected = value_of(&predicate, row) == Some(true);
                    passed += expected as usize;
                    assert_eq!(holds(&conditions, row) && left.iter().all(|part| value_of(part, row) == Some(true)), expected, "{sql} for {row:?} with {conditions:?} and {left:?}");
                    assert!(!expected || holds(&hints, row), "{sql} for {row:?} with {hints:?}");
                }
            }
        }
        assert!(others.is_empty(), "the other way around: {others:#?}");
        assert!(passed > 1000, "{passed}");
    }
}
