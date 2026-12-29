//! `ASOF JOIN`, where each row only gets the best one of its matches:
//!
//! ```text
//! trades ASOF JOIN prices ON prices.symbol = trades.symbol AND trades.time >= prices.time     the latest price that isn't later than the trade
//! trades ASOF JOIN prices USING (symbol, time)                                                the same
//! trades ASOF JOIN prices MATCH_CONDITION (trades.time >= prices.time) ON ...                 the same as `ASOF LEFT JOIN`, as in Snowflake
//! ```
//!
//! The condition has a single inequality between both tables, which says what the best match is. All other conditions have to be true for it, too.

use super::{conjuncts, outside::names, unsupported};
use crate::{Arithmetic, BestMatch, Comparison, Expr, ExprKind, JoinKind, Result, TextFunction, TextRange, Type, build::without_offset};
use sqlparser::{
    ast,
    parser::ParserError,
    tokenizer::{Token, TokenWithSpan},
};
use std::collections::BTreeSet;

/// What can come after `ASOF`.
const JOINS: [&str; 7] = ["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "SEMI", "ANTI"];

/// The parser only knows the last kind of these. But it can read `GLOBAL` before any join, which nothing else uses. So that takes the place of `ASOF` in the others.
pub fn with_marks(mut tokens: Vec<TokenWithSpan>) -> std::result::Result<Vec<TokenWithSpan>, ParserError> {
    let words: Vec<(usize, String)> = {
        let word = |token: &Token| match token {
            Token::Word(word) if word.quote_style.is_none() => word.value.to_uppercase(),
            Token::Word(_) => "a name".into(),
            token => token.to_string(),
        };
        tokens.iter().enumerate().filter(|(_, token)| !matches!(token.token, Token::Whitespace(_))).map(|(at, token)| (at, word(&token.token))).collect()
    };
    let is = |at: usize, expected: &[&str]| words.get(at).is_some_and(|(_, word)| expected.contains(&&word[..]));
    // It could also be the name of a table.
    let starts_join = |at: usize| at > 0 && !is(at - 1, &["FROM", "JOIN", ",", "(", ".", "AS"]) && is(at + 1, &JOINS);
    for at in (0..words.len()).filter(|at| starts_join(*at)) {
        if is(at, &["GLOBAL"]) {
            return Err(ParserError::ParserError("`GLOBAL JOIN` isn't supported".into()));
        }
        if is(at, &["ASOF"]) && !has_match_condition(&words[at + 1..]) {
            tokens[words[at].0].token = Token::make_keyword("GLOBAL");
        }
    }
    Ok(tokens)
}

/// For texts that people see.
pub fn without_marks(text: String) -> String {
    if text.contains("GLOBAL ") { JOINS.iter().fold(text, |text, join| text.replace(&format!("GLOBAL {join}"), &format!("ASOF {join}"))) } else { text }
}

/// Whether that comes right after the table that's joined.
fn has_match_condition(words: &[(usize, String)]) -> bool {
    let mut depth = 0;
    for (_, word) in words.iter().skip(1) {
        match &word[..] {
            "(" => depth += 1,
            ")" if depth == 0 => return false,
            ")" => depth -= 1,
            "MATCH_CONDITION" if depth == 0 => return true,
            "ON" | "USING" | "," | ";" | "WHERE" if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

/// Such a join before anything is known about its condition.
pub fn kind(keeps_left: bool, keeps_right: bool) -> JoinKind {
    JoinKind::Best(Box::new(BestMatch { by: Expr::unknown(Type::Boolean), is_largest: false, then: vec![], keeps_left, keeps_right }))
}

fn is_of(expr: &Expr, side: &BTreeSet<usize>) -> bool {
    let columns = expr.column_numbers();
    !columns.is_empty() && columns.is_subset(side)
}

/// If a condition is an inequality between something on the left side and a value of the right one, this returns the latter, and whether it has to be smaller.
fn inequality(condition: &Expr, is_left: impl Fn(&Expr) -> bool, right: &BTreeSet<usize>) -> Option<(Expr, bool)> {
    let ExprKind::Compare { op, left: a, right: b } = &condition.kind else { return None };
    let (own, op) = match (op, is_left(a) && is_of(b, right), is_of(a, right) && is_left(b)) {
        (Comparison::Eq | Comparison::Ne, ..) => return None,
        (op, true, _) => (b, op.swapped()),
        (op, _, true) => (a, *op),
        _ => return None,
    };
    Some(((**own).clone(), matches!(op, Comparison::Lt | Comparison::Le)))
}

/// The same for a text on the right side that's compared with a constant, which is a function of it.
fn inequality_with_text(condition: &Expr, right: &BTreeSet<usize>) -> Option<(Expr, bool)> {
    let ExprKind::OfText { function: TextFunction::Within(TextRange { from, to }), value } = &condition.kind else { return None };
    (from.is_some() != to.is_some() && is_of(value, right)).then(|| ((**value).clone(), to.is_some()))
}

/// All of these in the condition of a join, given the columns of both sides.
fn inequalities(on: Option<&Expr>, [left, right]: [&BTreeSet<usize>; 2]) -> Vec<(Expr, bool)> {
    on.map_or(vec![], Expr::conjuncts).into_iter().filter_map(|condition| inequality(condition, |expr| is_of(expr, left), right)).collect()
}

/// The parts of a condition that compare one name with another. If a name stands for a constant, such as in `(SELECT DATE '2024-01-01' AS day) AS a`, nothing else shows that it's
/// about both tables.
pub fn between_names(condition: &ast::Expr) -> impl Iterator<Item = &ast::Expr> {
    let is_between_names = |condition: &&ast::Expr| matches!(condition, ast::Expr::BinaryOp { left, right, .. } if [left, right].iter().all(|side| !names(side).is_empty()));
    conjuncts(condition).into_iter().filter(is_between_names)
}

/// If one of the inequalities is about this number of the right side, this returns what it compares. That has the same order, and is never null in a row that matches.
pub fn in_range(by: &Expr, on: Option<&Expr>, sides: [&BTreeSet<usize>; 2]) -> Option<Expr> {
    let by = simplest(by);
    inequalities(on, sides).into_iter().map(|(own, _)| own).find(|own| simplest(own) == by)
}

/// A simpler number with the same order, where no two different ones become the same.
fn simplest(expr: &Expr) -> Expr {
    let (expr, _) = without_offset(expr);
    match &expr.kind {
        ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } => match (&left.kind, &right.kind) {
            (_, ExprKind::Constant(1..)) => simplest(left),
            (ExprKind::Constant(1..), _) => simplest(right),
            _ => expr.clone(),
        },
        // A larger float can have all of these.
        ExprKind::FloatOrder(value) if let ExprKind::Convert(value) = &value.kind && matches!(value.ty, Type::Int32 | Type::Float32) => simplest(&value.clone().ordered()),
        _ => expr.clone(),
    }
}

/// Finds the inequality in the condition of a join, given the columns of both sides. Returns the number of the right side by which a match is the best one, and whether that's
/// the largest. `between_names` are the parts of the condition that are [written](between_names) that way.
pub fn best_by(on: Option<&Expr>, [left, right]: [&BTreeSet<usize>; 2], between_names: &[Expr]) -> Result<(Expr, bool)> {
    let mut found = inequalities(on, [left, right]);
    if found.is_empty() {
        // If the row with the constant can be missing, that's one more condition.
        let with_constant = |condition| inequality(condition, |expr| expr.column_numbers().is_empty(), right).or_else(|| inequality_with_text(condition, right));
        found.extend(between_names.iter().flat_map(Expr::conjuncts).filter_map(with_constant));
    }
    let [(by, is_largest)] = &found[..] else {
        let count = if found.is_empty() { "without an inequality" } else { "with several inequalities" };
        return unsupported(format!("an `ASOF JOIN` {count} between both tables. It needs exactly one, such as `a.time >= b.time`"));
    };
    if by.ty.is_text() && by.ty != Type::Text {
        return unsupported(format!("an `ASOF JOIN` by {}", by.ty.name()));
    }
    // Two different moments could be the same in the unit in which they are compared.
    if !by.ty.has_nanos() && by.columns().iter().any(|column| column.ty.has_nanos()) {
        return unsupported("an `ASOF JOIN` where the right side has nanoseconds and the left one doesn't");
    }
    Ok((by.clone(), *is_largest))
}
