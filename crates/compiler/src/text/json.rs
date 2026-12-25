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
mod find;
mod parse;

use super::{Text, TextWork, WorkSize};
use crate::Type;
use std::{fmt, sync::Arc};
pub use check::kernel as check_kernel;
pub use find::kernel as find_kernel;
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

impl JsonFunction {
    pub fn ty(&self) -> Type {
        match self.form {
            Form::Json => Type::Json,
            Form::Text => Type::Text,
        }
    }

    /// Applies another function to the result of this one, which has to be JSON.
    pub fn then(&self, other: &JsonFunction) -> JsonFunction {
        debug_assert_eq!(self.form, Form::Json);
        JsonFunction { path: self.path.iter().chain(&*other.path).cloned().collect(), form: other.form }
    }

    /// A simple version, for tests, constants, and texts that are written in an unusual way.
    pub fn apply(&self, text: &[u8]) -> Option<Vec<u8>> {
        parse::find(text, self)
    }

    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        // What an escaped character stands for never takes more bytes.
        WorkSize { strings: lens.sum::<usize>() + SLACK, ..WorkSize::default() }
    }

    /// What the kernel leaves out.
    pub fn find_unusual(&self, texts: &[Text], results: *mut u8, work: &mut TextWork) {
        for (number, text) in texts.iter().enumerate() {
            let found = self.apply(unsafe { text.bytes() }).map_or(NOTHING, |found| {
                let place = work.strings;
                unsafe {
                    place.copy_from_nonoverlapping(found.as_ptr(), found.len());
                    work.strings = place.add(found.len());
                    Text::new(std::slice::from_raw_parts(place, found.len()))
                }
            });
            unsafe { results.cast::<Text>().add(number).write_unaligned(found) };
        }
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
