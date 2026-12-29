//! A `CASE` whose results are put together becomes a single text, with a `CASE` for each of its parts:
//!
//! ```text
//! CASE WHEN a THEN 'number ' || (x + 1) WHEN b THEN 'number ' || (x + 2) END
//! 'number ' || CASE WHEN a THEN x + 1 WHEN b THEN x + 2 END
//! ```
//!
//! Otherwise, each result is a text of its own, which is made for all rows, and [repeats](super::needed) all of the conditions before it for whatever can fail. So
//! the size grows with the square of how many results there are.
//!
//! The results can have different parts. Then some of them are empty, or a number that may be missing.

use crate::{Expr, ExprKind, Type};

/// A part of a text.
#[derive(Clone)]
enum Part {
    Text(Expr),
    Number(Expr),
    /// Nothing if it's null, and not a reason for the text to be null.
    Optional(Expr),
    /// Null or an empty text, so it only says whether all of the text is null.
    Empty(Expr),
}

/// The same part of all results.
struct Slot {
    /// The type of the numbers, or `None` for text.
    number: Option<Type>,
    /// What it is in each of the results, if that has such a part.
    of: Vec<Option<Part>>,
}

fn empty() -> Expr {
    Expr::text(b"")
}

/// Null if the condition is true, and otherwise an empty text.
fn null_if(condition: Expr) -> Expr {
    Expr::case(condition, Expr::null(Type::Text), empty())
}

fn is_only_about_null(text: &Expr) -> bool {
    match &text.kind {
        ExprKind::Case { then, otherwise, .. } => is_only_about_null(then) && is_only_about_null(otherwise),
        ExprKind::Text(text) => text.bytes().is_empty(),
        kind => *kind == ExprKind::Null,
    }
}

/// The parts of a text, also if it's a `CASE` itself. `None` if something in it still needs all of the conditions around it.
fn parts_of(value: &Expr) -> Option<Vec<Part>> {
    match &value.kind {
        ExprKind::Concat(parts) => Some(parts.iter().map(parts_of).collect::<Option<Vec<_>>>()?.concat()),
        ExprKind::Case { then, .. } if let ExprKind::Concat(parts) = &then.kind && let [number] = &parts[..] && *value == optional(number.clone()) => {
            (!number.repeats_conditions()).then(|| vec![Part::Optional(number.clone())])
        }
        _ if !value.repeats_conditions() => Some(vec![match value.kind {
            _ if !value.ty.is_text() => Part::Number(value.clone()),
            ExprKind::Case { .. } if is_only_about_null(value) => Part::Empty(value.clone()),
            ExprKind::Padded { .. } | ExprKind::InBits { .. } => Part::Text(Expr::concat(vec![value.clone()])),
            _ if value.ty != Type::Text => Part::Text(value.clone().as_text(Type::Text)),
            _ => Part::Text(value.clone()),
        }]),
        ExprKind::Case { .. } if value.ty.is_text() => {
            let (mut cases, mut rest) = (vec![], value);
            while let ExprKind::Case { condition, then, otherwise } = &rest.kind {
                cases.push(((**condition).clone(), (**then).clone()));
                rest = otherwise;
            }
            put_together(&cases, rest)
        }
        _ => None,
    }
}

/// The number as text, or nothing if it's null.
fn optional(number: Expr) -> Expr {
    Expr::case(number.clone().is_present(), Expr::concat(vec![number]), empty())
}

/// The first one whose condition is true. Those that are the same as what comes after them don't need theirs.
fn pick(cases: &[(Expr, Expr)], values: Vec<Expr>) -> Expr {
    let mut values = values.into_iter().rev();
    let last = values.next().expect("there's the last one");
    cases.iter().rev().zip(values).fold(last, |rest, ((condition, _), value)| if value == rest { rest } else { Expr::case(condition.clone(), value, rest) })
}

/// The same number where this result is picked, because that's what some of the conditions around it may ask for.
fn without_known(mut number: &Expr, cases: &[(Expr, Expr)], result: usize) -> Expr {
    while let ExprKind::Case { condition, then, otherwise } = &number.kind {
        number = match cases.iter().take(result + 1).rposition(|(known, _)| known == &**condition) {
            Some(known) if known == result => then,
            Some(_) => otherwise,
            None => break,
        };
    }
    number.clone()
}

/// The parts of the first of these values whose condition is true, or of the last one.
fn put_together(cases: &[(Expr, Expr)], otherwise: &Expr) -> Option<Vec<Part>> {
    // Text in a condition is made for all rows as well.
    if cases.iter().any(|(condition, _)| condition.repeats_conditions()) {
        return None;
    }
    let values: Vec<&Expr> = cases.iter().map(|(_, value)| value).chain([otherwise]).collect();
    // For each of the results: whether it's null in any case, and what else says that it is.
    let is_null: Vec<bool> = values.iter().map(|value| value.kind == ExprKind::Null).collect();
    let mut nulls: Vec<Option<Expr>> = vec![None; values.len()];
    let mut slots: Vec<Slot> = vec![];
    for (result, value) in values.iter().enumerate().filter(|(result, _)| !is_null[*result]) {
        let mut next = 0;
        for part in parts_of(value)? {
            let part = match part {
                Part::Number(number) => Part::Number(without_known(&number, cases, result)),
                Part::Optional(number) => Part::Optional(without_known(&number, cases, result)),
                _ => part,
            };
            let number = match &part {
                Part::Empty(text) => {
                    // Null if one of them is.
                    nulls[result] = Some(nulls[result].take().map_or_else(|| text.clone(), |other| Expr::case(other.is_null(), Expr::null(Type::Text), text.clone())));
                    continue;
                }
                Part::Text(_) => None,
                Part::Number(number) | Part::Optional(number) => Some(number.ty),
            };
            let at = (next..slots.len()).find(|at| slots[*at].number == number).unwrap_or_else(|| {
                slots.push(Slot { number, of: vec![None; values.len()] });
                slots.len() - 1
            });
            slots[at].of[result] = Some(part);
            next = at + 1;
        }
    }
    let mut parts = vec![];
    // Whether one of the parts is null where the text is.
    let mut shows_null = false;
    for Slot { number, of } in slots {
        let Some(ty) = number else {
            let text = |(part, is_null)| match part {
                Some(Part::Text(text)) => text,
                _ if is_null => Expr::null(Type::Text),
                _ => empty(),
            };
            parts.push(Part::Text(pick(cases, of.into_iter().zip(is_null.iter().copied()).map(text).collect())));
            shows_null = true;
            continue;
        };
        let is_optional = of.iter().zip(&is_null).any(|(part, is_null)| !is_null && !matches!(part, Some(Part::Number(_))));
        let numbers: Vec<Expr> = of.iter().map(|part| if let Some(Part::Number(number) | Part::Optional(number)) = part { number.clone() } else { Expr::null(ty) }).collect();
        if is_optional {
            for (part, null) in of.into_iter().zip(&mut nulls) {
                if let Some(Part::Number(number)) = part {
                    let this = number.is_null();
                    *null = Some(null.take().map_or_else(|| null_if(this.clone()), |other| Expr::case(this.clone(), Expr::null(Type::Text), other)));
                }
            }
            parts.push(Part::Optional(pick(cases, numbers)));
        } else {
            parts.push(Part::Number(pick(cases, numbers)));
            shows_null = true;
        }
    }
    if nulls.iter().any(Option::is_some) || !shows_null {
        let null = |(null, is_null): (Option<Expr>, bool)| if is_null { Expr::null(Type::Text) } else { null.unwrap_or_else(empty) };
        parts.push(Part::Empty(pick(cases, nulls.into_iter().zip(is_null).map(null).collect())));
    }
    Some(parts)
}

impl Expr {
    /// The first of these values whose condition is true, or the last one, as a single text. `None` if that's not possible, or not worth it: if nothing in the values can
    /// fail, or only one of them is put together, they don't repeat much.
    pub fn choice(cases: &[(Expr, Expr)], otherwise: &Expr) -> Option<Expr> {
        let values = || cases.iter().map(|(_, value)| value).chain([otherwise]);
        let is_put_together = |value: &&Expr| matches!(value.kind, ExprKind::Concat(_) | ExprKind::Case { .. }) && value.has_made();
        if otherwise.ty != Type::Text || !values().any(Expr::repeats_conditions) || values().filter(is_put_together).count() < 2 {
            return None;
        }
        let parts = put_together(cases, otherwise)?;
        let part = |part| match part {
            Part::Text(expr) | Part::Number(expr) | Part::Empty(expr) => expr,
            Part::Optional(number) => optional(number),
        };
        Some(Expr::concat(parts.into_iter().map(part).collect())).filter(|text| !text.is_too_large())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Arithmetic, Comparison};

    fn number(number: i64) -> Expr {
        Expr::constant(number, Type::Int32)
    }

    fn plus(column: usize, value: i64) -> Expr {
        Expr::arithmetic(Arithmetic::Add, Expr::column(column, Type::Int32), number(value), Type::Int32)
    }

    /// `CASE x WHEN 1 THEN result(1) WHEN 2 THEN result(2) ...`
    fn cases(count: i64, result: &dyn Fn(i64) -> Expr) -> Vec<(Expr, Expr)> {
        (1..=count).map(|i| (Expr::compare(Comparison::Eq, Expr::column(0, Type::Int32), number(i)), result(i))).collect()
    }

    fn size(expr: &Expr) -> usize {
        1 + expr.parts().into_iter().map(size).sum::<usize>()
    }

    #[test]
    fn no_condition_is_repeated() {
        let text = |part: &str, value: Expr| Expr::concat(vec![Expr::text(part.as_bytes()), value]);
        let simple = |i: i64| text("number ", plus(0, i));
        // Only some have a number, or a second one. Or there's another `CASE` in them, with one or two texts that are put together.
        let different = |i: i64| match i % 4 {
            0 => Expr::null(Type::Text),
            1 => Expr::text(b"none"),
            2 => Expr::concat(vec![plus(1, i), Expr::text(b" of "), plus(0, i)]),
            _ => simple(i),
        };
        let nested = |inner: Expr| move |i: i64| Expr::case_if_needed(Expr::compare(Comparison::Lt, Expr::column(1, Type::Int32), number(i)), text("a", plus(1, i)), inner.clone());
        let (one, two) = (nested(Expr::text(b"b")), |i: i64| {
            let condition = Expr::compare(Comparison::Lt, Expr::column(1, Type::Int32), number(i));
            Expr::choice(&[(condition, text("a", plus(1, i)))], &text("b", plus(0, i))).unwrap()
        });
        let results: [(&str, &dyn Fn(i64) -> Expr); 4] = [("simple", &simple), ("different", &different), ("nested, one", &one), ("nested, two", &two)];
        for (name, result) in results {
            for otherwise in [Expr::null(Type::Text), Expr::text(b"none"), text("other ", plus(1, 0))] {
                let of = |count: i64| size(&Expr::choice(&cases(count, result), &otherwise).unwrap());
                let (few, many) = (of(20), of(200));
                assert!(many < 11 * few, "{name}: {few} parts for 20, and {many} for 200");
            }
        }
    }

    /// Without anything that can fail, or with a single text that's put together, there's not much to repeat.
    #[test]
    fn what_stays_as_it_is() {
        let text = |value: Expr| Expr::concat(vec![Expr::text(b"number "), value]);
        let of_column = |_| text(Expr::column(1, Type::Int32));
        assert!(Expr::choice(&cases(5, &of_column), &Expr::text(b"none")).is_none());
        assert!(Expr::choice(&cases(5, &|i| if i == 2 { text(plus(0, i)) } else { Expr::text(b"another") }), &Expr::text(b"none")).is_none());
        assert!(Expr::choice(&cases(5, &|i| plus(0, i)), &number(0)).is_none());
        assert!(Expr::choice(&cases(5, &|i| text(plus(0, i))), &Expr::text(b"none")).is_some());
    }
}
