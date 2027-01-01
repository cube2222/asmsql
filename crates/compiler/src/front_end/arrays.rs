//! Arrays with a fixed length, such as `FLOAT[768]`, which are mostly embeddings, and the operators for how far these are from each other.
//!
//! An array is a list whose length was checked when it was made. Only the front end and results know that it's an array, and everything else sees the list.

use super::{
    list_functions,
    types::{self, is_null, long, unless},
    unsupported,
};
use crate::{Comparison, Expr, Result, Type, lists::OfVectors};
use extension::LONGEST_ARRAY;
use sqlparser::{
    ast::{BinaryOperator, DataType, TypeModifier},
    parser::Parser,
    tokenizer::Token,
};

/// The type `FLOAT[768]`, given how it's written.
pub fn with_length(of: Type, len: u64, written: &DataType) -> Result<Type> {
    if !of.is_float() {
        // PostgreSQL ignores the length, but that would hide mistakes.
        return unsupported(format!("the type {written}, because only FLOAT and DOUBLE can have a fixed length. There's {of}[] for any length"));
    }
    if !(1..=LONGEST_ARRAY as u64).contains(&len) {
        return unsupported(format!("the type {written}, because an array has between 1 and {LONGEST_ARRAY} numbers"));
    }
    Ok(Type::array(of, len as u32))
}

/// `vector(768)` and `vector`, as in pgvector.
pub fn vector(written: &DataType) -> Option<Result<Type>> {
    let DataType::Custom(name, arguments) = written else { return None };
    if !name.to_string().eq_ignore_ascii_case("vector") {
        return None;
    }
    Some(match &arguments[..] {
        [] => Ok(Type::list(Type::Float32)),
        [TypeModifier::Number(len, _)] if let Ok(len) = len.parse() => with_length(Type::Float32, len, written),
        _ => unsupported(format!("the type {written}")),
    })
}

/// An array as a list, for everything that works with any length. All others stay what they are.
pub fn as_list(value: Expr) -> Expr {
    if let Type::Array(_) = value.ty { value.without_small() } else { value }
}

/// A list as an array with so many numbers, or something that a list can be made of, such as `'[1, 2.5]'`. If it has another length or nulls, that's an error, or null if `or_null`.
pub fn cast(value: Expr, (of, len): (Type, u32), or_null: bool) -> Result<Expr> {
    let to = Type::array(of, len);
    let known = if let Type::Array((_, len)) = value.ty { Some(*len) } else { None };
    if known.is_some_and(|known| known != len) {
        return if or_null { Ok(Expr::null(to)) } else { unsupported(format!("a cast from {} to {to}, because they have different lengths", value.ty)) };
    }
    let (value, to_list) = (value.without_small(), Type::list(of));
    let list = if or_null { types::try_cast(value, to_list)? } else { types::cast(value, to_list)? };
    if is_null(&list) {
        return Ok(Expr::null(to));
    }
    if known.is_some() {
        return Ok(list.with_small(to));
    }
    // Nulls add a byte, so this is about them as well. And a reader of a file doesn't have to make the list for that.
    let bytes = len as i64 * of.stored().width() as i64;
    let is_wrong = Expr::compare(Comparison::Ne, list_functions::bytes_of_numbers(list.clone()), long(bytes));
    let list = if or_null { Expr::case_if_needed(is_wrong, Expr::null(list.ty), list) } else { unless(is_wrong, &format!("{to} needs exactly {len} numbers, and no nulls"), list)? };
    Ok(list.with_small(to))
}

// ---- Operators ----

/// What they calculate, and whether it's the opposite of that.
pub fn operator(op: &BinaryOperator) -> Option<(OfVectors, bool)> {
    Some(match op {
        BinaryOperator::LtDashGt => (OfVectors::SquaredDistance, false),
        BinaryOperator::Spaceship => (OfVectors::Cosine, true),
        BinaryOperator::Custom(op) if op == "<#>" => (OfVectors::Dot, true),
        BinaryOperator::Custom(op) if op == "<+>" => (OfVectors::Differences, false),
        _ => return None,
    })
}

/// The operator that comes next, and how many tokens it has. The parser doesn't know these as a whole, but they can't be anything else: `a < ->` makes no sense.
pub fn next_operator(parser: &Parser) -> Option<(BinaryOperator, usize)> {
    let token = |number: usize| &parser.peek_nth_token_ref(number).token;
    Some(match (token(0), token(1)) {
        (Token::Spaceship, _) => (BinaryOperator::Spaceship, 1),
        (Token::Lt, Token::Arrow) => (BinaryOperator::LtDashGt, 2),
        (Token::Lt, Token::HashArrow) => (BinaryOperator::Custom("<#>".into()), 2),
        (Token::Lt, Token::Plus) if *token(2) == Token::Gt => (BinaryOperator::Custom("<+>".into()), 3),
        _ => return None,
    })
}
