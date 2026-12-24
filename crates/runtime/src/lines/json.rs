//! JSON with an object in each line.
//!
//! This is a simple version, which looks at one key after the other.

use super::{
    Broken, Finder, Format, Found, Lines, Read, Unescaped, Value,
    sample::Sample,
    search::{find, find_far},
    split::{STATES, Shape, State},
};
use crate::{Result, Type};
use compiler::{Converter, Guess, ends};
use std::collections::HashMap;

/// `{}` and a line break.
pub const SHORTEST_LINE: usize = 3;

/// What ends numbers and other values without quotes, and what ends strings. Nothing can be both.
const ENDS: [u8; 256] = ends(b",}] \t\r\n", false);
const STRING_ENDS: [u8; 256] = ends(b"", true);

pub struct Json {
    columns: Vec<(String, Kind)>,
}

/// What the values of a field in the sample have in common, apart from nulls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// There were none.
    Nothing,
    /// Numbers, or `true` and `false`.
    Plain(Type),
    /// Strings. If all of them are dates, the column has dates, and otherwise what the strings stand for.
    Strings(Type),
    /// Objects, lists, or a mix of several kinds. The column has the text of each value exactly as it is in the file, so
    /// strings keep their quotes. This is meant to become a type of its own.
    Raw,
}

impl Kind {
    /// For a field that has both.
    fn or(self, other: Kind) -> Kind {
        match (self, other) {
            (Kind::Nothing, kind) | (kind, Kind::Nothing) => kind,
            (Kind::Plain(a), Kind::Plain(b)) if a != Type::Boolean && b != Type::Boolean => Kind::Plain(if a == b { a } else { Type::Float64 }),
            (Kind::Strings(a), Kind::Strings(b)) => Kind::Strings(if a == b { a } else { Type::Text }),
            _ if self == other => self,
            _ => Kind::Raw,
        }
    }

    fn ty(self) -> Type {
        match self {
            Kind::Plain(ty) | Kind::Strings(ty) => ty,
            Kind::Nothing | Kind::Raw => Type::Text,
        }
    }
}

impl Json {
    /// Also returns the names and types of the columns.
    pub fn new(samples: &[Sample]) -> Result<(Json, Vec<(String, Type)>)> {
        let mut columns: Vec<(String, Kind)> = vec![];
        // For each name, the number of its column, and the last line that had it.
        let mut known: HashMap<Vec<u8>, (usize, usize)> = HashMap::new();
        let mut before = 0;
        for sample in samples {
            let mut add = |line: usize, name: &[u8], kind: Kind| {
                let (number, last) = known.entry(name.to_vec()).or_insert_with(|| {
                    columns.push((String::from_utf8_lossy(name).into(), Kind::Nothing));
                    (columns.len() - 1, 0)
                });
                // If a key comes twice, the first one counts.
                if std::mem::replace(last, before + line) != before + line {
                    columns[*number].1 = columns[*number].1.or(kind);
                }
            };
            let lines = find_kinds(sample, &mut add).map_err(|Broken { at, what }| sample.error(at, what))?;
            before += lines;
        }
        let types = columns.iter().map(|(name, kind)| (name.clone(), kind.ty())).collect();
        Ok((Json { columns }, types))
    }
}

/// Goes through all values in a sample, and passes on the number of the line, starting at 1, the name, and the kind. Returns
/// how many lines there are.
fn find_kinds(sample: &Sample, add: &mut dyn FnMut(usize, &[u8], Kind)) -> Read<usize> {
    let bytes = without_mark(sample.bytes());
    let skipped = sample.bytes().len() - bytes.len();
    let mut memory = Unescaped::default();
    memory.start(bytes.len());
    let (mut at, mut count) = (0, 0);
    let mut go_through = || -> Read<()> {
        while at < bytes.len() && count < sample.lines {
            if let Some(mut object) = Object::start(bytes, at)? {
                count += 1;
                while let Some((key, place)) = object.next()? {
                    let kind = match bytes[place] {
                        // Numbers in quotes stay strings, because someone wanted them to be.
                        b'"' => match Guess::new(string(bytes, place, &mut memory)?) {
                            Guess::Is(Type::Date) => Kind::Strings(Type::Date),
                            _ => Kind::Strings(Type::Text),
                        },
                        b'{' | b'[' => Kind::Raw,
                        _ => match raw(bytes, place)? {
                            b"null" => Kind::Nothing,
                            text => match Guess::new(text) {
                                Guess::Is(ty) if ty != Type::Text && ty != Type::Date => Kind::Plain(ty),
                                _ => return Err(Broken { at: place, what: "this isn't a value in JSON" }),
                            },
                        },
                    };
                    let mut unescaped = Unescaped::default();
                    unescaped.start(key.len());
                    add(count, name(&bytes[key], &mut unescaped), kind);
                }
            }
            at = find_far(bytes, at, b'\n').expect("each line has an end") + 1;
        }
        Ok(())
    };
    go_through().map_err(|broken| Broken { at: broken.at + skipped, ..broken })?;
    Ok(count)
}

/// Some files start with a mark that says that they're UTF-8.
pub fn without_mark(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

impl Format for Json {
    /// A line break in a string has to be escaped.
    fn has_states(&self) -> bool {
        false
    }

    fn shape(&self, piece: &[u8], state: State) -> Shape {
        let first = find_far(piece, 0, b'\n');
        let lines = first.map(|first| first + 1..piece.iter().rposition(|byte| *byte == b'\n').unwrap() + 1);
        Shape { end: state, lines, has_quotes: false }
    }

    fn shapes(&self, _: &[u8]) -> [Shape; STATES] {
        unreachable!("there's only one state")
    }

    fn first_line<'a>(&self, line: &'a [u8]) -> Read<&'a [u8]> {
        Ok(without_mark(line))
    }

    fn finder(&self, fields: &[(usize, usize)]) -> Box<dyn Finder> {
        Box::new(JsonFinder { fields: fields.iter().map(|(place, column)| (*place, self.columns[*column].0.clone().into_bytes())).collect() })
    }

    fn converter(&self, column: usize) -> (Option<Converter>, &[u8; 256]) {
        match self.columns[column].1 {
            Kind::Plain(ty) => (Converter::new(ty), &ENDS),
            Kind::Strings(ty) => (Some(Converter::new(ty).unwrap_or(Converter::JsonText)), &STRING_ENDS),
            Kind::Nothing | Kind::Raw => (None, &ENDS),
        }
    }

    fn value<'a>(&self, column: usize, Lines { bytes, .. }: Lines<'a>, place: usize, memory: &'a mut Unescaped) -> Read<Value<'a>> {
        let kind = self.columns[column].1;
        match bytes[place] {
            // A missing field.
            b'\n' => return Ok(Value::Null),
            b'"' if let Kind::Strings(_) = kind => return string(bytes, place, memory).map(Value::Text),
            _ => {}
        }
        let text = raw(bytes, place)?;
        Ok(match kind {
            _ if text == b"null" => Value::Null,
            Kind::Nothing | Kind::Raw => Value::Text(text),
            Kind::Plain(_) if !matches!(text[0], b'"' | b'{' | b'[') => Value::Text(text),
            Kind::Plain(_) | Kind::Strings(_) => Value::Misfit(text),
        })
    }
}

/// The text of a value exactly as it is in the file.
fn raw(bytes: &[u8], place: usize) -> Read<&[u8]> {
    Ok(&bytes[place..value_end(bytes, place)?])
}

/// What a string stands for.
fn string<'a>(bytes: &'a [u8], place: usize, memory: &'a mut Unescaped) -> Read<&'a [u8]> {
    let (end, escapes) = string_end(bytes, place + 1)?;
    let text = &bytes[place + 1..end];
    if escapes { unescape(text, memory).ok_or(Broken { at: place, what: "this string has an invalid escaped character" }) } else { Ok(text) }
}

struct JsonFinder {
    /// The number of each field, and its name.
    fields: Vec<(usize, Vec<u8>)>,
}

/// Places that aren't known yet. No value is there, because the line starts with a bracket.
const NOWHERE: u32 = 0;

impl Finder for JsonFinder {
    fn next(&self, lines: Lines, mut at: usize, most: usize, found: &mut Found) -> Read<usize> {
        while at < lines.bytes.len() && found.starts.len() < most {
            let mut end = at;
            if let Some(object) = Object::start(lines.bytes, at)? {
                found.starts.push(at as u32);
                end = self.find_in(object, found.starts.len() - 1, &mut found.places)?;
            }
            at = find_far(lines.bytes, end, b'\n').expect("each line has an end") + 1;
        }
        Ok(at)
    }

    fn find(&self, lines: Lines, rows: &[u32], found: &mut Found) -> Read<()> {
        for &row in rows {
            let object = Object::start(lines.bytes, found.starts[row as usize] as usize)?.expect("every row has an object");
            self.find_in(object, row as usize, &mut found.places)?;
        }
        Ok(())
    }
}

impl JsonFinder {
    /// Finds the fields in an object, and returns a place that's still in the same line.
    fn find_in(&self, mut object: Object, row: usize, places: &mut [Vec<u32>]) -> Read<usize> {
        self.fields.iter().for_each(|(number, _)| places[*number][row] = NOWHERE);
        let mut missing = self.fields.len();
        while missing > 0 {
            let Some((key, place)) = object.next()? else {
                let end = find_far(object.bytes, object.at, b'\n').expect("each line has an end");
                for (number, _) in &self.fields {
                    if places[*number][row] == NOWHERE {
                        places[*number][row] = end as u32;
                    }
                }
                return Ok(end);
            };
            let key = &object.bytes[key];
            let is_named = |field: &&(usize, Vec<u8>)| key == field.1 || key.contains(&b'\\') && is_escaped(key, &field.1);
            // If a key comes twice, the first one counts.
            if let Some((number, _)) = self.fields.iter().find(is_named)
                && places[*number][row] == NOWHERE
            {
                places[*number][row] = place as u32;
                missing -= 1;
            }
        }
        Ok(object.at)
    }
}

/// The fields of an object, one after the other.
struct Object<'a> {
    bytes: &'a [u8],
    /// Where the current value starts, or right after the first bracket.
    at: usize,
    is_first: bool,
}

const NOT_AN_OBJECT: &str = "this isn't an object. Files need to have one JSON object in each line";

impl<'a> Object<'a> {
    /// The object in a line, or `None` if there's nothing in it.
    fn start(bytes: &'a [u8], line: usize) -> Read<Option<Self>> {
        let at = skip_spaces(bytes, line);
        match bytes[at] {
            b'{' => Ok(Some(Object { bytes, at: at + 1, is_first: true })),
            b'\n' => Ok(None),
            _ => Err(Broken { at, what: NOT_AN_OBJECT }),
        }
    }

    /// Where the next key is, without its quotes, and where its value starts.
    fn next(&mut self) -> Read<Option<(std::ops::Range<usize>, usize)>> {
        let bytes = self.bytes;
        let mut at = self.at;
        if !self.is_first {
            at = value_end(bytes, at)?;
        }
        at = skip_spaces(bytes, at);
        match bytes[at] {
            b'}' => {
                self.at = at;
                return Ok(None);
            }
            b',' if !self.is_first => at = skip_spaces(bytes, at + 1),
            _ if self.is_first => {}
            _ => return Err(Broken { at, what: "there should be a comma or a closing bracket" }),
        }
        if bytes[at] != b'"' {
            return Err(Broken { at, what: if bytes[at] == b'\n' { NOT_AN_OBJECT } else { "there should be a key in quotes" } });
        }
        let start = at + 1;
        let (end, _) = string_end(bytes, start)?;
        at = skip_spaces(bytes, end + 1);
        if bytes[at] != b':' {
            return Err(Broken { at, what: "there should be a colon after the key" });
        }
        self.at = skip_spaces(bytes, at + 1);
        self.is_first = false;
        Ok(Some((start..end, self.at)))
    }
}

/// Stops at the end of the line. The bytes end with a line break, so there is one.
fn skip_spaces(bytes: &[u8], mut at: usize) -> usize {
    while let b' ' | b'\t' | b'\r' = bytes[at] {
        at += 1;
    }
    at
}

/// The place of the closing quote of a string, and whether something in it is escaped.
fn string_end(bytes: &[u8], start: usize) -> Read<(usize, bool)> {
    let (mut at, mut escapes) = (start, false);
    loop {
        at = find(bytes, at, [b'"', b'\\', b'\n']).unwrap_or(bytes.len() - 1);
        match bytes[at] {
            b'"' => return Ok((at, escapes)),
            // The one after it can also be a quote.
            b'\\' if bytes[at + 1] != b'\n' => (at, escapes) = (at + 2, true),
            _ => return Err(Broken { at: start - 1, what: "this string has no end in the same line" }),
        }
    }
}

/// Where a value ends.
fn value_end(bytes: &[u8], start: usize) -> Read<usize> {
    match bytes[start] {
        b'"' => string_end(bytes, start + 1).map(|(end, _)| end + 1),
        b'{' | b'[' => {
            let (mut at, mut depth) = (start, 0);
            loop {
                at = find(bytes, at, *b"\"{[}]\n").expect("the last line has an end");
                match bytes[at] {
                    b'"' => at = string_end(bytes, at + 1)?.0,
                    b'{' | b'[' => depth += 1,
                    b'\n' => return Err(Broken { at: start, what: "this has no closing bracket in the same line" }),
                    _ => depth -= 1,
                }
                at += 1;
                if depth == 0 {
                    return Ok(at);
                }
            }
        }
        _ => {
            let len = bytes[start..].iter().position(|byte| ENDS[*byte as usize] & 1 == 1).expect("the last line has an end");
            match bytes[start] {
                b'\n' => Err(Broken { at: start, what: NOT_AN_OBJECT }),
                _ if len == 0 => Err(Broken { at: start, what: "there should be a value" }),
                _ => Ok(start + len),
            }
        }
    }
}

/// The name that a key stands for.
fn name<'a>(key: &'a [u8], memory: &'a mut Unescaped) -> &'a [u8] {
    if key.contains(&b'\\') { unescape(key, memory).unwrap_or(key) } else { key }
}

fn is_escaped(key: &[u8], wanted: &[u8]) -> bool {
    let mut memory = Unescaped::default();
    memory.start(key.len());
    name(key, &mut memory) == wanted
}

/// Replaces escaped characters by what they stand for. That never takes more bytes than before. `None` if one is invalid.
fn unescape<'a>(text: &[u8], memory: &'a mut Unescaped) -> Option<&'a [u8]> {
    let mut is_valid = true;
    let result = memory.add(|to| {
        let (mut from, mut len) = (0, 0);
        while from < text.len() {
            let next = find(text, from, [b'\\']).unwrap_or(text.len());
            to[len..][..next - from].copy_from_slice(&text[from..next]);
            len += next - from;
            from = next;
            if from < text.len() {
                let Some((char, taken)) = escaped(&text[from + 1..]) else {
                    is_valid = false;
                    return len;
                };
                len += char.encode_utf8(&mut to[len..]).len();
                from += 1 + taken;
            }
        }
        len
    });
    is_valid.then_some(result)
}

/// The character that comes after a backslash, and how many bytes it takes.
fn escaped(text: &[u8]) -> Option<(char, usize)> {
    let char = match text.first()? {
        b'n' => '\n',
        b't' => '\t',
        b'r' => '\r',
        b'b' => '\u{8}',
        b'f' => '\u{c}',
        b'"' => '"',
        b'\\' => '\\',
        b'/' => '/',
        b'u' => {
            let unit = |at: usize| u32::from_str_radix(str::from_utf8(text.get(at..at + 4)?).ok().filter(|digits| !digits.starts_with('+'))?, 16).ok();
            let first = unit(1)?;
            // Characters above 0xffff take two of them.
            if (0xd800..0xdc00).contains(&first)
                && text.get(5..7) == Some(b"\\u")
                && let Some(second) = unit(7).filter(|second| (0xdc00..0xe000).contains(second))
            {
                let char = char::from_u32(0x10000 + ((first - 0xd800) << 10) + second - 0xdc00)?;
                return Some((char, 11));
            }
            return Some((char::from_u32(first).unwrap_or(char::REPLACEMENT_CHARACTER), 5));
        }
        _ => return None,
    };
    Some((char, 1))
}
