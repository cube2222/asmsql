//! JSON with an object in each line. Other files are changed so that they look like that, see `objects.rs`.
//!
//! Generated code finds the fields. Some lines are written in an unusual way, and what's here takes care of them: a simple
//! version that looks at one key after the other. It also reads the sample.

use super::{
    Broken, Finder, Format, Found, Lines, Marks, Read, Unescaped, Value,
    objects::{AFTER_ARRAY, NO_COMMA},
    options::Given,
    reading::{GivenFormat, Reading, given_types, moment_formats},
    sample::Sample,
    search::{count, find, find_far},
    split::{After, Before, STATES, State},
};
use crate::{Result, Type};
use compiler::{Bytes, ReadAs, Zone, type_named};
use ::kernels::{cached, generate::lines::{Converter, Fields, Guess, NullsFn, ends, json::{EscapedTexts, JsonLines, JsonSearch, Key}}};
use extension::{BufferPool, Fetched, Unread};
use std::{
    collections::HashMap,
    ops::Range,
    ptr::{null, null_mut},
    sync::Arc,
};

/// `{}` and a line break.
pub const SHORTEST_LINE: usize = 3;

/// What can come after the value of a field, and what ends dates and timestamps, which are in quotes. Nothing can be both.
const ENDS: [u8; 256] = ends(b",} \t\r\n", false);
const STRING_ENDS: [u8; 256] = ends(b"", true);

pub struct Json {
    columns: Vec<Column>,
    /// How many rows there are in the sample.
    rows: usize,
    /// The numbers of the columns, in the order in which they usually come.
    order: Vec<usize>,
    /// Some parts of the sample.
    excerpt: Vec<u8>,
    /// Whether a line can have a part of an object, or several of them.
    are_apart: bool,
}

struct Column {
    name: String,
    kind: Kind,
    /// How the name is written in the sample. Characters can be escaped, so there can be several ways.
    keys: Vec<Vec<u8>>,
    /// The last line of the sample that had it.
    last: usize,
    /// How many bytes all of its values take in the sample, with what comes after them.
    bytes: usize,
    /// The one that usually comes after it.
    next: Option<usize>,
    /// Whether all of its strings have the format for dates, and the one for timestamps.
    has_format: [bool; 2],
}

/// What the values of a field in the sample have in common, apart from nulls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// There were none.
    Nothing,
    /// Numbers, or `true` and `false`.
    Plain(Guess),
    /// Strings. If all of them are dates, timestamps or times of a day, that's what the column has, and otherwise what the strings stand for.
    Strings(Guess),
    /// Objects, lists, or a mix of several kinds. The column has the text of each value exactly as it is in the file, so
    /// strings keep their quotes.
    Raw,
}

impl Kind {
    /// For a field that also has the value at this place.
    fn with_value(self, bytes: &[u8], place: usize, zone: Zone) -> Read<Kind> {
        let kind = match (self, bytes[place]) {
            (Kind::Raw, _) | (_, b'{' | b'[') => Kind::Raw,
            (Kind::Strings(Guess::Is(Type::Text)), b'"') => self,
            // Numbers in quotes stay strings, because someone wanted them to be.
            (_, b'"') => {
                let mut memory = Unescaped::default();
                memory.start(string_end(bytes, place + 1)?.0 - place);
                match Guess::new(string(bytes, place, &mut memory)?, zone) {
                    guess @ (Guess::Infinite | Guess::Is(Type::Date | Type::Time | Type::TimeNs | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_))) => Kind::Strings(guess),
                    _ => Kind::Strings(Guess::Is(Type::Text)),
                }
            }
            _ => match raw(bytes, place)? {
                b"null" => Kind::Nothing,
                text => match Guess::new(text, zone) {
                    guess @ (Guess::Negative | Guess::Is(Type::Int64 | Type::UInt64 | Type::Float64 | Type::Boolean)) => Kind::Plain(guess),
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
            (Kind::Plain(a), Kind::Plain(b)) if ![a, b].contains(&Guess::Is(Type::Boolean)) => Kind::Plain(a.or(b)),
            (Kind::Strings(a), Kind::Strings(b)) => Kind::Strings(a.or(b)),
            _ if self == other => self,
            _ => Kind::Raw,
        }
    }

    fn ty(self) -> Type {
        match self {
            Kind::Plain(guess) => guess.ty(),
            Kind::Strings(guess) => guess.ty(),
            // Without any values, others may still come later, and could be anything.
            Kind::Nothing | Kind::Raw => Type::Json,
        }
    }
}

/// How much of the sample is kept to find out what's fast: some parts of this size.
const EXCERPTS: usize = 4;
const EXCERPT: usize = 4 << 10;

impl Json {
    /// Also returns the names of the columns, and how to read them.
    pub fn new(samples: &[Sample], are_apart: bool, options: &Given, zone: Zone) -> Result<(Json, Vec<(String, Reading)>)> {
        let mut known = Known { formats: moment_formats(options, zone)?, ..Known::default() };
        for sample in samples {
            known.read(sample, zone).map_err(|Broken { at, what }| sample.error(at, what))?;
        }
        // Without any date next to it, nobody knows what this is about.
        known.columns.iter_mut().filter(|column| column.kind == Kind::Strings(Guess::Infinite)).for_each(|column| column.kind = Kind::Strings(Guess::Is(Type::Text)));
        let mut order: Vec<usize> = std::iter::successors(known.first, |number| known.columns[*number].next).collect();
        if !options.columns.is_empty() {
            known.keep(options.columns.iter().map(|(name, _)| &name[..]), &mut order);
        }
        let bytes = samples[0].bytes();
        let excerpts = (0..EXCERPTS).map(|i| i * (bytes.len() / EXCERPTS)).flat_map(|at| &bytes[at..bytes.len().min(at + EXCERPT)]);
        let names: Vec<String> = known.columns.iter().map(|column| column.name.clone()).collect();
        let types = if options.columns.is_empty() { given_types(options, &names, zone)? } else { options.columns.iter().map(|(_, ty)| type_named(ty, zone).map(Some)).collect::<compiler::Result<_>>()? };
        let columns = known.columns.iter_mut().zip(names).zip(types).map(|((column, name), ty)| Ok((name, Reading { is_certain: ty.is_some() || column.kind != Kind::Nothing, ..column.reading(ty, &known.formats)? }))).collect::<Result<_>>()?;
        Ok((Json { columns: known.columns, rows: known.lines, order, excerpt: excerpts.copied().collect(), are_apart }, columns))
    }
}

impl Column {
    /// How to read it, if the query wants this type. That can change what's looked for in the file.
    fn reading(&mut self, given: Option<Type>, formats: &[Option<GivenFormat>; 2]) -> Result<Reading> {
        let has_format = [0, 1].map(|kind| matches!(self.kind, Kind::Strings(_)) && self.has_format[kind] && formats[kind].is_some());
        let ty = match given {
            Some(ty) => ty,
            None if has_format[0] => Type::Date,
            None if has_format[1] => formats[1].as_ref().expect("there's one").read.ty,
            None => return Ok(Reading::plain(self.kind.ty())),
        };
        let format = if ty == Type::Date { &formats[0] } else if ty.is_timestamp() { &formats[1] } else { &None };
        let stored = Reading::parsed(ty);
        self.kind = match self.kind {
            Kind::Strings(_) if format.is_some() || ty == Type::Text => Kind::Strings(Guess::Is(Type::Text)),
            Kind::Plain(_) if stored == Some(Type::Float64) => Kind::Plain(Guess::Is(Type::Float64)),
            kind if format.is_none() && stored == Some(kind.ty()) => kind,
            // The query calculates it from what's in the file.
            _ => Kind::Raw,
        };
        let format = format.as_ref().filter(|_| self.kind != Kind::Raw).map(|format| format.written.clone());
        Reading::of(self.kind.ty(), ReadAs { nulls: vec![], format, ty })
    }
}

/// If the strings of a column have at least this many bytes on average, the kernel that finds them also looks for their end. That
/// was up to 1.3 times faster with 160 bytes, and as much slower with 20. With 80, it depended on the query.
const LONG: usize = 100;

impl Json {
    fn is_long(&self, column: &Column) -> bool {
        column.kind == Kind::Strings(Guess::Is(Type::Text)) && column.bytes >= self.rows * LONG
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
    /// Those for dates and for timestamps, if the query has any.
    formats: [Option<GivenFormat>; 2],
}

impl Known {
    fn read(&mut self, sample: &Sample, zone: Zone) -> Read<()> {
        let bytes = without_mark(sample.bytes());
        let skipped = sample.bytes().len() - bytes.len();
        let (mut at, end) = (0, self.lines.saturating_add(sample.lines));
        while at < bytes.len() && self.lines < end {
            self.read_line(bytes, at, zone).map_err(|broken| Broken { at: broken.at + skipped, ..broken })?;
            at = find_far(bytes, at, b'\n').expect("each line has an end") + 1;
        }
        Ok(())
    }

    fn read_line(&mut self, bytes: &[u8], line: usize, zone: Zone) -> Read<()> {
        let Some(mut object) = Object::start(bytes, line)? else { return Ok(()) };
        self.lines += 1;
        let (mut before, mut last_place): (Option<usize>, _) = (None, 0);
        while let Some((key, place)) = object.next()? {
            if let Some(before) = before {
                self.columns[before].bytes += key.start - last_place;
            }
            let number = self.column(&bytes[key], before);
            (before, last_place) = (Some(number), place);
            let column = &mut self.columns[number];
            // If a key comes twice, the first one counts.
            if std::mem::replace(&mut column.last, self.lines) != self.lines {
                column.kind = column.kind.with_value(bytes, place, zone)?;
                if bytes[place] == b'"' && self.formats.iter().any(|format| format.is_some()) {
                    let mut memory = Unescaped::default();
                    memory.start(string_end(bytes, place + 1)?.0 - place);
                    let text = string(bytes, place, &mut memory)?;
                    for (has_format, format) in column.has_format.iter_mut().zip(&self.formats) {
                        *has_format &= format.as_ref().is_some_and(|format| format.read.read(text).is_some());
                    }
                }
            }
        }
        if let Some(before) = before {
            self.columns[before].bytes += object.at - last_place;
        }
        Ok(())
    }

    /// Only keeps the columns with these names, in this order, and adds those that aren't in the sample. `order` says in which one they are in the file.
    fn keep<'n>(&mut self, names: impl Iterator<Item = &'n str>, order: &mut Vec<usize>) {
        let mut all: Vec<Option<Column>> = std::mem::take(&mut self.columns).into_iter().map(Some).collect();
        let mut new = vec![None; all.len()];
        for name in names {
            let number = all.iter().position(|column| column.as_ref().is_some_and(|column| column.name.eq_ignore_ascii_case(name)));
            if let Some(number) = number {
                new[number] = Some(self.columns.len());
            }
            let missing = || {
                // The way it's probably written.
                let key = compiler::json_values::escaped(name.as_bytes());
                Column { name: name.into(), kind: Kind::Nothing, keys: vec![key], last: 0, bytes: 0, next: None, has_format: [true; 2] }
            };
            let column = number.and_then(|number| all[number].take()).unwrap_or_else(missing);
            self.columns.push(Column { name: name.into(), ..column });
        }
        *order = order.iter().filter_map(|number| new[*number]).collect();
        let others: Vec<usize> = (0..self.columns.len()).filter(|number| !order.contains(number)).collect();
        order.extend(others);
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
            self.columns.push(Column { name: String::from_utf8_lossy(name).into(), kind: Kind::Nothing, keys: vec![], last: 0, bytes: 0, next, has_format: [true; 2] });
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
    fn explore(&self, piece: &mut Fetched, _: &[usize], marks: &mut Marks, pool: &Arc<BufferPool>) -> Option<After> {
        self.are_apart.then(|| marks.objects.mark(piece, pool))
    }

    /// A line break in a string has to be escaped.
    fn mark(&self, _: &[u8], _: &[usize], marks: &mut Marks) -> Option<[State; STATES]> {
        marks.objects.clear();
        None
    }

    fn separate(&self, piece: &mut Fetched, before: Before, marks: &mut Marks, pool: &Arc<BufferPool>) {
        marks.objects.separate(piece, before, pool);
    }

    fn missing(&self, before: Before) -> Option<(&'static str, bool)> {
        before.nesting.missing()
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
        let keys: Vec<Key> = fields.iter().map(|(number, column)| Key { name: &column.keys[0], number: *number, is_long: self.is_long(column) }).collect();
        let search = if has_one { JsonSearch::new(&keys, &self.excerpt) } else { None };
        let long = keys.iter().filter(|key| key.is_long).map(|key| key.number).collect();
        Box::new(JsonFinder { search, long, fields: fields.into_iter().map(|(number, column)| (number, column.name.clone().into_bytes())).collect() })
    }

    fn converter(&self, column: usize) -> (Option<Converter>, &[u8; 256]) {
        match self.columns[column].kind {
            Kind::Plain(guess) => (Converter::new(guess.ty()), &ENDS),
            Kind::Strings(Guess::Is(Type::Text)) => (Some(if self.is_long(&self.columns[column]) { Converter::JsonLongText } else { Converter::JsonText }), &ENDS),
            Kind::Strings(guess) => (Converter::new(guess.ty()), &STRING_ENDS),
            Kind::Nothing | Kind::Raw => (Some(Converter::JsonRaw), &ENDS),
        }
    }

    fn nulls(&self, width: usize) -> Option<NullsFn> {
        Some(cached::json_nulls(width))
    }

    fn convert_texts(&self, column: usize, lines: Lines, places: &[u32], rows: &mut [u32], texts: &mut [Bytes], memory: &mut Unescaped) -> usize {
        // Other values keep their escaped characters.
        let Kind::Strings(_) = self.columns[column].kind else { return rows.len() };
        let has_many = has_many_escapes(lines.bytes, rows.iter().map(|row| places[*row as usize] as usize));
        let mut left = 0;
        memory.add_all(|free| {
            let mut state = EscapedTexts { start: lines.bytes.as_ptr(), places: places.as_ptr(), ends: &ENDS, rows: rows.as_mut_ptr(), to: free.as_mut_ptr(), texts: texts.as_mut_ptr() };
            left = unsafe { cached::unescape(has_many)(&mut state, rows.len()) as usize };
            unsafe { state.to.offset_from_unsigned(free.as_ptr()) }
        });
        left
    }

    fn value<'a>(&self, column: usize, Lines { bytes, .. }: Lines<'a>, place: usize, memory: &'a mut Unescaped) -> Read<Value<'a>> {
        let kind = self.columns[column].kind;
        match bytes[place] {
            _ if place as u32 == NOWHERE => return Ok(Value::Null),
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

/// How much of a few strings to look at, to find out which kernel is faster for all of them.
const PROBES: usize = 4;
const PROBE: usize = 256;

/// Whether there's at least one simple escaped character in 64 bytes, on average. Below that, the kernel for many of them is up to
/// 1.3 times slower than the other one, and with nine up to 1.6 times faster.
fn has_many_escapes(bytes: &[u8], places: impl ExactSizeIterator<Item = usize>) -> bool {
    let step = places.len().div_ceil(PROBES);
    let parts = places.step_by(step).map(|place| &bytes[place..bytes.len().min(place + PROBE)]);
    let (escapes, len) = parts.fold((0, 0), |(escapes, len), part| {
        let is_simple = |pair: &&[u8]| pair[0] == b'\\' && pair[1] != b'u';
        (escapes + part.windows(2).filter(is_simple).count(), len + part.len())
    });
    escapes * 64 >= len
}

/// Writes down where a field starts and where its line ends, for all rows, or only for some of them. Then sets the bits of those that have a
/// value, and returns whether any of them is null.
pub fn locate(lines: Lines, starts: &[u32], places: &[u32], rows: Option<&[u32]>, to: &mut [[u8; size_of::<Unread>()]], valid: &mut [[u8; 8]]) -> bool {
    let bytes = lines.bytes;
    let last = starts.last().map_or(0, |start| find_far(bytes, *start as usize, b'\n').expect("each line has an end"));
    let null = u32::from_le_bytes(*b"null");
    let count = rows.map_or(starts.len(), |rows| rows.len());
    let mut has_nulls = false;
    for (from, (to, valid)) in to[..count].chunks_mut(64).zip(valid).enumerate() {
        let mut present = 0;
        for (i, to) in to.iter_mut().enumerate() {
            let row = rows.map_or(from * 64 + i, |rows| rows[from * 64 + i] as usize);
            let (place, end) = (places[row] as usize, starts.get(row + 1).map_or(last, |next| *next as usize - 1));
            // There's always some room after the last line.
            let first = unsafe { bytes.as_ptr().add(place).cast::<u32>().read_unaligned() };
            let is_null = place as u32 == NOWHERE || first == null && is_end(bytes[place + 4]);
            let start = if is_null { end } else { place };
            *to = unsafe { std::mem::transmute::<Unread, [u8; size_of::<Unread>()]>(Unread { start: bytes.as_ptr().add(start), end: bytes.as_ptr().add(end) }) };
            present |= (!is_null as u64) << i;
        }
        has_nulls |= present.count_ones() < to.len() as u32;
        *valid = present.to_le_bytes();
    }
    has_nulls
}

/// The text of a value exactly as it is in the file.
pub fn raw(bytes: &[u8], place: usize) -> Read<&[u8]> {
    let end = value_end(bytes, place)?;
    check_end(bytes, end)?;
    Ok(&bytes[place..end])
}

/// What a string stands for.
fn string<'a>(bytes: &'a [u8], place: usize, memory: &'a mut Unescaped) -> Read<&'a [u8]> {
    let (end, escapes) = string_end(bytes, place + 1)?;
    check_end(bytes, end + 1)?;
    let text = &bytes[place + 1..end];
    if escapes { unescape(text, memory).ok_or(Broken { at: place, what: "this string has an invalid escaped character" }) } else { Ok(text) }
}

/// Fails if a value can't end before this place. That can be a line that was cut off within a string, and goes on with the next one.
fn check_end(bytes: &[u8], at: usize) -> Read<()> {
    if is_end(bytes[at]) { Ok(()) } else { Err(Broken { at, what: NO_SEPARATOR }) }
}

fn is_end(byte: u8) -> bool {
    ENDS[byte as usize] & 1 == 1
}

struct JsonFinder {
    /// `None` if the kernel can't search for these fields.
    search: Option<JsonSearch>,
    /// The number of each field, and its name.
    fields: Vec<(usize, Vec<u8>)>,
    /// The numbers of those with long strings, whose ends the kernel writes down.
    long: Vec<usize>,
}

/// If there are fewer bytes than this, it's worth it to count the lines, so that not all places of a batch have to be cleared. Every
/// piece of a file has a line that comes alone.
const SHORT: usize = 32 << 10;

/// The place of a field that a line doesn't have, which is the start of the first line. No value can be there, because lines start
/// with a bracket.
const NOWHERE: u32 = 0;

impl Finder for JsonFinder {
    fn next(&self, lines: Lines, mut at: usize, most: usize, found: &mut Found) -> Read<usize> {
        let left = &lines.bytes[at..];
        let most = if left.len() < SHORT { most.min(count(left, b'\n')) } else { most };
        self.clear(most, found);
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
                end = self.find_in(object, found.starts.len(), found)?;
                found.starts.push(at as u32);
            }
            at = find_far(lines.bytes, end, b'\n').expect("each line has an end") + 1;
        }
        Ok(at)
    }

    fn find(&self, lines: Lines, mut rows: &[u32], found: &mut Found) -> Read<()> {
        self.clear(found.starts.len(), found);
        while !rows.is_empty() {
            if let Some(search) = &self.search {
                rows = search_rows(search, lines, rows, found);
            }
            if let Some((row, others)) = rows.split_first() {
                let object = Object::start(lines.bytes, found.starts[*row as usize] as usize)?.expect("every row has an object");
                self.find_in(object, *row as usize, found)?;
                rows = others;
            }
        }
        Ok(())
    }
}

/// Runs the kernel for whole lines. Returns where the next line is, and whether that one is unusual.
fn search_lines(search: &JsonSearch, lines: Lines, at: usize, most: usize, found: &mut Found) -> (usize, bool) {
    let pointers = Pointers::new(found);
    found.starts.reserve(most - found.starts.len());
    let mut state = JsonLines { at: lines.bytes[at..].as_ptr(), row: found.starts.len(), most, starts: found.starts.as_mut_ptr(), rows: null(), ..pointers.state(search, lines) };
    let is_unusual = unsafe { cached::json_finder(search.finder(false))(&mut state) } == 1;
    unsafe { found.starts.set_len(state.row) };
    (unsafe { state.at.offset_from_unsigned(state.start) }, is_unusual)
}

/// The same for some of the rows. Returns those that are left, of which the first one is unusual.
fn search_rows<'a>(search: &JsonSearch, lines: Lines, rows: &'a [u32], found: &mut Found) -> &'a [u32] {
    let pointers = Pointers::new(found);
    let mut state = JsonLines { most: rows.len(), starts: found.starts.as_mut_ptr(), rows: rows.as_ptr(), ..pointers.state(search, lines) };
    unsafe { cached::json_finder(search.finder(true))(&mut state) };
    &rows[state.row..]
}

/// Where the kernel writes to, for each field.
struct Pointers {
    places: Vec<*mut u32>,
    string_ends: Vec<*mut u32>,
}

impl Pointers {
    fn new(found: &mut Found) -> Self {
        let [places, string_ends] = [&mut found.places, &mut found.string_ends].map(|all| all.iter_mut().map(|numbers| numbers.as_mut_ptr()).collect());
        Pointers { places, string_ends }
    }

    fn state(&self, search: &JsonSearch, lines: Lines) -> JsonLines {
        let Range { start, end } = lines.bytes.as_ptr_range();
        let (places, string_ends, nowhere) = (self.places.as_ptr(), self.string_ends.as_ptr(), NOWHERE as usize);
        JsonLines { start, end, at: start, row: 0, most: 0, starts: null_mut(), rows: null(), places, nowhere, string_ends, search: search.as_ptr() }
    }
}

impl JsonFinder {
    /// Forgets the places in the first rows.
    fn clear(&self, rows: usize, found: &mut Found) {
        self.fields.iter().for_each(|(number, _)| found.places[*number][..rows].fill(NOWHERE));
        self.long.iter().for_each(|number| found.string_ends[*number][..rows].fill(0));
    }

    /// Finds the fields in an object, and returns a place that's still in the same line.
    fn find_in(&self, mut object: Object, row: usize, Found { places, string_ends, .. }: &mut Found) -> Read<usize> {
        self.fields.iter().for_each(|(number, _)| places[*number][row] = NOWHERE);
        self.long.iter().for_each(|number| string_ends[*number][row] = 0);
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

const NOT_AN_OBJECT: &str = "there should be an object here, in curly brackets";
const NO_VALUE: &str = "there should be a value";
const NO_SEPARATOR: &str = "there should be a comma or a closing bracket";

impl<'a> Object<'a> {
    /// The object in a line, or `None` if there's nothing in it.
    fn start(bytes: &'a [u8], line: usize) -> Read<Option<Self>> {
        let at = skip_spaces(bytes, line);
        match bytes[at] {
            b'{' => Ok(Some(Object { bytes, at: at + 1, is_first: true })),
            b'\n' => Ok(None),
            NO_COMMA => Err(Broken { at, what: "there should be a comma before this object" }),
            AFTER_ARRAY => Err(Broken { at, what: "there's an object after the end of the array" }),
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
                let after = skip_spaces(bytes, at + 1);
                return if bytes[after] == b'\n' { Ok(None) } else { Err(Broken { at: after, what: "there should be a line break after an object" }) };
            }
            b',' if !self.is_first => at += 1,
            _ if self.is_first => {}
            _ => return Err(Broken { at, what: NO_SEPARATOR }),
        }
        let (key, place) = find_key(bytes, at)?;
        (self.at, self.is_first) = (place, false);
        Ok(Some((key, place)))
    }
}

/// The next key, without its quotes, and where its value starts.
fn find_key(bytes: &[u8], at: usize) -> Read<(Range<usize>, usize)> {
    let at = skip_spaces(bytes, at);
    if bytes[at] != b'"' {
        return Err(Broken { at, what: if bytes[at] == b'\n' { NOT_AN_OBJECT } else { "there should be a key in quotes" } });
    }
    let (end, _) = string_end(bytes, at + 1)?;
    let colon = skip_spaces(bytes, end + 1);
    if bytes[colon] != b':' {
        return Err(Broken { at: colon, what: "there should be a colon after the key" });
    }
    let place = skip_spaces(bytes, colon + 1);
    if bytes[place] == b'\n' {
        return Err(Broken { at: place, what: NO_VALUE });
    }
    Ok((at + 1..end, place))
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
        // If the kernel finds something wrong, the slow way tells what.
        b'{' | b'[' => long_value_end(bytes, start).map_or_else(|| nested_end(bytes, start), Ok),
        _ => {
            let ends = |byte: &u8| is_end(*byte) || matches!(byte, b'"' | b':' | b'{' | b'[' | b']');
            let len = bytes[start..].iter().position(ends).expect("the last line has an end");
            if len == 0 { Err(Broken { at: start, what: NO_VALUE }) } else { Ok(start + len) }
        }
    }
}

/// Where a nested value ends, going from one value to the next.
fn nested_end(bytes: &[u8], start: usize) -> Read<usize> {
    let mut open = vec![];
    let mut at = start;
    loop {
        at = skip_spaces(bytes, at);
        let opening = bytes[at];
        if let b'{' | b'[' = opening {
            open.push(opening);
            at = skip_spaces(bytes, at + 1);
            // It can also be empty.
            if !matches!(bytes[at], b'}' | b']') {
                if opening == b'{' {
                    (_, at) = find_key(bytes, at)?;
                }
                continue;
            }
        } else {
            at = value_end(bytes, at)?;
        }
        // Closes any number of brackets, and goes on with the next value after a comma.
        loop {
            at = skip_spaces(bytes, at);
            match (bytes[at], open.last()) {
                (b',', last) => {
                    at += 1;
                    if last == Some(&b'{') {
                        (_, at) = find_key(bytes, at)?;
                    }
                    break;
                }
                (b'}', Some(b'{')) | (b']', Some(b'[')) => {
                    open.pop();
                    at += 1;
                    if open.is_empty() {
                        return Ok(at);
                    }
                }
                (b'}' | b']', _) => return Err(Broken { at, what: "this bracket closes one of the other kind" }),
                (b'\n', _) => return Err(Broken { at: start, what: "this has no closing bracket in the same line" }),
                _ => return Err(Broken { at, what: NO_SEPARATOR }),
            }
        }
    }
}

/// The end of a nested value, or of a string with escaped characters. `None` if it has none in the same line, or if something in
/// it is wrong.
fn long_value_end(bytes: &[u8], start: usize) -> Option<usize> {
    let place = start as u32;
    let (mut text, mut unusual) = (Bytes::default(), [0; 2]);
    // This can also be a key, so whatever comes after it is checked later.
    let fields = Fields { start: bytes.as_ptr(), places: &place, ends: &[1; 256], separators: null(), quotes: null(), string_ends: null(), unusual: unusual.as_mut_ptr() };
    let left = unsafe { cached::converter(Converter::JsonRaw)(&fields, 1, (&raw mut text).cast()) };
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
