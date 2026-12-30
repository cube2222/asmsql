//! Changes values in JSON: `a || b`, `a - 'key'`, `jsonb_set` and others. This is the simple version. Nearly all of them also have [kernels](super::splice).
//!
//! Most of them follow a path, and copy whatever is next to it:
//!
//! ```text
//! jsonb_set('{"a": 1, "b": {"c": [2], "d": 3}, "e": 4}', '{b,c}', '5')
//!
//! {"a":1,"b":{    "c":5    ,"d":3}  ,"e":4}
//! before it       new      after it, for each level
//! ```
//!
//! As for everything that we make, there are no spaces between the values of the result.

use super::{Shape, parse::{parts, unescaped}, string};
use crate::{
    Type,
    lists::{Item, List},
};
use std::collections::HashMap;

/// The arguments are JSON, except where it says something else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonChange {
    /// `a || b` in PostgreSQL. Two objects become one, with the values of the second one if both have the same key. Everything else becomes one array.
    Join,
    /// Changes a value as [RFC 7396](https://www.rfc-editor.org/rfc/rfc7396) says, given another one: objects are joined on all levels, a null removes a key, and all others replace what was there.
    Patch,
    /// An object without some keys, or an array without strings that are the same. They come second, as a list of texts.
    WithoutKeys,
    /// Without what's at a path, which comes second.
    Without(Path),
    /// With another value at a path. The path comes second, and the value third. `replaces` says what happens if there's a value, and `adds` if there's none.
    With { path: Path, replaces: bool, adds: bool },
    /// The same, but in an array, it comes before or after what's there.
    Insert { is_after: bool },
    /// No object in it has a null.
    WithoutNulls,
    /// With a line for each value, and four spaces for each level.
    Pretty,
}

/// How a list of texts says where something is, and what happens if that isn't there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Path {
    /// As in PostgreSQL: each one is a key in an object, and a place in an array. A new value can come after the last one of an array, or before the first one, however far away its place is.
    Texts,
    /// As in DuckDB: `.key` or `[0`, or `/0` for both. A new value has to come right after the last one of an array, which is always `[#`. Objects and arrays around it are made as well.
    Marked,
}

/// Leads from a value to one in it.
#[derive(Clone, Copy)]
enum Step<'a> {
    Key(&'a [u8]),
    Place(i64),
    /// After the last one.
    End,
}

impl<'a> Step<'a> {
    /// `None` if it can't be in this shape.
    fn new(text: &'a [u8], path: Path, is_object: bool) -> Option<Step<'a>> {
        let (mark, name) = if path == Path::Marked { (text[0], &text[1..]) } else { (b'/', text) };
        match (mark, is_object) {
            (b'.' | b'/', true) => Some(Step::Key(name)),
            (b'[', false) if name == b"#" => Some(Step::End),
            (b'[' | b'/', false) => str::from_utf8(name).ok()?.parse().ok().map(Step::Place),
            _ => None,
        }
    }
}

type Member<'a> = (Option<&'a [u8]>, &'a [u8]);

/// A new text. Commas are added where they have to be.
#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    /// A value, or anything else that comes between commas. No value ends with a bracket that opens, or with a colon.
    fn value(&mut self, value: &[u8]) {
        self.separate();
        self.compact(value);
    }

    fn separate(&mut self) {
        if !matches!(self.0.last(), None | Some(b'{' | b'[' | b':')) {
            self.0.push(b',');
        }
    }

    /// As it's written, with its quotes.
    fn key(&mut self, key: &[u8]) {
        self.separate();
        self.0.push(b'"');
        self.0.extend(key);
        self.0.extend(b"\":");
    }

    fn new_key(&mut self, key: &[u8]) {
        self.separate();
        self.0.extend(string::simple(key));
        self.0.push(b':');
    }

    fn member(&mut self, (key, value): Member) {
        if let Some(key) = key {
            self.key(key);
        }
        self.value(value);
    }

    /// Without spaces, except for those in strings.
    fn compact(&mut self, value: &[u8]) {
        let (mut in_string, mut is_escaped) = (false, false);
        for byte in value {
            if in_string || !matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                self.0.push(*byte);
            }
            in_string ^= *byte == b'"' && !is_escaped;
            is_escaped = in_string && *byte == b'\\' && !is_escaped;
        }
    }
}

fn is_nested(value: &[u8]) -> bool {
    matches!(value[0], b'{' | b'[')
}

/// The bracket that closes this value.
fn closing(value: &[u8]) -> u8 {
    if value[0] == b'{' { b'}' } else { b']' }
}

/// The values of a list of texts, without nulls.
fn texts(list: &[u8]) -> Vec<&[u8]> {
    List::new(Type::Text, list).iter().flatten().map(|item| if let Item::Bytes(bytes) = item { bytes } else { unreachable!("they are texts") }).collect()
}

impl JsonChange {
    /// How many texts it needs.
    pub fn texts(self) -> usize {
        match self {
            JsonChange::WithoutNulls | JsonChange::Pretty => 1,
            JsonChange::Join | JsonChange::Patch | JsonChange::WithoutKeys | JsonChange::Without(_) => 2,
            JsonChange::With { .. } | JsonChange::Insert { .. } => 3,
        }
    }

    /// How it's called in SQL. The other ones are operators.
    pub fn name(self) -> Result<&'static str, &'static str> {
        Ok(match self {
            JsonChange::Join => return Err("||"),
            JsonChange::WithoutKeys => return Err("-"),
            JsonChange::Without(Path::Texts) => return Err("#-"),
            JsonChange::Without(Path::Marked) => "json_remove",
            JsonChange::With { path: Path::Texts, .. } => "jsonb_set",
            JsonChange::With { replaces: false, .. } => "json_insert",
            JsonChange::With { adds: false, .. } => "json_replace",
            JsonChange::With { .. } => "json_set",
            JsonChange::Insert { .. } => "jsonb_insert",
            JsonChange::Patch => "json_merge_patch",
            JsonChange::WithoutNulls => "json_strip_nulls",
            JsonChange::Pretty => "json_pretty",
        })
    }

    /// The most that the result can take.
    pub fn longest(self, given: &[&[u8]]) -> usize {
        match self {
            JsonChange::Pretty => {
                let mut len = 0;
                pretty(given[0], &mut |piece| len += piece.len());
                len
            }
            // A new key can have six bytes for one that has to be escaped, and up to five around it. Of a list, each text takes at least four.
            JsonChange::With { .. } | JsonChange::Insert { .. } => given[0].len() + 6 * given[1].len() + given[2].len() + 8,
            _ => given.iter().map(|text| text.len()).sum::<usize>() + 8,
        }
    }

    pub fn apply(self, given: &[&[u8]]) -> Vec<u8> {
        let value = given[0].trim_ascii();
        let mut out = Writer::default();
        // There's no such JSON, but it can stand for a null, whose result nobody needs.
        if value.is_empty() {
            return vec![];
        }
        match self {
            JsonChange::Join => join(&mut out, value, given[1].trim_ascii()),
            JsonChange::Patch => patch(&mut out, value, given[1].trim_ascii()),
            JsonChange::WithoutKeys => without_keys(&mut out, value, &texts(given[1])),
            JsonChange::Without(path) | JsonChange::With { path, .. } => self.at_path(&mut out, value, &texts(given[1]), path, given.get(2).copied()),
            JsonChange::Insert { .. } => self.at_path(&mut out, value, &texts(given[1]), Path::Texts, given.get(2).copied()),
            JsonChange::WithoutNulls => without_nulls(&mut out, value),
            JsonChange::Pretty => pretty(value, &mut |piece| match piece {
                Piece::Bytes(bytes) => out.0.extend(bytes),
                Piece::Line { level } => {
                    out.0.push(b'\n');
                    out.0.resize(out.0.len() + level * INDENT, b' ');
                }
            }),
        }
        out.0
    }

    fn at_path(self, out: &mut Writer, value: &[u8], path: &[&[u8]], how: Path, new: Option<&[u8]>) {
        let (mut at, mut rest) = (value, path.iter());
        // What comes after the path on each level.
        let mut after: Vec<(Vec<Member>, u8)> = vec![];
        let is_done = loop {
            let Some(step) = rest.next().filter(|_| is_nested(at)).and_then(|text| Step::new(text, how, at[0] == b'{')) else { break false };
            let mut members = parts(at, Shape::Either);
            let found = match step {
                Step::Key(key) => {
                    let is_same = |(other, _): &Member| other.is_some_and(|other| unescaped(other) == key);
                    let found = members.iter().position(is_same);
                    // If there are several with the same key, only the first one counts.
                    let mut number = 0;
                    members.retain(|member| {
                        number += 1;
                        found.is_none_or(|found| number <= found + 1) || !is_same(member)
                    });
                    found
                }
                Step::Place(place) => usize::try_from(if place < 0 { place + members.len() as i64 } else { place }).ok().filter(|place| *place < members.len()),
                Step::End => None,
            };
            let is_last = rest.len() == 0;
            let Some(found) = found else {
                if !self.adds() || !is_last && how == Path::Texts {
                    break false;
                }
                let comes_first = match step {
                    Step::Place(place) if how == Path::Texts => place < 0,
                    Step::Place(place) if place != members.len() as i64 => break false,
                    _ => false,
                };
                let Some(brackets) = around(rest.as_slice()) else { break false };
                out.separate();
                out.0.push(at[0]);
                if !comes_first {
                    members.drain(..).for_each(|member| out.member(member));
                }
                if let Step::Key(key) = step {
                    out.new_key(key);
                }
                brackets.iter().for_each(|step| match step {
                    Step::Key(key) => {
                        out.separate();
                        out.0.push(b'{');
                        out.new_key(key);
                    }
                    _ => {
                        out.separate();
                        out.0.push(b'[');
                    }
                });
                out.value(new.expect("only a new value is added"));
                out.0.extend(brackets.iter().rev().map(|step| if let Step::Key(_) = step { b'}' } else { b']' }));
                after.push((members, closing(at)));
                break true;
            };
            let (key, next) = members[found];
            if is_last && !self.changes(at[0] == b'{') {
                break false;
            }
            out.separate();
            out.0.push(at[0]);
            members.drain(..found).for_each(|member| out.member(member));
            after.push((members.split_off(1), closing(at)));
            if is_last {
                match (self, new) {
                    (JsonChange::Insert { is_after }, Some(new)) => if is_after { [next, new] } else { [new, next] }.iter().for_each(|value| out.value(value)),
                    (_, Some(new)) => out.member((key, new)),
                    (_, None) => {}
                }
                break true;
            }
            if let Some(key) = key {
                out.key(key);
            }
            at = next;
        };
        if !is_done {
            out.0.clear();
            return out.compact(value);
        }
        for (members, closing) in after.into_iter().rev() {
            members.into_iter().for_each(|member| out.member(member));
            out.0.push(closing);
        }
    }

    /// Whether there can be a value where there was none.
    fn adds(self) -> bool {
        matches!(self, JsonChange::With { adds: true, .. } | JsonChange::Insert { .. })
    }

    /// Whether anything happens to a value that's there.
    fn changes(self, in_object: bool) -> bool {
        match self {
            JsonChange::With { replaces, .. } => replaces,
            JsonChange::Insert { .. } => !in_object,
            _ => true,
        }
    }
}

/// What has to be made around a new value for the rest of its path. Only a first value can be in a new array.
fn around<'a>(path: &[&'a [u8]]) -> Option<Vec<Step<'a>>> {
    path.iter().map(|text| Step::new(text, Path::Marked, true).or_else(|| Step::new(text, Path::Marked, false)).filter(|step| !matches!(step, Step::Place(place) if *place != 0))).collect()
}

fn join(out: &mut Writer, first: &[u8], second: &[u8]) {
    if first[0] != b'{' || second.first() != Some(&b'{') {
        out.0.push(b'[');
        for value in [first, second] {
            if value.first() == Some(&b'[') { parts(value, Shape::Array).into_iter().for_each(|part| out.member(part)) } else { out.value(value) }
        }
        return out.0.push(b']');
    }
    let of_second = parts(second, Shape::Object);
    let mut new = by_key(&of_second);
    out.0.push(b'{');
    for (key, value) in parts(first, Shape::Object) {
        let new = new.remove(&unescaped(key.expect("it's in an object")));
        out.member((key, new.unwrap_or(value)));
    }
    for (key, _) in of_second {
        if let Some(value) = new.remove(&unescaped(key.expect("it's in an object"))) {
            out.member((key, value));
        }
    }
    out.0.push(b'}');
}

/// The values of an object. If there are several with the same key, only the first one counts.
fn by_key<'a>(members: &[Member<'a>]) -> HashMap<Vec<u8>, &'a [u8]> {
    let mut values = HashMap::new();
    for (key, value) in members {
        values.entry(unescaped(key.expect("it's in an object"))).or_insert(*value);
    }
    values
}

fn without_keys(out: &mut Writer, value: &[u8], keys: &[&[u8]]) {
    if !is_nested(value) {
        return out.compact(value);
    }
    let is_in = |text: &[u8]| keys.contains(&&unescaped(text)[..]);
    out.0.push(value[0]);
    for (key, value) in parts(value, Shape::Either) {
        let is_gone = if let Some(key) = key { is_in(key) } else { value[0] == b'"' && is_in(&value[1..value.len() - 1]) };
        if !is_gone {
            out.member((key, value));
        }
    }
    out.0.push(closing(value));
}

/// What's left to write. This goes from one to the next, so that it doesn't matter how deep the values are nested.
enum Task<'a> {
    Key(&'a [u8]),
    Copy(&'a [u8]),
    Close(u8),
    /// A value of the first one, if there is one, and of the second one.
    Patch(Option<&'a [u8]>, &'a [u8]),
}

fn patch(out: &mut Writer, value: &[u8], by: &[u8]) {
    let mut tasks = vec![Task::Patch(Some(value), by)];
    while let Some(task) = tasks.pop() {
        let (value, by) = match task {
            Task::Key(key) => {
                out.key(key);
                continue;
            }
            Task::Close(bracket) => {
                out.0.push(bracket);
                continue;
            }
            Task::Patch(value, by) if by.first() == Some(&b'{') => (value, by),
            Task::Copy(value) | Task::Patch(_, value) => {
                out.value(value);
                continue;
            }
        };
        out.separate();
        out.0.push(b'{');
        let of_patch = parts(by, Shape::Object);
        let mut new = by_key(&of_patch);
        let start = tasks.len();
        for (key, old) in value.map_or(vec![], |value| parts(value, Shape::Object)) {
            let key = key.expect("it's in an object");
            match new.remove(&unescaped(key)) {
                None => tasks.extend([Task::Key(key), Task::Copy(old)]),
                Some(b"null") => {}
                Some(by) => tasks.extend([Task::Key(key), Task::Patch(Some(old), by)]),
            }
        }
        for (key, _) in of_patch {
            let key = key.expect("it's in an object");
            if let Some(by) = new.remove(&unescaped(key)) && by != b"null" {
                tasks.extend([Task::Key(key), Task::Patch(None, by)]);
            }
        }
        tasks.push(Task::Close(b'}'));
        tasks[start..].reverse();
    }
}

fn without_nulls(out: &mut Writer, value: &[u8]) {
    let mut tasks = vec![Task::Copy(value)];
    while let Some(task) = tasks.pop() {
        match task {
            Task::Copy(value) if is_nested(value) => {
                out.separate();
                out.0.push(value[0]);
                let start = tasks.len();
                for (key, value) in parts(value, Shape::Either) {
                    match key {
                        Some(_) if value == b"null" => {}
                        Some(key) => tasks.extend([Task::Key(key), Task::Copy(value)]),
                        None => tasks.push(Task::Copy(value)),
                    }
                }
                tasks.push(Task::Close(closing(value)));
                tasks[start..].reverse();
            }
            Task::Copy(value) => out.value(value),
            Task::Key(key) => out.key(key),
            Task::Close(bracket) => out.0.push(bracket),
            Task::Patch(..) => unreachable!("nothing is patched"),
        }
    }
}

/// How many spaces each level has.
const INDENT: usize = 4;

/// A part of a text for people.
enum Piece<'a> {
    Bytes(&'a [u8]),
    /// A new line, and the spaces at its start.
    Line { level: usize },
}

impl Piece<'_> {
    fn len(&self) -> usize {
        match self {
            Piece::Bytes(bytes) => bytes.len(),
            Piece::Line { level } => 1 + level * INDENT,
        }
    }
}

fn pretty(value: &[u8], write: &mut dyn FnMut(Piece)) {
    let (mut level, mut at) = (0usize, 0);
    while let Some(byte) = value.get(at) {
        let start = at;
        at += 1;
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' => {}
            b'{' | b'[' => {
                let next = value[at..].iter().position(|byte| !byte.is_ascii_whitespace()).map_or(value.len(), |spaces| at + spaces);
                if let Some(b'}' | b']') = value.get(next) {
                    write(Piece::Bytes(&[*byte, value[next]]));
                    at = next + 1;
                } else {
                    level += 1;
                    write(Piece::Bytes(&[*byte]));
                    write(Piece::Line { level });
                }
            }
            b'}' | b']' => {
                level = level.saturating_sub(1);
                write(Piece::Line { level });
                write(Piece::Bytes(&[*byte]));
            }
            b',' => {
                write(Piece::Bytes(b","));
                write(Piece::Line { level });
            }
            b':' => write(Piece::Bytes(b": ")),
            b'"' => {
                while let Some(byte) = value.get(at) {
                    at += 1 + (*byte == b'\\') as usize;
                    if *byte == b'"' {
                        break;
                    }
                }
                at = at.min(value.len());
                write(Piece::Bytes(&value[start..at]));
            }
            _ => write(Piece::Bytes(&[*byte])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lists::list_of;

    fn list(texts: &[&str]) -> Vec<u8> {
        list_of(Type::Text, &texts.iter().map(|text| Some(Item::Bytes(text.as_bytes()))).collect::<Vec<_>>())
    }

    #[track_caller]
    fn check(change: JsonChange, given: &[&[u8]], expected: &str) {
        let result = change.apply(given);
        assert_eq!(String::from_utf8_lossy(&result), expected);
        assert!(result.len() <= change.longest(given), "{expected} takes {} bytes", result.len());
    }

    /// All expected results are the ones of PostgreSQL, apart from their spaces.
    #[test]
    fn at_texts() {
        let set = |adds| JsonChange::With { path: Path::Texts, replaces: true, adds };
        for (change, value, path, new, expected) in [
            (set(true), r#"{"a": 1}"#, &["a"][..], "2", r#"{"a":2}"#),
            (set(true), r#"{"a": 1}"#, &["b"], "2", r#"{"a":1,"b":2}"#),
            (set(false), r#"{"a": 1}"#, &["b"], "2", r#"{"a":1}"#),
            (set(true), r#"{"a": 1}"#, &["b", "c"], "2", r#"{"a":1}"#),
            (set(true), r#"{"a": 1}"#, &["a", "b"], "2", r#"{"a":1}"#),
            (set(true), r#"{"a": 1}"#, &[], "2", r#"{"a":1}"#),
            (set(true), "[1, 2]", &["0"], "9", "[9,2]"),
            (set(true), "[1, 2]", &["5"], "9", "[1,2,9]"),
            (set(true), "[1, 2]", &["-5"], "9", "[9,1,2]"),
            (set(true), "[1, 2]", &["-1"], "9", "[1,9]"),
            (set(false), "[1, 2]", &["5"], "9", "[1,2]"),
            (set(true), r#"{"x": 0, "a": [1, {"b": "a, \"b\" "}, {"c": [ ] }], "y": { }}"#, &["a", "1", "b"], r#"{"n": [ ]}"#, r#"{"x":0,"a":[1,{"b":{"n":[]}},{"c":[]}],"y":{}}"#),
            (set(true), "{}", &["\"\n"], "1", r#"{"\"\n":1}"#),
            (set(true), "[]", &["0"], "1", "[1]"),
            (set(true), r#"{"\u0061": 1, "b": 2, "a": 3}"#, &["a"], "5", r#"{"\u0061":5,"b":2}"#),
            (JsonChange::Insert { is_after: false }, r#"{"a": [0, 1, 2]}"#, &["a", "1"], "9", r#"{"a":[0,9,1,2]}"#),
            (JsonChange::Insert { is_after: true }, r#"{"a": [0, 1, 2]}"#, &["a", "1"], "9", r#"{"a":[0,1,9,2]}"#),
            (JsonChange::Insert { is_after: false }, r#"{"a": [0, 1, 2]}"#, &["a", "-1"], "9", r#"{"a":[0,1,9,2]}"#),
            (JsonChange::Insert { is_after: true }, r#"{"a": [0, 1, 2]}"#, &["a", "-1"], "9", r#"{"a":[0,1,2,9]}"#),
            (JsonChange::Insert { is_after: false }, r#"{"a": [0, 1, 2]}"#, &["a", "9"], "9", r#"{"a":[0,1,2,9]}"#),
            (JsonChange::Insert { is_after: false }, r#"{"a": 1}"#, &["b"], "9", r#"{"a":1,"b":9}"#),
        ] {
            check(change, &[value.as_bytes(), &list(path), new.as_bytes()], expected);
        }
        for (value, path, expected) in [
            (r#"{"a": {"b": [1, 2, 3]}}"#, &["a", "b", "1"][..], r#"{"a":{"b":[1,3]}}"#),
            (r#"{"a": {"b": [1, 2, 3]}}"#, &["a", "b", "-1"], r#"{"a":{"b":[1,2]}}"#),
            (r#"{"a": {"b": [1, 2, 3]}}"#, &["a", "x", "-1"], r#"{"a":{"b":[1,2,3]}}"#),
            (r#"{"a": {"b": [1, 2, 3]}}"#, &["a"], "{}"),
            (r#"{"a": 1}"#, &[], r#"{"a":1}"#),
        ] {
            check(JsonChange::Without(Path::Texts), &[value.as_bytes(), &list(path)], expected);
        }
    }

    /// All expected results are the ones of DuckDB.
    #[test]
    fn at_marked_steps() {
        let with = |replaces, adds| JsonChange::With { path: Path::Marked, replaces, adds };
        for (change, value, path, expected) in [
            (with(true, true), r#"{"a": 1, "b": 2}"#, &[".a"][..], r#"{"a":5,"b":2}"#),
            (with(true, true), "[1, 2]", &["[7"], "[1,2]"),
            (with(true, true), "[1, 2]", &["[2"], "[1,2,5]"),
            (with(true, true), "[1, 2]", &["[#"], "[1,2,5]"),
            (with(true, true), "[1, 2]", &["[-1"], "[1,5]"),
            (with(true, true), "[1, 2]", &["[-5"], "[1,2]"),
            (with(true, true), r#"{"a": 1}"#, &[".a", ".b"], r#"{"a":1}"#),
            (with(true, true), "[1]", &[".a"], "[1]"),
            (with(true, true), r#"{"a": 1}"#, &["[0"], r#"{"a":1}"#),
            (with(true, true), r#"{"a": 1}"#, &[".b", "[0"], r#"{"a":1,"b":[5]}"#),
            (with(true, true), r#"{"a": 1}"#, &[".b", "[1", ".c"], r#"{"a":1}"#),
            (with(true, true), r#"{"a": 1}"#, &[".b", ".c", ".d"], r#"{"a":1,"b":{"c":{"d":5}}}"#),
            (with(true, true), "5", &[".a"], "5"),
            (with(true, true), r#"{"a": 1, "a": 2}"#, &[".a"], r#"{"a":5}"#),
            (with(false, true), r#"{"a": 1}"#, &[".a"], r#"{"a":1}"#),
            (with(false, true), "[1, 2]", &["[0"], "[1,2]"),
            (with(false, true), r#"{"a": 1}"#, &[".b", ".c"], r#"{"a":1,"b":{"c":5}}"#),
            (with(true, false), r#"{"a": 1}"#, &[".a"], r#"{"a":5}"#),
            (with(true, false), r#"{"a": 1}"#, &[".b"], r#"{"a":1}"#),
            (with(true, true), r#"{"a": [1]}"#, &["/a", "/0"], r#"{"a":[5]}"#),
        ] {
            check(change, &[value.as_bytes(), &list(path), b"5"], expected);
        }
        check(JsonChange::Without(Path::Marked), &[br#"{"a": 1, "a": 2, "b": 3}"#, &list(&[".a"])], r#"{"b":3}"#);
    }

    #[test]
    fn whole_values() {
        for (first, second, expected) in [
            (r#"{"a": 1, "b": 2}"#, r#"{"b": 3, "c": [4, 5]}"#, r#"{"a":1,"b":3,"c":[4,5]}"#),
            (r#"{"a": {"x": 1}}"#, r#"{"a": {"y": 2}}"#, r#"{"a":{"y":2}}"#),
            ("[1, 2]", "[3]", "[1,2,3]"),
            ("[1, 2]", r#"{"a": 1}"#, r#"[1,2,{"a":1}]"#),
            (r#"{"a": 1}"#, "[]", r#"[{"a":1}]"#),
            ("null", "null", "[null,null]"),
            ("{}", "{}", "{}"),
            ("[]", "[]", "[]"),
        ] {
            check(JsonChange::Join, &[first.as_bytes(), second.as_bytes()], expected);
        }
        // These are from the standard.
        for (first, second, expected) in [
            (r#"{"a":"b"}"#, r#"{"a":"c"}"#, r#"{"a":"c"}"#),
            (r#"{"a":"b"}"#, r#"{"b":"c"}"#, r#"{"a":"b","b":"c"}"#),
            (r#"{"a":"b"}"#, r#"{"a":null}"#, "{}"),
            (r#"{"a":"b","b":"c"}"#, r#"{"a":null}"#, r#"{"b":"c"}"#),
            (r#"{"a":["b"]}"#, r#"{"a":"c"}"#, r#"{"a":"c"}"#),
            (r#"{"a":"c"}"#, r#"{"a":["b"]}"#, r#"{"a":["b"]}"#),
            (r#"{"a":{"b":"c"}}"#, r#"{"a":{"b":"d","c":null}}"#, r#"{"a":{"b":"d"}}"#),
            (r#"{"a":[{"b":"c"}]}"#, r#"{"a":[1]}"#, r#"{"a":[1]}"#),
            (r#"["a","b"]"#, r#"["c","d"]"#, r#"["c","d"]"#),
            (r#"{"a":"b"}"#, r#"["c"]"#, r#"["c"]"#),
            (r#"{"a":"foo"}"#, "null", "null"),
            (r#"{"a":"foo"}"#, r#""bar""#, r#""bar""#),
            (r#"{"e":null}"#, r#"{"a":1}"#, r#"{"e":null,"a":1}"#),
            ("[1,2]", r#"{"a":"b","c":null}"#, r#"{"a":"b"}"#),
            ("{}", r#"{"a":{"bb":{"ccc":null}}}"#, r#"{"a":{"bb":{}}}"#),
        ] {
            check(JsonChange::Patch, &[first.as_bytes(), second.as_bytes()], expected);
        }
        check(JsonChange::WithoutKeys, &[r#"["a", "b", 1, "a", ["a"]]"#.as_bytes(), &list(&["a", "1"])], r#"["b",1,["a"]]"#);
        check(JsonChange::WithoutKeys, &[r#"{"a": 1, "b": {"a": 2}, "c": 3}"#.as_bytes(), &list(&["a", "c"])], r#"{"b":{"a":2}}"#);
        check(JsonChange::WithoutNulls, &[br#"{"a": null, "b": [null, {"c": null, "d": "null"}], "e": {}}"#], r#"{"b":[null,{"d":"null"}],"e":{}}"#);
        check(JsonChange::Pretty, &[br#"{"a": [1,{"b":"x, {\"}"} ], "c" : { }, "d":[ ]}"#], "{\n    \"a\": [\n        1,\n        {\n            \"b\": \"x, {\\\"}\"\n        }\n    ],\n    \"c\": {},\n    \"d\": []\n}");
        check(JsonChange::Pretty, &[b" -1.5e3 "], "-1.5e3");
    }

    /// Levels aren't a problem, however many there are.
    #[test]
    fn deep_values() {
        let deep = format!("{}1{}", "{\"a\":".repeat(3000), "}".repeat(3000));
        check(JsonChange::Patch, &[b"{}", deep.as_bytes()], &deep);
        check(JsonChange::Patch, &[deep.as_bytes(), deep.as_bytes()], &deep);
        check(JsonChange::WithoutNulls, &[deep.as_bytes()], &deep);
    }
}
