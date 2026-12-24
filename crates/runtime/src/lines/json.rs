//! JSON with an object in each line.
//!
//! Generated code finds the fields. Some lines are written in an unusual way, and what's here takes care of them: a simple
//! version that looks at one key after the other. It also reads the sample.

use super::{
    Broken, Finder, Format, Found, Lines, Marks, Read, Unescaped, Value,
    sample::Sample,
    search::{find, find_far},
    split::{STATES, State},
};
use crate::{Result, Type, kernels};
use compiler::{Converter, EscapedTexts, Fields, Guess, JsonLines, JsonSearch, NullsFn, Text, ends};
use std::{collections::HashMap, ops::Range, ptr::null};

/// `{}` and a line break.
pub const SHORTEST_LINE: usize = 3;

/// What ends numbers and other values without quotes, and what ends strings. Nothing can be both.
const ENDS: [u8; 256] = ends(b",}] \t\r\n", false);
const STRING_ENDS: [u8; 256] = ends(b"", true);

pub struct Json {
    columns: Vec<Column>,
    /// The numbers of the columns, in the order in which they usually come.
    order: Vec<usize>,
    /// Some parts of the sample.
    excerpt: Vec<u8>,
}

struct Column {
    name: String,
    kind: Kind,
    /// How the name is written in the sample. Characters can be escaped, so there can be several ways.
    keys: Vec<Vec<u8>>,
    /// The last line of the sample that had it.
    last: usize,
    /// The one that usually comes after it.
    next: Option<usize>,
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
    /// For a field that also has the value at this place.
    fn with_value(self, bytes: &[u8], place: usize) -> Read<Kind> {
        let kind = match (self, bytes[place]) {
            (Kind::Raw, _) | (_, b'{' | b'[') => Kind::Raw,
            (Kind::Strings(Type::Text), b'"') => self,
            // Numbers in quotes stay strings, because someone wanted them to be.
            (_, b'"') => {
                let mut memory = Unescaped::default();
                memory.start(string_end(bytes, place + 1)?.0 - place);
                let is_date = Guess::new(string(bytes, place, &mut memory)?) == Guess::Is(Type::Date);
                Kind::Strings(if is_date { Type::Date } else { Type::Text })
            }
            _ => match raw(bytes, place)? {
                b"null" => Kind::Nothing,
                text => match Guess::new(text) {
                    Guess::Is(ty) if ty != Type::Text && ty != Type::Date => Kind::Plain(ty),
                    _ => return Err(Broken { at: place, what: "this isn't a value in JSON" }),
                },
            },
        };
        Ok(self.or(kind))
    }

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

/// How much of the sample is kept to find out what's fast: some parts of this size.
const EXCERPTS: usize = 4;
const EXCERPT: usize = 4 << 10;

impl Json {
    /// Also returns the names and types of the columns.
    pub fn new(samples: &[Sample]) -> Result<(Json, Vec<(String, Type)>)> {
        let mut known = Known::default();
        for sample in samples {
            known.read(sample).map_err(|Broken { at, what }| sample.error(at, what))?;
        }
        let order = std::iter::successors(known.first, |number| known.columns[*number].next).collect();
        let bytes = samples[0].bytes();
        let excerpts = (0..EXCERPTS).map(|i| i * (bytes.len() / EXCERPTS)).flat_map(|at| &bytes[at..bytes.len().min(at + EXCERPT)]);
        let types = known.columns.iter().map(|column| (column.name.clone(), column.kind.ty())).collect();
        Ok((Json { columns: known.columns, order, excerpt: excerpts.copied().collect() }, types))
    }
}

/// What's known about the columns while reading the sample.
#[derive(Default)]
struct Known {
    columns: Vec<Column>,
    /// The first one in the usual order.
    first: Option<usize>,
    by_key: HashMap<Vec<u8>, usize>,
    by_name: HashMap<Vec<u8>, usize>,
    /// How many lines there were.
    lines: usize,
}

impl Known {
    fn read(&mut self, sample: &Sample) -> Read<()> {
        let bytes = without_mark(sample.bytes());
        let skipped = sample.bytes().len() - bytes.len();
        let (mut at, end) = (0, self.lines + sample.lines);
        while at < bytes.len() && self.lines < end {
            self.read_line(bytes, at).map_err(|broken| Broken { at: broken.at + skipped, ..broken })?;
            at = find_far(bytes, at, b'\n').expect("each line has an end") + 1;
        }
        Ok(())
    }

    fn read_line(&mut self, bytes: &[u8], line: usize) -> Read<()> {
        let Some(mut object) = Object::start(bytes, line)? else { return Ok(()) };
        self.lines += 1;
        let mut before = None;
        while let Some((key, place)) = object.next()? {
            let number = self.column(&bytes[key], before);
            before = Some(number);
            let column = &mut self.columns[number];
            // If a key comes twice, the first one counts.
            if std::mem::replace(&mut column.last, self.lines) != self.lines {
                column.kind = column.kind.with_value(bytes, place)?;
            }
        }
        Ok(())
    }

    /// The number of a column, given its key and the column before it. Keys usually come in the same order, so this first tries
    /// the next one.
    fn column(&mut self, key: &[u8], before: Option<usize>) -> usize {
        let next = before.map_or(self.first, |before| self.columns[before].next);
        if let Some(next) = next.filter(|next| self.columns[*next].keys[0] == key) {
            return next;
        }
        if let Some(number) = self.by_key.get(key) {
            return *number;
        }
        let mut memory = Unescaped::default();
        memory.start(key.len());
        let name = name(key, &mut memory);
        let number = *self.by_name.entry(name.to_vec()).or_insert(self.columns.len());
        if number == self.columns.len() {
            self.columns.push(Column { name: String::from_utf8_lossy(name).into(), kind: Kind::Nothing, keys: vec![], last: 0, next });
            *before.map_or(&mut self.first, |before| &mut self.columns[before].next) = Some(number);
        }
        self.columns[number].keys.push(key.to_vec());
        self.by_key.insert(key.to_vec(), number);
        number
    }
}

/// Some files start with a mark that says that they're UTF-8.
pub fn without_mark(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

impl Format for Json {
    /// A line break in a string has to be escaped.
    fn explore(&self, _: &[u8], _: &[usize], _: &mut Marks) -> Option<[State; STATES]> {
        None
    }

    fn lines(&self, piece: &[u8], _: State, _: &mut Marks) -> Option<Range<usize>> {
        let first = find_far(piece, 0, b'\n')?;
        Some(first + 1..piece.iter().rposition(|byte| *byte == b'\n').unwrap() + 1)
    }

    fn first_line<'a>(&self, line: &'a [u8]) -> Read<&'a [u8]> {
        Ok(without_mark(line))
    }

    fn finder(&self, fields: &[(usize, usize)]) -> Box<dyn Finder> {
        let place = |column: usize| fields.iter().find(|(_, other)| *other == column).map(|(place, _)| *place);
        let fields: Vec<(usize, &Column)> = self.order.iter().filter_map(|column| Some((place(*column)?, &self.columns[*column]))).collect();
        // The kernel only searches for one way to write each key.
        let has_one = fields.iter().all(|(_, column)| column.keys.len() == 1);
        let keys: Vec<(usize, &[u8])> = fields.iter().map(|(place, column)| (*place, &column.keys[0][..])).collect();
        let search = if has_one { JsonSearch::new(&keys, &self.excerpt) } else { None };
        Box::new(JsonFinder { search, fields: fields.into_iter().map(|(place, column)| (place, column.name.clone().into_bytes())).collect() })
    }

    fn converter(&self, column: usize) -> (Option<Converter>, &[u8; 256]) {
        match self.columns[column].kind {
            Kind::Plain(ty) => (Converter::new(ty), &ENDS),
            Kind::Strings(ty) => (Some(Converter::new(ty).unwrap_or(Converter::JsonText)), &STRING_ENDS),
            Kind::Nothing | Kind::Raw => (Some(Converter::JsonRaw), &ENDS),
        }
    }

    fn nulls(&self, width: usize) -> Option<NullsFn> {
        Some(kernels::json_nulls(width))
    }

    fn convert_texts(&self, column: usize, lines: Lines, places: &[u32], rows: &mut [u32], texts: &mut [Text], memory: &mut Unescaped) -> usize {
        // Other values keep their escaped characters.
        let Kind::Strings(_) = self.columns[column].kind else { return rows.len() };
        let mut left = 0;
        memory.add_all(|free| {
            let mut state = EscapedTexts { start: lines.bytes.as_ptr(), places: places.as_ptr(), rows: rows.as_mut_ptr(), to: free.as_mut_ptr(), texts: texts.as_mut_ptr() };
            left = unsafe { kernels::unescape()(&mut state, rows.len()) as usize };
            unsafe { state.to.offset_from_unsigned(free.as_ptr()) }
        });
        left
    }

    fn value<'a>(&self, column: usize, Lines { bytes, .. }: Lines<'a>, place: usize, memory: &'a mut Unescaped) -> Read<Value<'a>> {
        let kind = self.columns[column].kind;
        match bytes[place] {
            _ if place as u32 == NOWHERE => return Ok(Value::Null),
            // Nothing comes after the key.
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
    /// `None` if the kernel can't search for these fields.
    search: Option<JsonSearch>,
    /// The number of each field, and its name.
    fields: Vec<(usize, Vec<u8>)>,
}

/// The place of a field that a line doesn't have. No value can be there, because lines start with a bracket.
const NOWHERE: u32 = 0;

impl Finder for JsonFinder {
    fn next(&self, lines: Lines, mut at: usize, most: usize, found: &mut Found) -> Read<usize> {
        self.fields.iter().for_each(|(number, _)| found.places[*number][..most].fill(NOWHERE));
        while at < lines.bytes.len() && found.starts.len() < most {
            if let Some(search) = &self.search {
                let is_unusual;
                (at, is_unusual) = search_lines(search, lines, at, most, found);
                if !is_unusual {
                    break;
                }
            }
            let mut end = at;
            if let Some(object) = Object::start(lines.bytes, at)? {
                end = self.find_in(object, found.starts.len(), &mut found.places)?;
                found.starts.push(at as u32);
            }
            at = find_far(lines.bytes, end, b'\n').expect("each line has an end") + 1;
        }
        Ok(at)
    }

    fn find(&self, lines: Lines, mut rows: &[u32], found: &mut Found) -> Read<()> {
        let count = found.starts.len();
        self.fields.iter().for_each(|(number, _)| found.places[*number][..count].fill(NOWHERE));
        while !rows.is_empty() {
            if let Some(search) = &self.search {
                rows = search_rows(search, lines, rows, found);
            }
            if let Some((row, others)) = rows.split_first() {
                let object = Object::start(lines.bytes, found.starts[*row as usize] as usize)?.expect("every row has an object");
                self.find_in(object, *row as usize, &mut found.places)?;
                rows = others;
            }
        }
        Ok(())
    }
}

/// Runs the kernel for whole lines. Returns where the next line is, and whether that one is unusual.
fn search_lines(search: &JsonSearch, lines: Lines, at: usize, most: usize, found: &mut Found) -> (usize, bool) {
    let Range { start, end } = lines.bytes.as_ptr_range();
    let places: Vec<*mut u32> = found.places.iter_mut().map(|places| places.as_mut_ptr()).collect();
    found.starts.reserve(most - found.starts.len());
    let (row, starts) = (found.starts.len(), found.starts.as_mut_ptr());
    let mut state = JsonLines { start, end, at: lines.bytes[at..].as_ptr(), row, most, starts, rows: null(), places: places.as_ptr(), search: search.as_ptr() };
    let is_unusual = unsafe { kernels::json_finder(search.finder(false))(&mut state) } == 1;
    unsafe { found.starts.set_len(state.row) };
    (unsafe { state.at.offset_from_unsigned(start) }, is_unusual)
}

/// The same for some of the rows. Returns those that are left, of which the first one is unusual.
fn search_rows<'a>(search: &JsonSearch, lines: Lines, rows: &'a [u32], found: &mut Found) -> &'a [u32] {
    let Range { start, end } = lines.bytes.as_ptr_range();
    let places: Vec<*mut u32> = found.places.iter_mut().map(|places| places.as_mut_ptr()).collect();
    let starts = found.starts.as_mut_ptr();
    let mut state = JsonLines { start, end, at: start, row: 0, most: rows.len(), starts, rows: rows.as_ptr(), places: places.as_ptr(), search: search.as_ptr() };
    unsafe { kernels::json_finder(search.finder(true))(&mut state) };
    &rows[state.row..]
}

impl JsonFinder {
    /// Finds the fields in an object, and returns a place that's still in the same line.
    fn find_in(&self, mut object: Object, row: usize, places: &mut [Vec<u32>]) -> Read<usize> {
        self.fields.iter().for_each(|(number, _)| places[*number][row] = NOWHERE);
        let mut missing = self.fields.len();
        while missing > 0
            && let Some((key, place)) = object.next()?
        {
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
    fn next(&mut self) -> Read<Option<(Range<usize>, usize)>> {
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
    let at = find(bytes, start, [b'"', b'\\', b'\n']).expect("the last line has an end");
    let end = match bytes[at] {
        b'"' => Some((at, false)),
        b'\\' => long_value_end(bytes, start - 1).map(|end| (end - 1, true)),
        _ => None,
    };
    end.ok_or(Broken { at: start - 1, what: "this string has no end in the same line" })
}

/// Where a value ends.
fn value_end(bytes: &[u8], start: usize) -> Read<usize> {
    match bytes[start] {
        b'"' => string_end(bytes, start + 1).map(|(end, _)| end + 1),
        b'{' | b'[' => long_value_end(bytes, start).ok_or(Broken { at: start, what: "this has no closing bracket in the same line" }),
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

/// The same for a nested value or a string with escaped characters. `None` if it has no end in the same line.
fn long_value_end(bytes: &[u8], start: usize) -> Option<usize> {
    let (Range { start: first, end }, place) = (bytes.as_ptr_range(), start as u32);
    let (mut text, mut unusual) = (Text::default(), [0; 2]);
    let fields = Fields { start: first, end, places: &place, ends: &ENDS, separators: null(), quotes: null(), unusual: unusual.as_mut_ptr() };
    let left = unsafe { kernels::converter(Converter::JsonRaw)(&fields, 1, (&raw mut text).cast()) };
    (left == 0).then(|| start + text.len())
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
