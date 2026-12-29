//! Functions of texts that hardly need anything from the rest of the front end.

use super::{
    expression::{Scope, constant_text, integer, invalid, is_null, like, of_regex, of_text, text, whole_number},
    lists,
    running_texts::PART_OF_TEXT,
    types::{self, calculation, either, long, unless},
    unsupported,
};
use crate::{Arithmetic, CalculatedLike, CalculatedRegex, Comparison, DigestKind, Encoding, Expr, NumberForm, Regex, Result, RowFunction, SEPARATOR, TextFunction, Type};
use sqlparser::ast;

/// `None` if there's no function with this name here.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let of = |function: TextFunction, value: &ast::Expr, scope: &mut dyn Scope| of_text(expr, function, value, scope);
    Some(match (name, arguments) {
        ("ascii", [value]) => of(TextFunction::CodePoint, value, scope),
        ("bit_length", [value]) => of(TextFunction::Length, value, scope).map(|bytes| calculation(Arithmetic::Multiply, bytes, long(8), Type::Int64)),
        // In bytes.
        ("strlen" | "octet_length", [value]) => of(TextFunction::Length, value, scope),
        ("md5", [value]) => of(TextFunction::Digest(DigestKind::Md5), value, scope),
        ("sha224", [value]) => of(TextFunction::Digest(DigestKind::Sha224), value, scope),
        ("sha256", [value]) => of(TextFunction::Digest(DigestKind::Sha256), value, scope),
        ("sha384", [value]) => of(TextFunction::Digest(DigestKind::Sha384), value, scope),
        ("sha512", [value]) => of(TextFunction::Digest(DigestKind::Sha512), value, scope),
        ("levenshtein", [first, second]) => [first, second].map(|value| text(expr, value, scope)).into_iter().collect::<Result<_>>().map(|texts| Expr::of_row(RowFunction::Levenshtein, texts)),
        ("encode", [value, encoding]) => encoding_of(expr, encoding).and_then(|encoding| encoded(expr, value, encoding, scope)),
        ("decode", [value, encoding]) => encoding_of(expr, encoding).and_then(|encoding| decoded(text(expr, value, scope)?, encoding)),
        ("to_base64" | "base64", [value]) => encoded(expr, value, Encoding::Base64, scope),
        ("from_base64", [value]) => text(expr, value, scope).and_then(|value| decoded(value, Encoding::Base64)),
        ("unhex" | "from_hex", [value]) => text(expr, value, scope).and_then(|value| decoded(value, Encoding::Hex)),
        ("regexp_count", [value, pattern, others @ ..]) if others.len() <= 2 => counted(expr, value, pattern, others, scope),
        ("regexp_split_to_array" | "regexp_split" | "string_split_regex" | "str_split_regex", [value, pattern, options @ ..]) if options.len() <= 1 => split(expr, value, pattern, options.first(), scope),
        (name, [value, from, to]) if name.trim_matches('"') == PART_OF_TEXT => {
            text(expr, value, scope).and_then(|value| Ok(Expr::of_row(RowFunction::Part, vec![value, whole_number(expr, from, scope)?, whole_number(expr, to, scope)?])))
        }
        ("version", []) => Ok(Expr::text(concat!("sqlasm ", env!("CARGO_PKG_VERSION")).as_bytes())),
        ("chr", [number]) => whole_number(expr, number, scope).and_then(character),
        ("translate", [value, from, to]) => translated(expr, [value, from, to], scope),
        ("overlay", [value, new, start, len @ ..]) if len.len() <= 1 => overlaid(expr, [value, new, start], len.first(), scope),
        _ => return None,
    })
}

/// The character with a number. There's none for the halves of a pair in UTF-16, and 0 isn't allowed in PostgreSQL.
fn character(number: Expr) -> Result<Expr> {
    let is = |op, limit: i64| Expr::compare(op, number.clone(), long(limit));
    let is_half = is(Comparison::Ge, 0xd800).and(is(Comparison::Le, 0xdfff));
    let is_wrong = is(Comparison::Le, 0).or(is(Comparison::Gt, char::MAX as i64)).or(is_half);
    unless(is_wrong, "there's no character with this number", Expr::in_form(number, NumberForm::Character))
}

/// `starts_with` and its relatives.
pub fn contains(expr: &ast::Expr, texts: [&ast::Expr; 2], [at_start, at_end]: [bool; 2], scope: &mut dyn Scope) -> Result<Expr> {
    let texts = texts.map(|value| text(expr, value, scope)).into_iter().collect::<Result<_>>()?;
    Ok(Expr::of_row(RowFunction::Like(CalculatedLike::containing(at_start, at_end)), texts))
}

fn encoding_of(expr: &ast::Expr, name: &ast::Expr) -> Result<Encoding> {
    constant_text(name).and_then(|name| Encoding::new(&name)).map_or_else(|| unsupported(format!("`{expr}`. There's `base64` and `hex`")), Ok)
}

fn encoded(expr: &ast::Expr, value: &ast::Expr, encoding: Encoding, scope: &mut dyn Scope) -> Result<Expr> {
    // In PostgreSQL, digests are bytes, and people get their digits in this way. Here, they have them already.
    let is_digest = matches!(value, ast::Expr::Function(function) if ["sha224", "sha256", "sha384", "sha512"].iter().any(|name| function.name.to_string().eq_ignore_ascii_case(name)));
    let value = text(expr, value, scope)?;
    Ok(match (is_digest, encoding) {
        (true, Encoding::Hex) => value,
        (true, _) => Expr::of_text(TextFunction::Encode(encoding), Expr::of_text(TextFunction::Decode(Encoding::Hex), value)),
        _ => Expr::of_text(TextFunction::Encode(encoding), value),
    })
}

fn decoded(value: Expr, encoding: Encoding) -> Result<Expr> {
    let is_wrong = Expr::of_text(TextFunction::IsEncoded(encoding), value.clone()).negated();
    let error = if encoding == Encoding::Base64 { "a text isn't valid base64" } else { "a text doesn't only have pairs of hexadecimal digits" };
    unless(is_wrong, error, Expr::of_text(TextFunction::Decode(encoding), value))
}

/// Something that's made from all matches of a constant pattern.
fn of_all_matches(expr: &ast::Expr, value: Expr, pattern: &ast::Expr, options: Option<&ast::Expr>, regex: fn(&str, &str) -> std::result::Result<Regex, String>) -> Result<Expr> {
    let Some(pattern) = constant_text(pattern) else { return unsupported(format!("`{expr}`, because the pattern isn't a constant")) };
    let Some(options) = options.map_or(Some(String::new()), constant_text) else { return unsupported(format!("`{expr}`, because the options aren't constant")) };
    let regex = regex(&pattern, &options).or_else(|reason| invalid(&pattern, reason))?;
    Ok(Expr::of_text(TextFunction::Regex(regex.into()), value))
}

/// `regexp_count(value, pattern, start, options)`
fn counted(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, others: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    if others.first().is_some_and(|start| integer(start) != Some(1)) {
        return unsupported(format!("`{expr}`, because it only starts at the first character"));
    }
    of_all_matches(expr, text(expr, value, scope)?, pattern, others.get(1), Regex::count)
}

/// `regexp_split_to_array`: the texts between the matches of a pattern. There's always at least one.
fn split(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, options: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    let value = text(expr, value, scope)?;
    let separated = of_all_matches(expr, value.clone(), pattern, options, Regex::separate)?;
    let is_empty = Expr::of_text(TextFunction::Equals(b"".as_slice().into()), value);
    let parts = lists::of_string(separated, Some(&[SEPARATOR]), None);
    Ok(Expr::case(is_empty, lists::make(vec![Expr::text(b"")])?, parts))
}

fn translated(expr: &ast::Expr, values: [&ast::Expr; 3], scope: &mut dyn Scope) -> Result<Expr> {
    Ok(Expr::of_row(RowFunction::Translate, values.into_iter().map(|value| text(expr, value, scope)).collect::<Result<_>>()?))
}

/// `overlay(value PLACING new FROM start FOR len)`: the same text with another one in place of a part. If there's no length, it's as long as the new part.
pub fn overlaid(expr: &ast::Expr, [value, new, start]: [&ast::Expr; 3], len: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    let (value, new, start) = (text(expr, value, scope)?, text(expr, new, scope)?, whole_number(expr, start, scope)?);
    let len = len.map_or_else(|| Ok(Expr::of_text(TextFunction::Characters, new.clone())), |len| whole_number(expr, len, scope))?;
    // No text is as long as that, and nothing overflows with it.
    let within = |number: Expr| {
        let [least, most] = [long(-(u32::MAX as i64)), long(u32::MAX as i64)];
        let number = either(Expr::compare(Comparison::Gt, number.clone(), most.clone()), most, number);
        either(Expr::compare(Comparison::Lt, number.clone(), least.clone()), least, number)
    };
    let is_before = Expr::compare(Comparison::Lt, start.clone(), long(1));
    let from = calculation(Arithmetic::Subtract, within(start), long(1), Type::Int64);
    let to = calculation(Arithmetic::Add, from.clone(), within(len), Type::Int64);
    let part = |from: Expr, to: Expr| Expr::of_row(RowFunction::Substring, vec![value.clone(), from, to]);
    let result = types::concat(vec![part(long(0), from), new, part(to, long(RowFunction::NO_END))])?;
    unless(is_before, "the first character of `overlay` has the number 1", result)
}

/// `value SIMILAR TO pattern`
pub fn similar(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, escape: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    let special = |char: char| "|*+?{}()[]".contains(char);
    if constant_text(pattern).is_some_and(|pattern| !pattern.contains(special)) || escape.is_some_and(is_null) {
        return like(expr, value, pattern, escape, false, scope);
    }
    let escape = match escape.map(constant_text) {
        None => Some('\\'),
        Some(Some(text)) if text.chars().count() <= 1 => text.chars().next(),
        _ => return unsupported(format!("`{expr}`, because the escape character isn't a single constant one")),
    };
    of_regex(expr, value, &[pattern], Ok(CalculatedRegex::similar(escape)), scope)
}
