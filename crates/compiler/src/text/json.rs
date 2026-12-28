//! Values in JSON, which are text that's written in a certain way.
//!
//! A path leads from a value to one inside of it, such as `$.y.list[0]`. There's a single kernel for the whole path, which never makes
//! anything out of what it goes through. It only finds out where the value starts and ends:
//!
//! ```text
//! {"x": 1, "y": {"z": [7], "list": [10, 20]}}
//!          ^    ^          ^       ^^^^           the key `y`, its object, the key `list`, and its first value
//! ```
//!
//! `find.rs` has the kernel, `check.rs` the one that checks whether a text is JSON at all, and `parse.rs` simple versions of both.

mod check;
mod convert;
mod find;
mod parse;

use super::{Text, TextWork, WorkSize};
use crate::{Type, lines::Converter};
use std::{fmt, ops::Range, sync::Arc};
pub use check::kernel as check_kernel;
pub use find::{InLine, MOST_TOGETHER, kernel as find_kernel};
pub use parse::is_valid;

/// A step on the way to a value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// The value of an object with this key. If there are several, the first one.
    Key(Arc<str>),
    /// The value at this place in an array. The first one is 0, and the last one -1.
    Position(i64),
}

/// The most that a position can be.
const MOST: i64 = 1 << 40;

/// What a value becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Form {
    /// The same text as in the original, without spaces around it.
    Json,
    /// What a string stands for, without its quotes. All others stay the same, but null is as if there was no value.
    Text,
    /// Another type, which isn't stored as text. Strings are converted as well, and null is as if there was no value. If something can't be
    /// converted, the second number of the result is the address of an [error](super::error_at), and otherwise 0.
    Cast(Type),
    /// The whole number that a value is, however it's written, as `BIGINT`. All others are as if there was no value, and so are those with a
    /// fraction, so this never fails. It's for comparing large numbers, which a float would round.
    Whole,
    /// The name of its type.
    Kind,
    /// How many values an array has, and 0 for everything else.
    Length,
    /// Whether it's an array. Null is as if there was no value, and for everything else, there's an error as for a cast.
    IsArray,
    /// The values of an array as a list, each of them as it's written. Everything else is as if there was no value.
    Values,
}

/// What a function makes of a text.
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    /// There's no such value.
    Nothing,
    Text(Vec<u8>),
    /// What stands for a value of a type that isn't stored as text.
    Number(i64),
    /// An error, see [`error`](super::unreadable).
    Wrong(Vec<u8>),
}

/// Finds a value in JSON.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct JsonFunction {
    pub path: Arc<[Step]>,
    pub form: Form,
}

/// The second number of the result if there's no value. No string has it: it isn't an address, and it isn't UTF-8 either.
pub const MISSING: u64 = u64::MAX;

/// Stands for a value that isn't there. For all other functions, it's an empty string.
const NOTHING: Text = Text { first: 0, rest: MISSING };

/// How much can be written after the last new string.
const SLACK: usize = 64;

/// Of the types that [`Form::Kind`] knows.
const LONGEST_NAME: usize = 8;

impl JsonFunction {
    pub fn ty(&self) -> Type {
        match self.form {
            Form::Json => Type::Json,
            Form::Text | Form::Kind => Type::Text,
            Form::Cast(ty) => ty,
            Form::Whole | Form::Length => Type::Int64,
            Form::IsArray => Type::Boolean,
            Form::Values => Type::list(Type::Json),
        }
    }

    /// Applies another function to the result of this one, which has to be JSON.
    pub fn then(&self, other: &JsonFunction) -> JsonFunction {
        debug_assert_eq!(self.form, Form::Json);
        JsonFunction { path: self.path.iter().chain(&*other.path).cloned().collect(), form: other.form }
    }

    /// A simple version, for tests, constants, and texts that are written in an unusual way.
    pub fn apply(&self, text: &[u8]) -> Found {
        parse::find(text, self)
    }

    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        match self.form {
            Form::Cast(_) | Form::IsArray => super::parse::work_size(lens, true, super::parse::AROUND),
            Form::Values => WorkSize { strings: lens.map(find::longest_list).sum::<usize>() + SLACK, ..WorkSize::default() },
            // What an escaped character stands for never takes more bytes, but there are names that take more than a number.
            _ => WorkSize { strings: lens.map(|len| len.max(LONGEST_NAME)).sum::<usize>() + SLACK, ..WorkSize::default() },
        }
    }

    /// The memory that the kernel reads apart from its input.
    pub fn memory(&self) -> Vec<Range<usize>> {
        let of_zone = if let Form::Cast(ty) = self.form && let Some(zone) = ty.zone() { zone.memory() } else { vec![] };
        [&crate::lines::json::memory()[..], &Converter::memory(), &convert::memory(), &find::memory(), &of_zone].concat()
    }

    /// Writes the result for a text that the kernel leaves out.
    fn find_unusual(&self, text: &Text, result: *mut Text, work: &mut TextWork) {
        let mut copy = |bytes: &[u8]| {
            let place = work.strings;
            unsafe {
                place.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
                work.strings = place.add(bytes.len());
                std::slice::from_raw_parts(place, bytes.len())
            }
        };
        let found = match self.apply(unsafe { text.bytes() }) {
            Found::Nothing => NOTHING,
            Found::Text(found) => Text::new(copy(&found)),
            Found::Number(number) => Text { first: number as u64, rest: 0 },
            Found::Wrong(error) => Text { first: 0, rest: copy(&error).as_ptr() as u64 },
        };
        unsafe { result.write_unaligned(found) };
    }
}

/// Several functions of the same text. Each result is a string that has theirs, one after the other.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct JsonRecord {
    pub functions: Arc<[JsonFunction]>,
}

impl JsonRecord {
    fn size(&self) -> usize {
        self.functions.len() * size_of::<Text>()
    }

    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        let lens: Vec<usize> = lens.collect();
        let strings = self.functions.iter().map(|function| function.work_size(lens.iter().copied()).strings).sum::<usize>();
        WorkSize { strings: strings + lens.len() * self.size(), ..WorkSize::default() }
    }

    pub fn memory(&self) -> Vec<Range<usize>> {
        self.functions[0].memory()
    }
}

/// What the kernel leaves out. With several functions, that's all of them for these texts.
pub fn find_unusual(functions: &[JsonFunction], texts: &[Text], results: *mut u8, work: &mut TextWork) {
    for (number, text) in texts.iter().enumerate() {
        let result = unsafe { results.cast::<Text>().add(number) };
        if let [function] = functions {
            function.find_unusual(text, result, work);
            continue;
        }
        let (record, size) = (work.strings.cast::<Text>(), functions.len() * size_of::<Text>());
        work.strings = unsafe { work.strings.add(size) };
        functions.iter().enumerate().for_each(|(entry, function)| function.find_unusual(text, unsafe { record.add(entry) }, work));
        unsafe { result.write_unaligned(Text { first: size as u64, rest: record as u64 }) };
    }
}

impl JsonFunction {
    /// What comes after the JSON, such as `->'a'->>0`.
    pub fn path_in_sql(&self) -> String {
        let step = |(number, step): (usize, &Step)| {
            let arrow = if number + 1 == self.path.len() && self.form != Form::Json { "->>" } else { "->" };
            match step {
                Step::Key(key) => format!("{arrow}'{key}'"),
                Step::Position(position) => format!("{arrow}{position}"),
            }
        };
        self.path.iter().enumerate().map(step).collect()
    }
}

impl fmt::Debug for JsonFunction {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?} at $", self.form)?;
        self.path.iter().try_for_each(|step| match step {
            Step::Key(key) => write!(f, ".{key:?}"),
            Step::Position(position) => write!(f, "[{position}]"),
        })
    }
}

/// Reads a path such as `$.a."b c"[0][-1]`. As in DuckDB, `[#-1]` is the same as `[-1]`. The error says what's wrong with it.
pub fn path(text: &str) -> Result<Vec<Step>, String> {
    let mut rest = text.strip_prefix('$').ok_or("it doesn't start with `$`")?;
    let mut steps = vec![];
    while !rest.is_empty() {
        if let Some(key) = rest.strip_prefix('.') {
            let (key, after) = if let Some(quoted) = key.strip_prefix('"') {
                quoted_key(quoted).ok_or("a key has no closing quote")?
            } else {
                let end = key.find(['.', '[']).unwrap_or(key.len());
                (key[..end].to_string(), &key[end..])
            };
            match &key[..] {
                "" if !rest.starts_with(".\"") => return Err("a key is missing after `.`".into()),
                "*" | "**" if !rest.starts_with(".\"") => return Err("`*` stands for several values, which isn't supported yet".into()),
                _ => steps.push(Step::Key(key.into())),
            }
            rest = after;
        } else if let Some(position) = rest.strip_prefix('[') {
            let (position, after) = position.split_once(']').ok_or("`]` is missing")?;
            if position == "*" {
                return Err("`*` stands for several values, which isn't supported yet".into());
            }
            // The number of values is `#`, so there's only something at a place before that.
            let number = position.strip_prefix('#').filter(|number| number.starts_with('-')).unwrap_or(position);
            steps.push(self::position(number.parse().map_err(|_| format!("`{position}` isn't a position"))?));
            rest = after;
        } else {
            return Err(format!("`{rest}` doesn't start with `.` or `[`"));
        }
    }
    Ok(steps)
}

/// No array has more values, so all larger ones mean the same.
pub fn position(number: i64) -> Step {
    Step::Position(number.clamp(-MOST, MOST))
}

/// A key up to its closing quote, and what comes after that. A backslash makes the next character stand for itself.
fn quoted_key(text: &str) -> Option<(String, &str)> {
    let (mut key, mut chars) = (String::new(), text.char_indices());
    while let Some((at, char)) = chars.next() {
        match char {
            '"' => return Some((key, &text[at + 1..])),
            '\\' => key.push(chars.next()?.1),
            _ => key.push(char),
        }
    }
    None
}

/// How a key is usually written in JSON, without its quotes.
fn written(key: &str) -> Vec<u8> {
    let mut written = String::new();
    for char in key.chars() {
        match char {
            '"' => written.push_str("\\\""),
            '\\' => written.push_str("\\\\"),
            '\n' => written.push_str("\\n"),
            '\r' => written.push_str("\\r"),
            '\t' => written.push_str("\\t"),
            '\u{8}' => written.push_str("\\b"),
            '\u{c}' => written.push_str("\\f"),
            ..' ' => written.push_str(&format!("\\u{:04x}", char as u32)),
            _ => written.push(char),
        }
    }
    written.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let key = |key: &str| Step::Key(key.into());
        for (text, steps) in [
            ("$", vec![]),
            ("$.a", vec![key("a")]),
            ("$.a b.ü[0][-2]", vec![key("a b"), key("ü"), Step::Position(0), Step::Position(-2)]),
            ("$[#-1].x", vec![Step::Position(-1), key("x")]),
            (r#"$."a.b"."c\"]"[7]"#, vec![key("a.b"), key("c\"]"), Step::Position(7)]),
            (r#"$."".x"#, vec![key(""), key("x")]),
            (r#"$."*""#, vec![key("*")]),
            ("$[9223372036854775807]", vec![Step::Position(MOST)]),
        ] {
            assert_eq!(path(text), Ok(steps), "{text}");
        }
        for text in ["", "a", "$a", "$.", "$..a", "$.a.", "$[", "$[a]", "$[]", "$[#]", "$[0", "$[0]x", "$.*", "$[*]", r#"$."a"#, "$[\"a\"]"] {
            assert!(path(text).is_err(), "{text}");
        }
    }
}
