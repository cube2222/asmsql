//! Functions of texts that hardly need anything from the rest of the front end.

use super::{
    blobs,
    expression::{Scope, constant_text, integer, invalid, is_null, like, of_regex, of_text, text, unnamed_arguments, whole_number},
    lists, patterns,
    running_texts::PART_OF_TEXT,
    types::{self, calculation, either, long, unless},
    unsupported,
};
use crate::{Arithmetic, CalculatedLike, CalculatedRegex, Comparison, DigestKind, Encoding, Expr, MISSING, NO_MATCH, NumberForm, Regex, Result, RowFunction, SEPARATOR, TextFunction, Type};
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
        ("sha1", [value]) => of(TextFunction::Digest(DigestKind::Sha1), value, scope),
        ("sha224", [value]) => of(TextFunction::Digest(DigestKind::Sha224), value, scope),
        ("sha256", [value]) => of(TextFunction::Digest(DigestKind::Sha256), value, scope),
        ("sha384", [value]) => of(TextFunction::Digest(DigestKind::Sha384), value, scope),
        ("sha512", [value]) => of(TextFunction::Digest(DigestKind::Sha512), value, scope),
        ("glob", [value, pattern]) if let Some(pattern) = constant_text(pattern) => text(expr, value, scope).and_then(|value| patterns::glob(expr, value, &pattern)),
        ("glob", [_, pattern]) if is_null(pattern) => Ok(Expr::null(Type::Boolean)),
        ("glob", [_, _]) => unsupported(format!("`{expr}`, because its pattern isn't a constant")),
        ("levenshtein", [first, second]) => [first, second].map(|value| text(expr, value, scope)).into_iter().collect::<Result<_>>().map(|texts| Expr::of_row(RowFunction::Levenshtein, texts)),
        // With a single argument, both are the ones of DuckDB.
        ("encode", [value]) => text(expr, value, scope).map(|value| value.as_text(Type::Blob)),
        ("convert_to", [value, encoding]) if blobs::is_utf8(encoding) => text(expr, value, scope).map(|value| value.as_text(Type::Blob)),
        ("decode", [value]) => blobs::expected(expr, value, scope).and_then(|value| blobs::characters(value, false)),
        ("convert_from", [value, encoding]) if blobs::is_utf8(encoding) => blobs::expected(expr, value, scope).and_then(|value| blobs::characters(value, false)),
        (blobs::TRY_DECODE, [value]) => blobs::expected(expr, value, scope).and_then(|value| blobs::characters(value, true)),
        ("encode", [value, encoding]) => encoding_of(expr, encoding).and_then(|encoding| encoded(expr, value, encoding, scope)),
        ("decode", [value, encoding]) => encoding_of(expr, encoding).and_then(|encoding| decoded(text(expr, value, scope)?, encoding)),
        ("to_base64" | "base64", [value]) => encoded(expr, value, Encoding::Base64, scope),
        ("from_base64", [value]) => text(expr, value, scope).and_then(|value| decoded(value, Encoding::Base64)),
        ("unhex" | "from_hex", [value]) => text(expr, value, scope).and_then(|value| decoded(value, Encoding::Hex)),
        ("regexp_match", [value, pattern, options @ ..]) if let Some(options) = constant_options(options) => captured(expr, value, pattern, &options, scope),
        ("regexp_extract_all", [value, pattern, others @ ..]) if others.len() <= 2 => extracted_from_all(expr, value, pattern, others, scope),
        ("regexp_substr", [value, pattern, others @ ..]) => found(expr, value, pattern, others, scope),
        ("regexp_count", [value, pattern, others @ ..]) if others.len() <= 2 => counted(expr, value, pattern, others, scope),
        ("regexp_split_to_array" | "regexp_split" | "string_split_regex" | "str_split_regex", [value, pattern, options @ ..]) if options.len() <= 1 => split(expr, value, pattern, options.first(), scope),
        (name, [value, from, to]) if name.trim_matches('"') == PART_OF_TEXT => {
            text(expr, value, scope).and_then(|value| Ok(Expr::of_row(RowFunction::Part, vec![value, whole_number(expr, from, scope)?, whole_number(expr, to, scope)?])))
        }
        ("version", []) => Ok(Expr::text(concat!("asmsql ", env!("CARGO_PKG_VERSION")).as_bytes())),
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
    let value = blobs::or_text(expr, value, scope)?;
    Ok(match (is_digest, encoding) {
        (true, Encoding::Hex) => value,
        (true, _) => Expr::of_text(TextFunction::Encode(encoding), Expr::of_text(TextFunction::Decode(Encoding::Hex), value)),
        _ => Expr::of_text(TextFunction::Encode(encoding), value),
    })
}

/// The bytes, as a `BLOB`.
fn decoded(value: Expr, encoding: Encoding) -> Result<Expr> {
    let is_wrong = Expr::of_text(TextFunction::IsEncoded(encoding), value.clone()).negated();
    let error = if encoding == Encoding::Base64 { "a text isn't valid base64" } else { "a text doesn't only have pairs of hexadecimal digits" };
    unless(is_wrong, error, Expr::of_text(TextFunction::Decode(encoding), value).as_text(Type::Blob))
}

/// Something that's made from all matches of a constant pattern.
fn of_all_matches(expr: &ast::Expr, value: Expr, pattern: &ast::Expr, options: Option<&ast::Expr>, regex: impl Fn(&str, &str) -> std::result::Result<Regex, String>) -> Result<Expr> {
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

/// The options after a pattern, if they are constant. They can be left out.
fn constant_options(options: &[ast::Expr]) -> Option<String> {
    match options {
        [] => Some(String::new()),
        [options] => constant_text(options),
        _ => None,
    }
}

/// `regexp_match(value, pattern, options)`: a list with what the groups of the first match have, or with the match itself if there are none. Null without a match, and so is a group that
/// isn't a part of it.
fn captured(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, options: &str, scope: &mut dyn Scope) -> Result<Expr> {
    let groups = of_regex(expr, value, &[pattern], CalculatedRegex::captures(options), scope)?;
    of_captures(groups, Expr::null(Type::list(Type::Text)))
}

/// A list with what a pattern has captured, given what it is without any match.
fn of_captures(captures: Expr, otherwise: Expr) -> Result<Expr> {
    let is = |text: &[u8]| Expr::of_text(TextFunction::Equals(text.into()), captures.clone());
    let parts = lists::of_string(captures.clone(), Some(&[SEPARATOR]), Some(&[MISSING]));
    // An empty text would have no parts.
    let some = Expr::case(is(b""), lists::make(vec![Expr::text(b"")])?, parts);
    Ok(Expr::case(is(&[NO_MATCH]), otherwise, some))
}

/// `regexp_extract_all(value, pattern, group, options)`: a list with what a group has in each of the matches.
fn extracted_from_all(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, others: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let Some(group) = others.first().map_or(Some(0), |group| usize::try_from(integer(group)?).ok()) else { return unsupported(expr) };
    let value = text(expr, value, scope)?;
    let captures = of_all_matches(expr, value, pattern, others.get(1), |pattern, options| Regex::extract_all(pattern, group, options))?;
    of_captures(captures, Expr::list(Type::Text, &[]))
}

/// `regexp_substr(value, pattern)`: the first match, or null if there's none. As in the others that have it, the place to start, the number of the match, options and a group can follow.
/// The first two can only be 1.
fn found(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, others: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let is_first = |number: Option<&ast::Expr>| number.is_none_or(|number| integer(number) == Some(1));
    let options = others.get(2).map_or(Some(String::new()), constant_text);
    // With `e` in Snowflake, it's the first group if nothing else says which one.
    let group = others.get(3).map_or(Some(0), |group| usize::try_from(integer(group)?).ok());
    let (Some(options), Some(group), true) = (options, group, is_first(others.first()) && is_first(others.get(1)) && others.len() <= 4) else { return unsupported(expr) };
    let group = if options.contains('e') && others.len() == 3 { 1 } else { group };
    let value = of_regex(expr, value, &[pattern], CalculatedRegex::group(group, &options.replace('e', "")), scope)?;
    Ok(unless_missing(value))
}

/// `substring(value FROM pattern)`: the first group of the first match, or all of it if the pattern has none. Null without a match.
pub fn matched(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    Ok(unless_missing(of_regex(expr, value, &[pattern], CalculatedRegex::first(""), scope)?))
}

/// `regexp_match(value, pattern)[1]`, without making a list for it. `None` if it's anything else.
pub fn group_of_match(root: &ast::Expr, chain: &[ast::AccessExpr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let mut root = root;
    while let ast::Expr::Nested(inner) = root {
        root = inner;
    }
    let ast::Expr::Function(function) = root else { return None };
    let [ast::AccessExpr::Subscript(ast::Subscript::Index { index })] = chain else { return None };
    let group = usize::try_from(integer(index)?).ok().filter(|group| *group > 0)?;
    if !function.name.to_string().eq_ignore_ascii_case("regexp_match") || function.over.is_some() {
        return None;
    }
    let [value, pattern, options @ ..] = &unnamed_arguments(root, function).ok()?[..] else { return None };
    let options = options.iter().map(|option| (*option).clone()).collect::<Vec<_>>();
    let (known, options) = (constant_text(pattern)?, constant_options(&options)?);
    // Without any, the first value is the match itself.
    let count = Regex::groups(&known, &options).ok()?;
    let group = match (group, count) {
        (1, 0) => 0,
        _ if group > count => return None,
        _ => group,
    };
    Some(of_regex(root, value, &[pattern], CalculatedRegex::group(group, &options), scope).map(unless_missing))
}

fn unless_missing(value: Expr) -> Expr {
    let is_missing = Expr::of_text(TextFunction::Equals([MISSING].as_slice().into()), value.clone());
    Expr::case(is_missing, Expr::null(Type::Text), value)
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
