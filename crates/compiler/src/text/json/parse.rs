//! Simple versions of the kernels in Rust. They go from one value to the next, and everything they see has to be valid.

use super::{super::{list::{Item, list_of}, unreadable}, Form, Found, JsonFunction, Step, convert::{converted, whole}};
use crate::Type;

/// Whether a text is a single value in JSON, with nothing but spaces around it.
///
/// This follows the standard, so a comma after the last value isn't allowed, and neither are `NaN` and comments.
pub fn is_valid(text: &[u8]) -> bool {
    let mut parser = Parser { text, at: 0 };
    parser.skip_value().is_some() && {
        parser.skip_spaces();
        parser.at == text.len()
    }
}

/// What a function makes of a text. If something before the value is broken, that's nothing.
pub fn find(text: &[u8], JsonFunction { path, form }: &JsonFunction) -> Found {
    let Some(value) = value_at(text, path) else { return Found::Nothing };
    let number = |number: Option<i64>| number.map_or(Found::Nothing, Found::Number);
    let (is_null, is_string) = (value == b"null", value[0] == b'"');
    match *form {
        Form::Json => Found::Text(value.to_vec()),
        Form::Text | Form::Cast(_) | Form::IsArray if is_null => Found::Nothing,
        Form::Text if is_string => Found::Text(unescaped(&value[1..value.len() - 1])),
        Form::Text => Found::Text(value.to_vec()),
        Form::Whole => number(whole(value)),
        Form::Cast(ty) => converted(value, ty).map_or_else(|| Found::Wrong(unreadable(value, ty)), Found::Number),
        Form::Kind => Found::Text(kind(value).into()),
        Form::IsArray => if value[0] == b'[' { Found::Number(1) } else { Found::Wrong(unreadable(value, Type::list(Type::Json))) },
        Form::Values => (Parser { text: value, at: 0 }).values().map_or(Found::Nothing, |values| {
            let values: Vec<Option<Item>> = values.into_iter().map(|value| Some(Item::Bytes(value))).collect();
            Found::Text(list_of(Type::Json, &values))
        }),
        Form::Length => number(if value[0] == b'[' { Parser { text: value, at: 0 }.count_values() } else { Some(0) }),
    }
}

/// The name of the type that DuckDB would give to a value.
fn kind(value: &[u8]) -> &'static str {
    match value[0] {
        b'n' => "NULL",
        b't' | b'f' => "BOOLEAN",
        b'"' => "VARCHAR",
        b'[' => "ARRAY",
        b'{' => "OBJECT",
        _ => {
            let text = str::from_utf8(value).expect("it's a number");
            if text.parse::<u64>().is_ok() { "UBIGINT" } else if text.parse::<i64>().is_ok() { "BIGINT" } else { "DOUBLE" }
        }
    }
}

/// The text of the value at a path. `None` if there's none.
fn value_at<'a>(text: &'a [u8], path: &[Step]) -> Option<&'a [u8]> {
    let mut parser = Parser { text, at: 0 };
    for step in path {
        match step {
            Step::Key(key) => parser.enter_object(key)?,
            Step::Position(position @ 0..) => parser.enter_array(*position)?,
            Step::Position(position) => {
                let count = Parser { ..parser }.count_values()?;
                parser.enter_array(Some(count + position).filter(|position| *position >= 0)?)?;
            }
        }
    }
    parser.skip_spaces();
    let start = parser.at;
    parser.skip_value()?;
    Some(&text[start..parser.at])
}

struct Parser<'a> {
    text: &'a [u8],
    at: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    /// Skips this byte if it's the next one.
    fn take(&mut self, byte: u8) -> Option<()> {
        (self.peek()? == byte).then(|| self.at += 1)
    }

    fn skip_spaces(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.at += 1;
        }
    }

    fn take_after_spaces(&mut self, byte: u8) -> Option<()> {
        self.skip_spaces();
        self.take(byte)
    }

    fn skip_digits(&mut self) -> Option<()> {
        let start = self.at;
        while let Some(b'0'..=b'9') = self.peek() {
            self.at += 1;
        }
        (self.at > start).then_some(())
    }

    fn skip_number(&mut self) -> Option<()> {
        _ = self.take(b'-');
        if self.take(b'0').is_none() {
            self.skip_digits()?;
        }
        if self.take(b'.').is_some() {
            self.skip_digits()?;
        }
        if let Some(b'e' | b'E') = self.peek() {
            self.at += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.at += 1;
            }
            self.skip_digits()?;
        }
        Some(())
    }

    fn skip_string(&mut self) -> Option<()> {
        self.take(b'"')?;
        loop {
            let byte = self.peek()?;
            self.at += 1;
            match byte {
                b'"' => return Some(()),
                b'\\' => {
                    let digits = match self.peek()? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => 0,
                        b'u' => 4,
                        _ => return None,
                    };
                    let digits = self.text.get(self.at + 1..self.at + 1 + digits)?;
                    self.at += 1 + digits.iter().all(|digit| digit.is_ascii_hexdigit()).then_some(digits.len())?;
                }
                ..b' ' => return None,
                _ => {}
            }
        }
    }

    /// A key, without its quotes, and the colon after it.
    fn key(&mut self) -> Option<&[u8]> {
        self.skip_spaces();
        let start = self.at;
        self.skip_string()?;
        let key = start + 1..self.at - 1;
        self.take_after_spaces(b':')?;
        Some(&self.text[key])
    }

    /// Goes from one value to the next one, so that it doesn't matter how deep they are nested.
    fn skip_value(&mut self) -> Option<()> {
        // For each bracket that's open, the one that has to close it.
        let mut open = vec![];
        loop {
            self.skip_spaces();
            match self.peek()? {
                bracket @ (b'{' | b'[') => {
                    self.at += 1;
                    let is_object = bracket == b'{';
                    let closing = if is_object { b'}' } else { b']' };
                    if self.take_after_spaces(closing).is_none() {
                        open.push(closing);
                        if is_object {
                            self.key()?;
                        }
                        continue;
                    }
                }
                b'"' => self.skip_string()?,
                b'-' | b'0'..=b'9' => self.skip_number()?,
                _ => {
                    let rest = &self.text[self.at..];
                    self.at += [&b"true"[..], b"false", b"null"].into_iter().find(|word| rest.starts_with(word))?.len();
                }
            }
            // Closes any number of brackets, and goes on with the next value after a comma.
            loop {
                let Some(closing) = open.last().copied() else { return Some(()) };
                if self.take_after_spaces(closing).is_some() {
                    open.pop();
                    continue;
                }
                self.take(b',')?;
                if closing == b'}' {
                    self.key()?;
                }
                break;
            }
        }
    }

    /// Goes to the value of an object with this key.
    fn enter_object(&mut self, wanted: &str) -> Option<()> {
        self.take_after_spaces(b'{')?;
        loop {
            // This also fails for an object without anything in it.
            if unescaped(self.key()?) == wanted.as_bytes() {
                return Some(());
            }
            self.skip_value()?;
            self.take_after_spaces(b',')?;
        }
    }

    /// Goes to the value at this position of an array.
    fn enter_array(&mut self, position: i64) -> Option<()> {
        self.take_after_spaces(b'[')?;
        self.skip_spaces();
        for _ in 0..position {
            self.skip_value()?;
            self.take_after_spaces(b',')?;
        }
        (self.peek()? != b']').then_some(())
    }

    /// The values of an array.
    fn values(mut self) -> Option<Vec<&'a [u8]>> {
        let mut values = vec![];
        self.take_after_spaces(b'[')?;
        if self.take_after_spaces(b']').is_some() {
            return Some(values);
        }
        loop {
            self.skip_spaces();
            let start = self.at;
            self.skip_value()?;
            values.push(&self.text[start..self.at]);
            if self.take_after_spaces(b']').is_some() {
                return Some(values);
            }
            self.take(b',')?;
        }
    }

    /// How many values an array has.
    fn count_values(mut self) -> Option<i64> {
        self.take_after_spaces(b'[')?;
        if self.take_after_spaces(b']').is_some() {
            return Some(0);
        }
        for count in 1.. {
            self.skip_value()?;
            if self.take_after_spaces(b']').is_some() {
                return Some(count);
            }
            self.take(b',')?;
        }
        unreachable!("the text has an end")
    }
}

/// What the characters of a valid string stand for. A half of a character that takes two of them becomes `U+FFFD`.
pub fn unescaped(text: &[u8]) -> Vec<u8> {
    let (mut result, mut at) = (vec![], 0);
    while at < text.len() {
        let byte = text[at];
        at += 1;
        if byte != b'\\' {
            result.push(byte);
            continue;
        }
        let kind = text[at];
        at += 1;
        result.push(match kind {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'b' => 8,
            b'f' => 12,
            b'u' => {
                let unit = |at: usize| u32::from_str_radix(str::from_utf8(text.get(at..at + 4)?).ok()?, 16).ok();
                let first = unit(at).expect("it has four digits");
                at += 4;
                let second = if text.get(at..at + 2) == Some(b"\\u") { unit(at + 2) } else { None };
                let char = match (first, second) {
                    (0xd800..0xdc00, Some(second @ 0xdc00..0xe000)) => {
                        at += 6;
                        char::from_u32(0x10000 + ((first - 0xd800) << 10) + second - 0xdc00)
                    }
                    _ => char::from_u32(first),
                };
                result.extend(char.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf8(&mut [0; 4]).as_bytes());
                continue;
            }
            itself => itself,
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{super::path, *};

    #[test]
    fn valid_and_invalid() {
        for text in ["1", " -0.5e+10 ", "0", "-0", "\"\"", r#""\"\\\/\b\f\n\r\t\u00e9""#, "[]", "{}", "[ ]", "[[], {}]", r#"{"a": [1, {"b" :null}] , "": true}"#, "false\n"] {
            assert!(is_valid(text.as_bytes()), "{text}");
        }
        for text in [
            "", " ", "nul", "nulll", "True", "01", "-", "1.", ".5", "+1", "1e", "1e+", "0x1", "NaN", "\"", "\"\n\"", r#""\x""#, r#""\u12g4""#, r#""\u12"#, "[", "[1", "[1,]", "[,]", "[1 2]", "[1}", "{1}", "{\"a\"}",
            "{\"a\":}", "{\"a\":1,}", "{\"a\":1", "{a:1}", "{\"a\" 1}", "1 2", "[1]]", "/**/1", "'a'",
        ] {
            assert!(!is_valid(text.as_bytes()), "{text}");
        }
        // Without recursion, this can't use up the stack.
        let deep = 1_000_000;
        assert!(is_valid(["[".repeat(deep), "]".repeat(deep)].concat().as_bytes()));
    }

    #[test]
    fn values_at_paths() {
        let text = r#" {"x": 1, "y": {"z": "de\u0065p", "x": null}, "list": [10, [2 , 3], "a,]"], "x": 2, "\u00e9": 5} "#;
        for (at, json, plain) in [
            ("$.x", Some("1"), Some("1")),
            ("$.y.z", Some(r#""de\u0065p""#), Some("deep")),
            ("$.y.x", Some("null"), None),
            ("$.list[0]", Some("10"), Some("10")),
            ("$.list[1]", Some("[2 , 3]"), Some("[2 , 3]")),
            ("$.list[1][-1]", Some("3"), Some("3")),
            ("$.list[-1]", Some(r#""a,]""#), Some("a,]")),
            ("$.list[-3]", Some("10"), Some("10")),
            ("$.list[3]", None, None),
            ("$.list[-4]", None, None),
            ("$.é", Some("5"), Some("5")),
            ("$.z", None, None),
            ("$[0]", None, None),
            ("$.x.y", None, None),
        ] {
            let find = |form| find(text.as_bytes(), &JsonFunction { path: path(at).unwrap().into(), form });
            let expected = |text: Option<&str>| text.map_or(Found::Nothing, |text| Found::Text(text.into()));
            assert_eq!((find(Form::Json), find(Form::Text)), (expected(json), expected(plain)), "{at}");
        }
    }
}
