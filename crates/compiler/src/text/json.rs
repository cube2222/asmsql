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
//! A path can also lead to several values, such as `$.y.list[*]`. Then the result is a [list](crate::lists) of them.
//!
//! `find.rs` has the kernel, `collect.rs` what it does for several values, and `truth.rs` for conditions. `items.rs` has the one that makes a row of each value in an array, and
//! `walk.rs` what it shares with `collect.rs`. `check.rs` checks whether a text is JSON at all, and `parse.rs` has simple versions of everything.

pub mod change;
mod check;
mod collect;
mod condition;
mod contains;
mod convert;
mod find;
pub mod items;
mod parse;
mod pieces;
mod splice;
pub mod string;
mod truth;
mod walk;

use super::{Bytes, TextWork, WorkSize};
use crate::Type;
use kernels::generate::{lines::Converter, zones::memory_of};
use std::{fmt, ops::Range, sync::Arc};
pub use change::{JsonChange, Path};
pub use pieces::memory as memory_of_changes;
pub use splice::{STACK as STACK_OF_CHANGES, kernel as change_kernel};
pub use check::kernel as check_kernel;
pub use condition::Filter;
pub use contains::Contains;
pub use find::{MOST_TOGETHER, kernel as find_kernel};
pub use parse::is_valid;
pub use string::escaped;

/// A step on the way to a value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// The value of an object with this key. If there are several, the first one.
    Key(Arc<str>),
    /// The value at this place in an array. The first one is 0, and the last one -1.
    Position(i64),
    /// All values in it, if it has this shape. Otherwise, there are none.
    Values(Shape),
    /// The value itself and everything in it. What's less deep comes first, as in DuckDB.
    Everything,
    /// The value itself if a condition is true, or the values of an array for which it is.
    Filter(Arc<Filter>),
}

impl Step {
    /// Whether it can lead to any number of values.
    fn is_several(&self) -> bool {
        matches!(self, Step::Values(_) | Step::Everything | Step::Filter(_))
    }

    /// Whether it needs the value where the whole path starts.
    fn is_about_start(&self) -> bool {
        matches!(self, Step::Filter(filter) if filter.is_about_start())
    }
}

/// What has other values in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shape {
    Array,
    Object,
    Either,
}

impl Shape {
    /// Whether this is the first byte of such a value.
    fn starts_with(self, byte: u8) -> bool {
        byte == b'[' && self != Shape::Object || byte == b'{' && self != Shape::Array
    }
}

/// The most that a position can be.
const MOST: i64 = 1 << 40;

/// What a value becomes. If there are several, it's a list of these, which can only be the first two.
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
    /// The name of its type in DuckDB, and in PostgreSQL, where all numbers have the same one.
    Kind,
    PlainKind,
    /// How many values an array has, and 0 for everything else.
    Length,
    /// Whether it has this shape. Null is as if there was no value, and for everything else, there's an error as for a cast.
    Is(Shape),
    /// The keys of an object as a list. For an array, it's the places of the values if arrays count, and everything else has none.
    Keys(Shape),
    /// Whether the path leads to any value at all. It's only for paths that can lead to several, and there has to be a condition in it.
    Some,
    /// Whether the condition at the end of the path is true, which is one [on its own](Filter::alone). If that's unknown, it's as if there was no value.
    Holds,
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
const NOTHING: Bytes = Bytes { first: 0, rest: MISSING };

/// How much can be written after the last new string.
const SLACK: usize = 64;

/// Of the types that [`Form::Kind`] knows.
const LONGEST_NAME: usize = 8;

impl JsonFunction {
    pub fn ty(&self) -> Type {
        let ty = match self.form {
            Form::Json => Type::Json,
            Form::Text | Form::Kind | Form::PlainKind => Type::Text,
            Form::Cast(ty) => ty,
            Form::Whole | Form::Length => Type::Int64,
            Form::Is(_) => Type::Boolean,
            Form::Some | Form::Holds => return Type::Boolean,
            Form::Keys(_) => Type::list(Type::Text),
        };
        if self.has_several() { Type::list(ty) } else { ty }
    }

    /// Whether the path can lead to several values. Then the result is a list, also if there are none.
    pub fn has_several(&self) -> bool {
        self.path.iter().any(Step::is_several)
    }

    pub fn makes_list(&self) -> bool {
        matches!(self.ty(), Type::List(_))
    }

    /// Whether it needs a kernel of its own, which goes through more than one value.
    pub fn is_alone(&self) -> bool {
        self.makes_list() || self.has_several()
    }

    /// Whether only the simple version can do it. There can be a single condition in a path, and what comes after that has to be a single value.
    fn has_no_kernel(&self) -> bool {
        let Some(place) = self.path.iter().position(|step| matches!(step, Step::Everything | Step::Filter(_))) else { return false };
        let after = &self.path[place + 1..];
        match &self.path[place] {
            Step::Filter(filter) => filter.checks().is_none() || after.iter().any(Step::is_several) || matches!(after.first(), Some(Step::Position(_))),
            _ => true,
        }
    }

    /// Both functions together, if the other one takes the result of this one, which has to be JSON. `None` if it needs to know where that starts.
    pub fn then(&self, other: &JsonFunction) -> Option<JsonFunction> {
        debug_assert_eq!(self.form, Form::Json);
        let is_about_start = !self.path.is_empty() && other.path.iter().any(Step::is_about_start);
        (!is_about_start).then(|| JsonFunction { path: self.path.iter().chain(&*other.path).cloned().collect(), form: other.form })
    }

    /// A simple version, for tests, constants, and texts that are written in an unusual way.
    pub fn apply(&self, text: &[u8]) -> Found {
        parse::find(text, self)
    }

    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        match self.form {
            _ if self.makes_list() => collect::work_size(self, lens),
            Form::Cast(_) | Form::Is(_) => super::parse::work_size(lens, true, super::parse::AROUND),
            // What an escaped character stands for never takes more bytes, but there are names that take more than a number.
            _ => WorkSize { strings: lens.map(|len| len.max(LONGEST_NAME)).sum::<usize>() + SLACK, ..WorkSize::default() },
        }
    }

    /// The memory that the kernel reads apart from its input.
    pub fn memory(&self) -> Vec<Range<usize>> {
        let of_zone = if let Form::Cast(ty) = self.form && let Some(zone) = ty.zone() { memory_of(zone) } else { vec![] };
        let checks = self.path.iter().filter_map(|step| if let Step::Filter(filter) = step { filter.checks() } else { None });
        let constants: Vec<_> = checks.flat_map(|checks| checks.memory()).collect();
        [&kernels::generate::lines::json::memory()[..], &Converter::memory(), &convert::memory(), &find::memory(), &of_zone, &constants].concat()
    }

    /// Writes the result for a text that the kernel leaves out.
    fn find_unusual(&self, text: &Bytes, result: *mut Bytes, work: &mut TextWork) {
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
            Found::Text(found) => Bytes::new(copy(&found)),
            Found::Number(number) => Bytes { first: number as u64, rest: 0 },
            Found::Wrong(error) => Bytes { first: 0, rest: copy(&error).as_ptr() as u64 },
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
        self.functions.len() * size_of::<Bytes>()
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
pub fn find_unusual(functions: &[JsonFunction], texts: &[Bytes], results: *mut u8, work: &mut TextWork) {
    for (number, text) in texts.iter().enumerate() {
        let result = unsafe { results.cast::<Bytes>().add(number) };
        if let [function] = functions {
            function.find_unusual(text, result, work);
            continue;
        }
        let (record, size) = (work.strings.cast::<Bytes>(), functions.len() * size_of::<Bytes>());
        work.strings = unsafe { work.strings.add(size) };
        functions.iter().enumerate().for_each(|(entry, function)| function.find_unusual(text, unsafe { record.add(entry) }, work));
        unsafe { result.write_unaligned(Bytes { first: size as u64, rest: record as u64 }) };
    }
}

impl JsonFunction {
    /// What comes after the JSON, such as `->'a'->>0`.
    pub fn path_in_sql(&self) -> String {
        let step = |(number, step): (usize, &Step)| {
            let is_text = matches!(self.form, Form::Text | Form::Cast(_));
            let arrow = if number + 1 == self.path.len() && is_text { "->>" } else { "->" };
            match step {
                Step::Key(key) => format!("{arrow}'{key}'"),
                Step::Position(position) => format!("{arrow}{position}"),
                Step::Values(Shape::Array) => format!("{arrow}'$[*]'"),
                Step::Values(_) => format!("{arrow}'$.*'"),
                Step::Everything => format!("{arrow}'$..'"),
                Step::Filter(filter) => format!("{arrow}'$ ? ({})'", filter.text()),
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
            Step::Values(shape) => write!(f, "[* of {shape:?}]"),
            Step::Everything => write!(f, ".."),
            Step::Filter(filter) => write!(f, " {filter:?}"),
        })
    }
}

/// Reads a path such as `$.a."b c"[0][-1]`. As in DuckDB, `[#-1]` is the same as `[-1]`, and these stand for several values:
///
/// ```text
/// $[*]  $.*        all values of an array, and of an object
/// $..a  $..[0]     the same as $.a or $[0], but for the value and everything in it
/// $..*  $.**       everything in it
/// $ ? (@.a > 1)    the ones for which a condition is true, see [`Filter`]
/// ```
///
/// PostgreSQL writes `[last]` and `[last - 1]` instead of a negative number.
///
/// The error says what's wrong with it.
pub fn path(text: &str) -> Result<Vec<Step>, String> {
    let rest = text.strip_prefix('$').ok_or("it doesn't start with `$`")?;
    let (steps, rest) = steps(rest, false)?;
    if rest.is_empty() { Ok(steps) } else { Err(format!("`{rest}` doesn't start with `.` or `[`")) }
}

/// All steps at the start of a text, and what comes after them. `in_condition`, a key without quotes can only have letters and digits.
fn steps(text: &str, in_condition: bool) -> Result<(Vec<Step>, &str), String> {
    let (mut rest, mut steps) = (text, vec![]);
    while !rest.is_empty() {
        if let Some(after) = rest.trim_start().strip_prefix('?') {
            let (filter, after) = Filter::read(after)?;
            steps.push(Step::Filter(filter.into()));
            rest = after;
        } else if let Some(after) = rest.strip_prefix("..*").or_else(|| rest.strip_prefix(".**")) {
            // Before another step, the value itself counts as well.
            steps.push(Step::Everything);
            steps.extend(after.is_empty().then_some(Step::Values(Shape::Either)));
            rest = after;
        } else if let Some(after) = rest.strip_prefix("..").filter(|after| !after.is_empty() && !after.starts_with('.')) {
            steps.push(Step::Everything);
            // A key only has a single point in front of it.
            rest = if after.starts_with('[') { after } else { &rest[1..] };
        } else if let Some(after) = rest.strip_prefix(".*").filter(|after| in_condition || after.is_empty() || after.starts_with(['.', '[']) || start_of_filter(after) == Some(0)) {
            steps.push(Step::Values(Shape::Object));
            rest = after;
        } else if let Some(after) = rest.strip_prefix("[*]") {
            steps.push(Step::Values(Shape::Array));
            rest = after;
        } else if let Some(key) = rest.strip_prefix('.') {
            let (key, after) = if let Some(quoted) = key.strip_prefix('"') {
                quoted_key(quoted).ok_or("a key has no closing quote")?
            } else {
                let end = if in_condition { key.find(|char| !condition::is_in_name(char)) } else { key.find(['.', '[']) }.unwrap_or(key.len());
                let end = start_of_filter(&key[..end]).unwrap_or(end);
                (key[..end].to_string(), &key[end..])
            };
            if in_condition && after.starts_with('(') {
                return Err(format!("methods such as `{key}()` aren't supported"));
            }
            match &key[..] {
                "" if !rest.starts_with(".\"") => return Err("a key is missing after `.`".into()),
                _ => steps.push(Step::Key(key.into())),
            }
            rest = after;
        } else if let Some(position) = rest.strip_prefix('[') {
            let (position, after) = position.split_once(']').ok_or("`]` is missing")?;
            // The number of values is `#`, so there's only something at a place before that.
            let number = position.strip_prefix('#').filter(|number| number.starts_with('-')).unwrap_or(position);
            let from_last = position.strip_prefix("last").and_then(|before| if before.is_empty() { Some(0) } else { before.trim().strip_prefix('-')?.trim().parse::<u32>().ok() });
            let number = from_last.map(|before| -1 - before as i64).or_else(|| number.parse().ok());
            steps.push(self::position(number.ok_or_else(|| format!("`{position}` isn't a position"))?));
            rest = after;
        } else {
            break;
        }
    }
    Ok((steps, rest))
}

/// Where a condition starts after a key without quotes, as in `$.a ? (@ > 1)`. Unlike a question mark in a key, it has a parenthesis.
fn start_of_filter(text: &str) -> Option<usize> {
    let start = text.match_indices('?').map(|(at, _)| at).find(|at| text[at + 1..].trim_start().starts_with('('))?;
    Some(text[..start].trim_end().len())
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
            ("$.a[*].b", vec![key("a"), Step::Values(Shape::Array), key("b")]),
            ("$.*[0].a*", vec![Step::Values(Shape::Object), Step::Position(0), key("a*")]),
            ("$..a", vec![Step::Everything, key("a")]),
            (r#"$.a.."b c"[*]"#, vec![key("a"), Step::Everything, key("b c"), Step::Values(Shape::Array)]),
            ("$..[-1]", vec![Step::Everything, Step::Position(-1)]),
            ("$..*", vec![Step::Everything, Step::Values(Shape::Either)]),
            ("$.**.a", vec![Step::Everything, key("a")]),
        ] {
            assert_eq!(path(text), Ok(steps), "{text}");
        }
        for text in ["", "a", "$a", "$.", "$..", "$...a", "$.a.", "$[", "$[a]", "$[]", "$[#]", "$[0", "$[0]x", "$[**]", r#"$."a"#, "$[\"a\"]"] {
            assert!(path(text).is_err(), "{text}");
        }
    }
}
