//! Simple versions of the kernels in Rust. They go from one value to the next, and everything they see has to be valid.

use super::{super::{list::{Item, list_of}, no_result, shown, unreadable}, Form, Found, JsonFunction, Shape, Step, convert::{converted, whole}};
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
pub fn find(text: &[u8], function: &JsonFunction) -> Found {
    let JsonFunction { path, form } = function;
    if let Form::Some = form {
        return value_at(text, &[]).map_or(Found::Nothing, |all| Found::Number(!values_at(all, all, path).is_empty() as i64));
    }
    if let (Form::Holds, [before @ .., Step::Filter(filter)]) = (form, &**path) {
        let holds = value_at(text, before).and_then(|value| filter.is_true(value, value));
        return holds.map_or(Found::Nothing, |holds| Found::Number(holds as i64));
    }
    if function.has_several() {
        let items: Vec<Option<Vec<u8>>> = value_at(text, &[]).map_or(vec![], |all| values_at(all, all, path)).into_iter().map(|value| item(value, *form)).collect();
        return Found::Text(list_of_texts(if let Form::Json = form { Type::Json } else { Type::Text }, items));
    }
    let Some(value) = value_at(text, path) else { return Found::Nothing };
    let number = |number: Option<i64>| number.map_or(Found::Nothing, Found::Number);
    let (is_null, is_string) = (value == b"null", value[0] == b'"');
    match *form {
        Form::Json => Found::Text(value.to_vec()),
        Form::Text | Form::Cast(_) | Form::Is(_) if is_null => Found::Nothing,
        Form::Text if is_string => Found::Text(unescaped(&value[1..value.len() - 1])),
        Form::Text => Found::Text(value.to_vec()),
        Form::Whole => number(whole(value)),
        Form::Cast(ty) => converted(value, ty).map_or_else(|| Found::Wrong(unreadable(value, ty)), Found::Number),
        Form::Kind => Found::Text(kind(value).into()),
        Form::PlainKind => Found::Text(plain_kind(value[0]).into()),
        Form::Is(shape) => if shape.starts_with(value[0]) { Found::Number(1) } else { Found::Wrong(other_shape(value, shape)) },
        Form::Keys(shape) => {
            let keys = parts(value, shape).into_iter().enumerate().map(|(place, (key, _))| Some(key.map_or_else(|| place.to_string().into(), unescaped)));
            Found::Text(list_of_texts(Type::Text, keys.collect()))
        }
        Form::Length => number(if value[0] == b'[' { Parser { text: value, at: 0 }.count_values() } else { Some(0) }),
        Form::Some | Form::Holds => unreachable!("there's a condition in the path"),
    }
}

/// The name of the type that PostgreSQL would give to a value, given its first byte.
pub fn plain_kind(first: u8) -> &'static str {
    match first {
        b'n' => "null",
        b't' | b'f' => "boolean",
        b'"' => "string",
        b'[' => "array",
        b'{' => "object",
        _ => "number",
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

/// The error for a value that doesn't have this shape.
fn other_shape(value: &[u8], shape: Shape) -> Vec<u8> {
    match shape {
        // That's also the one of a cast to a list.
        Shape::Array => unreadable(value, Type::list(Type::Json)),
        Shape::Object => no_result(&format!("{} isn't an object in JSON", shown(value))),
        Shape::Either => no_result(&format!("{} is neither an object nor an array in JSON", shown(value))),
    }
}

/// Whether something is true for a value or for any other one in it. It gets the first byte of each, and something that finds all of it.
pub fn any_value<'a>(text: &'a [u8], is: &mut dyn FnMut(u8, &dyn Fn() -> &'a [u8]) -> bool) -> bool {
    let mut stops = |parser: &Parser<'a>| parser.peek().is_some_and(|first| is(first, &|| value_at(&text[parser.at..], &[]).unwrap_or(b"null")));
    (Parser { text, at: 0 }).go_through(&mut stops).unwrap_or(false)
}

/// What a value of a list becomes. `None` if it's null.
fn item(value: &[u8], form: Form) -> Option<Vec<u8>> {
    match find(value, &JsonFunction { path: [].into(), form }) {
        Found::Text(text) => Some(text),
        _ => None,
    }
}

fn list_of_texts(of: Type, items: Vec<Option<Vec<u8>>>) -> Vec<u8> {
    list_of(of, &items.iter().map(|item| item.as_deref().map(Item::Bytes)).collect::<Vec<_>>())
}

/// All values that a path leads to from another value. `all` is the one that this is a part of.
pub fn values_at<'a>(all: &'a [u8], value: &'a [u8], path: &[Step]) -> Vec<&'a [u8]> {
    let mut values = vec![value];
    for step in path {
        let next = |value: &'a [u8]| match step {
            Step::Values(shape) => parts(value, *shape).into_iter().map(|(_, value)| value).collect(),
            Step::Filter(filter) => {
                let values = if filter.of_items && value[0] == b'[' { parts(value, Shape::Array).into_iter().map(|(_, value)| value).collect() } else { vec![value] };
                values.into_iter().filter(|value| filter.is_true(all, value) == Some(true)).collect()
            }
            Step::Everything => {
                let mut all = vec![value];
                let mut done = 0;
                while let Some(value) = all.get(done) {
                    all.extend(parts(value, Shape::Either).into_iter().map(|(_, value)| value));
                    done += 1;
                }
                all
            }
            step => value_at(value, std::slice::from_ref(step)).into_iter().collect(),
        };
        values = values.into_iter().flat_map(next).collect();
    }
    values
}

/// The value that comes first in a text, and what comes after it.
pub fn first_value(text: &[u8]) -> Option<(&[u8], &[u8])> {
    let value = value_at(text, &[])?;
    Some((value, &text[value.as_ptr_range().end.addr() - text.as_ptr().addr()..]))
}

/// The values in one that has this shape, and in an object, the key of each one. Without its quotes, but as it's written.
pub fn parts(value: &[u8], shape: Shape) -> Vec<(Option<&[u8]>, &[u8])> {
    if shape.starts_with(value[0]) { (Parser { text: value, at: 0 }).parts().unwrap_or_default() } else { vec![] }
}

/// The text of the value at a path. `None` if there's none.
pub fn value_at<'a>(text: &'a [u8], path: &[Step]) -> Option<&'a [u8]> {
    let mut parser = Parser { text, at: 0 };
    for step in path {
        match step {
            Step::Key(key) => parser.enter_object(key)?,
            Step::Position(position @ 0..) => parser.enter_array(*position)?,
            Step::Position(position) => {
                let count = Parser { ..parser }.count_values()?;
                parser.enter_array(Some(count + position).filter(|position| *position >= 0)?)?;
            }
            Step::Values(_) | Step::Everything | Step::Filter(_) => unreachable!("these are several values"),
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
    fn key(&mut self) -> Option<&'a [u8]> {
        self.skip_spaces();
        let start = self.at;
        self.skip_string()?;
        let key = start + 1..self.at - 1;
        self.take_after_spaces(b':')?;
        Some(&self.text[key])
    }

    fn skip_value(&mut self) -> Option<()> {
        self.go_through(&mut |_| false).map(|_| ())
    }

    /// Skips a value unless `stops` is true at the start of it, or of any other one in it. Returns whether it was. This goes from one value to the next one, so that it doesn't
    /// matter how deep they are nested.
    fn go_through(&mut self, stops: &mut impl FnMut(&Self) -> bool) -> Option<bool> {
        // For each bracket that's open, the one that has to close it.
        let mut open = vec![];
        loop {
            self.skip_spaces();
            if stops(self) {
                return Some(true);
            }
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
                let Some(closing) = open.last().copied() else { return Some(false) };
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

    /// What's in an array or an object. See [`parts`].
    fn parts(mut self) -> Option<Vec<(Option<&'a [u8]>, &'a [u8])>> {
        let mut parts = vec![];
        let is_object = self.peek()? == b'{';
        let closing = if is_object { b'}' } else { b']' };
        self.at += 1;
        if self.take_after_spaces(closing).is_some() {
            return Some(parts);
        }
        loop {
            let key = if is_object { Some(self.key()?) } else { None };
            self.skip_spaces();
            let start = self.at;
            self.skip_value()?;
            parts.push((key, &self.text[start..self.at]));
            if self.take_after_spaces(closing).is_some() {
                return Some(parts);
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

    #[test]
    fn several_values() {
        let text = br#"{"a": [{"b": 1}, {"b" : "x\u0079", "c": [2, {"b": null}]}, 5, []], "b": {"b": [3]}, "a": 7}"#;
        for (at, expected) in [
            ("$.a[*]", r#"{"b": 1}|{"b" : "x\u0079", "c": [2, {"b": null}]}|5|[]"#),
            ("$.a[*].b", r#"1|"x\u0079""#),
            ("$.a[*].c[*]", r#"2|{"b": null}"#),
            ("$.a[*][*]", ""),
            ("$.a[1].*", r#""x\u0079"|[2, {"b": null}]"#),
            ("$.*.b", "[3]"),
            ("$.b[*]", ""),
            ("$.c[*]", ""),
            ("$..b", r#"{"b": [3]}|[3]|1|"x\u0079"|null"#),
            ("$.b..*", "[3]|3"),
            ("$..[0]", r#"{"b": 1}|3|2"#),
            ("$.a[2]..*", ""),
        ] {
            let values = values_at(text, text, &path(at).unwrap()).iter().map(|value| String::from_utf8_lossy(value).into_owned()).collect::<Vec<_>>();
            assert_eq!(values.join("|"), expected, "{at}");
        }
        let list = |form, at: &str, text: &[u8]| find(text, &JsonFunction { path: path(at).unwrap().into(), form });
        let texts = |items: &[Option<&str>]| Found::Text(list_of(Type::Text, &items.iter().map(|item| item.map(|item| Item::Bytes(item.as_bytes()))).collect::<Vec<_>>()));
        assert_eq!(list(Form::Text, "$..b", text), texts(&[Some(r#"{"b": [3]}"#), Some("[3]"), Some("1"), Some("xy"), None]));
        assert_eq!(list(Form::Keys(Shape::Object), "$", br#"{"b": 1, "\"\u0061": 2, "b": 3}"#), texts(&[Some("b"), Some("\"a"), Some("b")]));
        assert_eq!(list(Form::Keys(Shape::Either), "$", b"[7, 8]"), texts(&[Some("0"), Some("1")]));
        assert_eq!(list(Form::Keys(Shape::Object), "$", b"[7, 8]"), texts(&[]));
        assert_eq!(list(Form::Keys(Shape::Object), "$.a", b"[7, 8]"), Found::Nothing);
    }
}
