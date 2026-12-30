//! `format` and `printf`, with a constant that says how the values look. They become texts that are put together:
//!
//! ```text
//! format('{} of {:,}', a, b)     a::VARCHAR || ' of ' || to_char(b, 'FM999,999')
//! printf('%05d: %.2f', a, b)     lpad(a::VARCHAR, 5, '0') || ': ' || b::DECIMAL(38, 2)::VARCHAR
//! format('%s of %s', a, b)       a::VARCHAR || ' of ' || b::VARCHAR
//! ```
//!
//! The first two are from DuckDB, and the last one from PostgreSQL. Both call it `format`, so it's up to whether there are any `{}`.

use super::{
    expression::{Scope, constant_text, exact, expression},
    template::filled,
    types, unsupported,
};
use crate::{Expr, Result};
use sqlparser::ast::{self, Value};

/// What a value looks like.
#[derive(Default)]
struct Form {
    /// The place of the value among all of them.
    value: usize,
    /// `d`, `f`, `x`, `X`, `s`, or nothing for its usual text.
    kind: Option<char>,
    /// How many digits come after the point.
    digits: Option<usize>,
    /// With a comma between thousands.
    is_grouped: bool,
    /// It has at least this many characters.
    width: usize,
    /// Where the others go: before it, after it, or as zeros after the sign.
    side: Side,
    /// Whether positive numbers have a sign as well.
    has_sign: bool,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Side {
    /// Numbers are on the right side, and texts on the left one.
    #[default]
    Usual,
    Left,
    Right,
    Zeros,
}

enum Piece {
    Text(String),
    Value(Form),
}

/// How the constant is written.
#[derive(Clone, Copy, PartialEq)]
enum Style {
    /// `{:>5}`
    Braces,
    /// `%5d`
    Printf,
    /// `%5s`, where null is an empty text.
    Postgres,
}

/// What's wrong with a constant for PostgreSQL's `format`.
const ONLY_TEXTS: &str = "it can only have `%s`";

/// The pieces of the constant, or what's wrong with it.
fn pieces(pattern: &str, style: Style) -> std::result::Result<Vec<Piece>, String> {
    let (mut pieces, mut text, mut next) = (vec![], String::new(), 0);
    let mut chars = pattern.chars().peekable();
    while let Some(char) = chars.next() {
        let special = if style == Style::Braces { ['{', '}'].contains(&char) } else { char == '%' };
        if !special || chars.next_if_eq(&char).is_some() {
            text.push(char);
            continue;
        }
        if char == '}' {
            return Err("there's a `}` without a `{`".into());
        }
        let digits = |chars: &mut std::iter::Peekable<std::str::Chars>| -> String { std::iter::from_fn(|| chars.next_if(char::is_ascii_digit)).collect() };
        let (mut form, mut size) = (Form { value: usize::MAX, ..Form::default() }, String::new());
        if style == Style::Braces {
            form.value = digits(&mut chars).parse().unwrap_or(usize::MAX);
            if chars.next_if_eq(&':').is_some() {
                form.side = match chars.next_if(|char| "<>".contains(*char)) {
                    Some('<') => Side::Left,
                    Some(_) => Side::Right,
                    None => Side::Usual,
                };
                form.has_sign = chars.next_if_eq(&'+').is_some();
            }
        } else {
            let first = digits(&mut chars);
            if !first.is_empty() && chars.next_if_eq(&'$').is_some() {
                form.value = first.parse::<usize>().ok().and_then(|number| number.checked_sub(1)).ok_or("values are numbered from 1 on")?;
            } else {
                size = first;
            }
            while let Some(flag) = chars.next_if(|char| "-+,".contains(*char)) {
                match flag {
                    '-' => form.side = Side::Left,
                    '+' => form.has_sign = true,
                    _ => form.is_grouped = true,
                }
            }
        }
        if size.is_empty() {
            size = digits(&mut chars);
        }
        if size.starts_with('0') {
            form.side = Side::Zeros;
        }
        form.width = size.parse().unwrap_or(0);
        form.is_grouped |= chars.next_if_eq(&',').is_some();
        if chars.next_if_eq(&'.').is_some() {
            form.digits = Some(digits(&mut chars).parse().map_err(|_| "there's no number after the point")?);
        }
        form.kind = chars.next_if(|char| "dfxXsi".contains(*char)).map(|char| if char == 'i' { 'd' } else { char });
        if style == Style::Braces && form.kind == Some('s') {
            // The same as without it.
            form.kind = None;
        }
        let is_complete = if style == Style::Braces { chars.next() == Some('}') } else { form.kind.is_some() };
        if !is_complete {
            return Err(match style {
                Style::Braces => "it can only have `{}`, `{0}`, and things such as `{:>5}`, `{:05d}`, `{:,}` and `{:.2f}`".into(),
                Style::Postgres => ONLY_TEXTS.into(),
                Style::Printf => "it can only have things such as `%s`, `%5d`, `%,d`, `%x` and `%.2f`".into(),
            });
        }
        if style == Style::Postgres && (form.kind != Some('s') || form.digits.is_some()) {
            return Err(ONLY_TEXTS.into());
        }
        if form.value == usize::MAX {
            form.value = next;
            next += 1;
        }
        pieces.extend((!text.is_empty()).then(|| Piece::Text(std::mem::take(&mut text))));
        pieces.push(Piece::Value(form));
    }
    pieces.extend((!text.is_empty()).then(|| Piece::Text(text)));
    Ok(pieces)
}

impl Form {
    /// The text for a value.
    fn of(&self, value: &ast::Expr, scope: &mut dyn Scope) -> std::result::Result<ast::Expr, String> {
        let ty = exact(value, scope).map_err(|error| error.to_string())?.ty.without_small();
        let is_whole = types::is_exact_number(ty) && ty.scale() == 0;
        let is_number = types::is_exact_number(ty) || ty.is_float();
        let with = |template: &str| filled(template, &[("v", value)]);
        let needs = |is_there: bool, what: &str| if is_there { Ok(()) } else { Err(format!("`{value}` isn't {what}")) };
        let mut text = match (self.kind, self.digits) {
            (Some('d'), None) | (None, None) if self.is_grouped => {
                needs(is_whole, "a whole number")?;
                with("to_char(v, 'FM999,999,999,999,999,999,990')")
            }
            (Some('d'), None) => {
                needs(is_whole, "a whole number")?;
                with("v::VARCHAR")
            }
            (Some('x' | 'X'), None) => {
                needs(is_whole, "a whole number")?;
                with(if self.kind == Some('x') { "to_hex(v)" } else { "upper(to_hex(v))" })
            }
            (Some('f') | None, digits) if self.kind.is_some() || digits.is_some() && is_number => {
                needs(is_number && !is_whole, "a number with digits after its point")?;
                // As in C, that's how many there are otherwise.
                let digits = digits.unwrap_or(6);
                if self.is_grouped {
                    with(&format!("to_char(v, 'FM999,999,999,999,990{}{}')", if digits > 0 { "." } else { "" }, "0".repeat(digits)))
                } else {
                    with(&format!("v::DECIMAL(38, {digits})::VARCHAR"))
                }
            }
            (_, None) => with("v::VARCHAR"),
            (_, Some(most)) => with(&format!("left(v::VARCHAR, {most})")),
        };
        if self.has_sign {
            needs(is_number, "a number")?;
            text = filled("CASE WHEN v >= 0 THEN '+' || t ELSE t END", &[("v", value), ("t", &text)]);
        }
        if self.width > 0 {
            let template = match self.side {
                Side::Zeros if is_number => "CASE WHEN length(t) >= w THEN t WHEN left(t, 1) IN ('-', '+') THEN left(t, 1) || lpad(substring(t, 2), w - 1, '0') ELSE lpad(t, w, '0') END",
                Side::Left => "CASE WHEN length(t) >= w THEN t ELSE rpad(t, w, ' ') END",
                Side::Usual if !is_number && self.kind != Some('s') => "CASE WHEN length(t) >= w THEN t ELSE rpad(t, w, ' ') END",
                _ => "CASE WHEN length(t) >= w THEN t ELSE lpad(t, w, ' ') END",
            };
            text = filled(template, &[("t", &text), ("w", &ast::Expr::value(Value::Number(self.width.to_string(), false)))]);
        }
        Ok(text)
    }
}

/// `format(...)` and `printf(...)`.
pub fn value(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let Some((pattern, values)) = arguments.split_first() else { return unsupported(expr) };
    let Some(pattern) = constant_text(pattern) else { return unsupported(format!("`{expr}`, because what it looks like isn't a constant")) };
    let style = if name == "printf" { Style::Printf } else if pattern.contains(['{', '}']) || !pattern.contains('%') { Style::Braces } else { Style::Postgres };
    let mut texts = vec![];
    let because = |reason: String| format!("`{expr}`: {reason}");
    for piece in pieces(&pattern, style).or_else(|reason| unsupported(because(reason)))? {
        texts.push(match piece {
            Piece::Text(text) => ast::Expr::value(Value::SingleQuotedString(text)),
            Piece::Value(form) => {
                let Some(value) = values.get(form.value) else { return unsupported(because(format!("there's no value number {}", form.value + 1))) };
                let text = form.of(value, scope).or_else(|reason| unsupported(because(reason)))?;
                if style == Style::Postgres { filled("coalesce(t, '')", &[("t", &text)]) } else { text }
            }
        });
    }
    let joined = texts.into_iter().reduce(|left, right| filled("a || b", &[("a", &left), ("b", &right)]));
    expression(&joined.unwrap_or_else(|| ast::Expr::value(Value::SingleQuotedString(String::new()))), scope)
}
