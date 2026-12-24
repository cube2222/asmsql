//! Simple versions of the kernels in Rust, for values that are written in an unusual way, and for finding out the types of
//! columns.

use crate::{Type, front_end::dates};

/// Reads a value of a type other than text, without its quotes. `None` if it isn't one.
pub fn parse(text: &[u8], ty: Type) -> Option<i64> {
    let text = text.trim_ascii();
    match ty {
        Type::Int64 => integer(text),
        Type::Float64 => str::from_utf8(text).ok()?.parse::<f64>().ok().map(|float| float.to_bits() as i64),
        Type::Boolean if text.eq_ignore_ascii_case(b"true") => Some(1),
        Type::Boolean if text.eq_ignore_ascii_case(b"false") => Some(0),
        Type::Date => dates::date(str::from_utf8(text).ok()?),
        _ => None,
    }
}

/// The closest integer to a number that can have a point and an exponent. If two are equally close, the even one.
fn integer(text: &[u8]) -> Option<i64> {
    let (negative, text) = match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    };
    let (text, exponent) = match text.iter().position(|byte| byte.eq_ignore_ascii_case(&b'e')) {
        Some(at) => (&text[..at], str::from_utf8(&text[at + 1..]).ok()?.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let point = text.iter().position(|byte| *byte == b'.');
    let (whole, fraction) = point.map_or((text, &[][..]), |at| (&text[..at], &text[at + 1..]));
    let digits = || whole.iter().chain(fraction);
    if digits().next().is_none() || !digits().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // How many digits come before the point once it's moved. Those after it only matter for rounding.
    let kept = whole.len() as i64 + exponent as i64;
    let mut number = 0i128;
    for (_, digit) in (0..kept).zip(digits()) {
        number = number * 10 + (digit - b'0') as i128;
        if number > 1 << 64 {
            return None;
        }
    }
    for _ in digits().count() as i64..kept {
        if number == 0 {
            break;
        }
        number *= 10;
        if number > 1 << 64 {
            return None;
        }
    }
    if kept >= 0 {
        let mut rest = digits().skip(kept as usize);
        let first = rest.next().map_or(0, |digit| digit - b'0');
        let is_more = rest.any(|digit| *digit != b'0');
        number += (first > 5 || first == 5 && (is_more || number % 2 == 1)) as i128;
    }
    i64::try_from(if negative { -number } else { number }).ok()
}

/// What the values of a column in a sample could be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Guess {
    /// There were none, apart from nulls.
    #[default]
    Nothing,
    Is(Type),
}

impl Guess {
    /// For a single value that isn't null. Only goes for the types where nothing is lost: numbers that start with zeros or
    /// a plus are text, because these may well be something else, such as postal codes.
    pub fn new(text: &[u8]) -> Guess {
        let first = text.first().copied().unwrap_or(b' ');
        let is = |ty: Type| parse(text, ty).is_some();
        Guess::Is(match first {
            b't' | b'T' | b'f' | b'F' if is(Type::Boolean) => Type::Boolean,
            b'0'..=b'9' if text.len() == 10 && text[4] == b'-' && text[7] == b'-' && is(Type::Date) => Type::Date,
            b'-' | b'.' | b'0'..=b'9' => Guess::number(text),
            b'n' | b'N' | b'i' | b'I' if is(Type::Float64) => Type::Float64,
            _ => Type::Text,
        })
    }

    fn number(text: &[u8]) -> Type {
        let digits = text.strip_prefix(b"-").unwrap_or(text);
        let starts_with_zeros = digits.len() > 1 && digits[0] == b'0' && digits[1].is_ascii_digit();
        if starts_with_zeros || !text.last().is_some_and(|byte| byte.is_ascii_graphic()) {
            return Type::Text;
        }
        let is_whole = digits.iter().all(|byte| byte.is_ascii_digit());
        if is_whole && parse(text, Type::Int64).is_some() {
            Type::Int64
        } else if parse(text, Type::Float64).is_some() {
            Type::Float64
        } else {
            Type::Text
        }
    }

    /// For a column that has both.
    pub fn or(self, other: Guess) -> Guess {
        match (self, other) {
            (Guess::Nothing, guess) | (guess, Guess::Nothing) => guess,
            (Guess::Is(a), Guess::Is(b)) if a == b => self,
            (Guess::Is(Type::Int64 | Type::Float64), Guess::Is(Type::Int64 | Type::Float64)) => Guess::Is(Type::Float64),
            _ => Guess::Is(Type::Text),
        }
    }

    /// Columns without any values are text.
    pub fn ty(self) -> Type {
        if let Guess::Is(ty) = self { ty } else { Type::Text }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers() {
        let max = "9223372036854775807";
        for (text, number) in [
            ("0", 0), ("-12", -12), ("+7", 7), ("007", 7), (" 7 ", 7), ("1.5", 2), ("2.5", 2), ("-2.5", -2), ("2.50001", 3), ("-0.5", 0), ("0.51", 1), (".5", 0), ("4.", 4),
            ("1e3", 1000), ("1.25E1", 12), ("1.35e1", 14), ("25e-1", 2), ("35e-1", 4), ("5e-1", 0), ("6e-1", 1), ("99e-3", 0), ("0e999999", 0), (max, i64::MAX),
            ("-9223372036854775808", i64::MIN), ("9223372036854775807.4", i64::MAX), ("0000000000000000000000000000012", 12), ("1e-2000000000", 0),
        ] {
            assert_eq!(parse(text.as_bytes(), Type::Int64), Some(number), "{text}");
        }
        for text in ["", "-", ".", "e3", "1e", "1e+", "12a", "1.2.3", "--1", "9223372036854775808", "9223372036854775807.5", "1e19", "1e2000000000", "0x10", "1 2", "nan"] {
            assert_eq!(parse(text.as_bytes(), Type::Int64), None, "{text}");
        }
    }

    #[test]
    fn guesses() {
        for (text, ty) in [
            ("12", Type::Int64), ("-0", Type::Int64), ("0", Type::Int64), ("99999999999999999999", Type::Float64), ("1.5", Type::Float64), (".5", Type::Float64),
            ("1e5", Type::Float64), ("nan", Type::Float64), ("-inf", Type::Float64), ("Infinity", Type::Float64), ("true", Type::Boolean), ("FALSE", Type::Boolean),
            ("2020-02-29", Type::Date), ("2021-02-29", Type::Text), ("2020-2-9", Type::Text), ("007", Type::Text), ("+5", Type::Text), ("5 ", Type::Text), ("t", Type::Text),
            ("-", Type::Text), ("", Type::Text), ("x", Type::Text), ("-007.5", Type::Text), ("infinite", Type::Text), ("1.2.3", Type::Text), ("0.5", Type::Float64),
            // There's a type for these now, but we don't read them yet.
            ("2020-01-31 10:20:30", Type::Text), ("2020-01-31T10:20:30.5Z", Type::Text),
        ] {
            assert_eq!(Guess::new(text.as_bytes()), Guess::Is(ty), "{text}");
        }
        let [int, float, date] = [Type::Int64, Type::Float64, Type::Date].map(Guess::Is);
        assert_eq!((int.or(float), Guess::Nothing.or(int), int.or(date).ty(), Guess::Nothing.ty()), (float, int, Type::Text, Type::Text));
    }
}
