//! CSV, and the same with tabs or something else between the values.
//!
//! A quote only means something at the start of a value. After that, only the next quote that isn't followed by another one ends
//! it. Everywhere else, quotes are just characters. Usually, they are `"`, but a query can say something else, or that there are none.
//!
//! First, all delimiters and line breaks of a piece are marked, except for those in quotes (`marks.rs`). Then lines and columns are
//! found by counting these marks. The simple code that looks at one value after the other is only for the sample, for headers, and
//! for finding out what's wrong with a file.

use super::{
    Broken, Finder, Format, Found, Lines, Marks, Read, Unescaped, Value,
    json::without_mark,
    options::Given,
    reading::{GivenFormat, Reading, given_types, moment_formats},
    marks::{EMPTY, is_nothing},
    sample::Sample,
    search::find,
    split::{STATES, State},
};
use crate::{Result, Type, kernels::compile};
use backend::Kernel;
use compiler::{Zone, type_named};
use extension::ADVICE;
use ::kernels::{
    cached::{lines, nulls},
    generate::lines::{Converter, Guess, NullsFn, csv::{ColumnFinder, ColumnSearch, ColumnsFn, LineSearch, MOST_COLUMNS, Marker}, ends, parse as parse_value},
};
use std::{borrow::Cow, ops::Range, sync::{Arc, OnceLock}};

/// If there's only one column, an empty line is a row with a null.
pub const SHORTEST_LINE: usize = 1;

/// What can be between values, if nobody says what it is. If several would work equally well, it's the first one.
const DELIMITERS: [u8; 4] = [b',', b'|', b';', b'\t'];

/// A row with its values, or nothing where they are null.
type Row<'a> = Vec<Option<Cow<'a, [u8]>>>;

#[derive(Clone)]
pub struct Csv {
    delimiter: u8,
    quote: Option<u8>,
    columns: usize,
    /// The names in the first line of every file, unless there aren't any.
    header: Option<Vec<String>>,
    /// Which column of the file each column of the table is, if they aren't the same. Some may be missing.
    places: Option<Vec<Option<usize>>>,
    /// Whether that can happen, because there are several files.
    has_others: bool,
    /// Whether a file can have only some of them, see [`Given::by_name`].
    by_name: bool,
    ends: [u8; 256],
    types: Vec<Type>,
    /// Texts that stand for null, where the column isn't text and none of them could be one of its values. All others are calculated from texts, see [`Reading`].
    nulls: Arc<[Vec<u8>]>,
}

impl Csv {
    /// Given the start of the first files, and how many there are. Also returns the names of the columns, and how to read them.
    pub fn new(samples: &[Sample], files: usize, options: &Given, zone: Zone) -> Result<(Csv, Vec<(String, Reading)>)> {
        let quote = options.quote.unwrap_or(Some(b'"'));
        let delimiter = options.delimiter.unwrap_or_else(|| find_delimiter(samples, quote));
        let mut csv = Csv {
            delimiter,
            quote,
            columns: 0,
            header: None,
            places: None,
            has_others: files > 1,
            by_name: options.by_name,
            ends: ends(&[delimiter, b'\n', b'\r'], quote == Some(b'"')),
            types: vec![],
            nulls: options.nulls.iter().map(|null| null.clone().into_bytes()).collect(),
        };
        let mut known = Known::new(options, zone)?;
        let mut samples = samples.iter().filter(|sample| !content(sample.bytes()).is_empty());
        let Some(first) = samples.next() else {
            let columns = known.finish(vec![], &csv.nulls)?;
            csv.types = columns.iter().map(|(_, reading)| reading.stored).collect();
            csv.columns = columns.len();
            return Ok((csv, columns));
        };
        let mut first_row: Row = vec![];
        csv.each_row(first, |number, row| {
            if number == 0 { first_row.clone_from(row) } else { known.add(row.iter().map(|text| text.as_deref())) }
            Ok(())
        })?;
        csv.columns = first_row.len();
        if options.header.unwrap_or_else(|| known.has_header(&first_row)) {
            csv.header = Some(names(&first_row));
        } else {
            known.add(first_row.iter().map(|text| text.as_deref()));
        }
        for sample in samples {
            let mut places = None;
            // It gets more columns along the way.
            let reader = csv.clone();
            reader.each_row(sample, |number, row| {
                if csv.header.is_none() {
                    known.add(row.iter().map(|text| text.as_deref()));
                } else if number == 0 {
                    let names = names(row);
                    if csv.by_name {
                        csv.add_names(&names);
                    }
                    places = Some(csv.places(&names).ok_or_else(|| format!("the first line has other names than in the first file. {ADVICE}"))?);
                } else if let Some(places) = &places {
                    known.add(places.iter().map(|place| row.get((*place)?)?.as_deref()));
                }
                Ok(())
            })?;
        }
        csv.columns = csv.header.as_ref().map_or(known.guesses.len(), Vec::len);
        known.guesses.resize_with(csv.columns, Default::default);
        let names = column_names(csv.header.as_deref().unwrap_or_default(), csv.columns, &options.names);
        let columns = known.finish(names, &csv.nulls)?;
        // Others can come later, which the query may have a name for.
        csv.columns = csv.columns.max(columns.len());
        csv.types = columns.iter().map(|(_, reading)| reading.stored).collect();
        csv.types.resize(csv.columns, Type::Text);
        Ok((csv, columns))
    }

    /// Goes through the first rows of a file that isn't empty, including the names of the columns if it has them, so that's at least
    /// one. Passes on the number of each row and its values.
    fn each_row<'a>(&self, sample: &'a Sample, mut see: impl FnMut(usize, &Row<'a>) -> std::result::Result<(), String>) -> Result<()> {
        let bytes = content(sample.bytes());
        let (mut at, mut count, mut row) = (0, 0, vec![]);
        while at < bytes.len() && count <= sample.lines {
            row.clear();
            let end = match self.read_row(bytes, at, &mut row) {
                Ok(end) => end,
                // The sample ends in the middle of a value.
                Err(_) if !sample.is_whole && count > 0 => break,
                Err(broken) => return Err(sample.error(broken.at + sample.bytes().len() - bytes.len(), broken.what)),
            };
            // Empty lines don't say anything, so it doesn't matter whether they are rows.
            see(count, &row).map_err(|what| sample.error(0, what))?;
            (at, count) = (end, count + 1);
        }
        Ok(())
    }

    /// Adds all values of a row, and returns where the next one starts.
    fn read_row<'a>(&self, bytes: &'a [u8], mut at: usize, row: &mut Row<'a>) -> Read<usize> {
        loop {
            let (text, has_quotes) = self.raw_text(bytes, at)?;
            let end = value_end(bytes, at, self.delimiter, self.quote)?;
            row.push((!text.is_empty()).then(|| {
                if !has_quotes {
                    return Cow::Borrowed(text);
                }
                let mut memory = Unescaped::default();
                memory.start(text.len());
                Cow::Owned(unescape(text, self.quote, &mut memory).to_vec())
            }));
            at = end + 1;
            if bytes[end] == b'\n' {
                return Ok(at);
            }
        }
    }

    /// Adds the columns of a file that no other one had before.
    fn add_names(&mut self, names: &[String]) {
        let header = self.header.as_mut().expect("the files have names");
        for (column, name) in names.iter().enumerate() {
            let count = |names: &[String]| names.iter().filter(|other| other.eq_ignore_ascii_case(name)).count();
            if count(header) < count(&names[..column + 1]) {
                header.push(name.clone());
            }
        }
    }

    /// Where the columns of the table are in a file with these names. If a name comes more than once, so does the column. `None` if
    /// none of them are there.
    fn places(&self, names: &[String]) -> Option<Vec<Option<usize>>> {
        let header = self.header.as_deref().unwrap_or_default();
        let place = |(column, name): (usize, &String)| {
            let before = header[..column].iter().filter(|other| other.eq_ignore_ascii_case(name)).count();
            names.iter().enumerate().filter(|(_, other)| other.eq_ignore_ascii_case(name)).nth(before).map(|(place, _)| place)
        };
        let places: Vec<Option<usize>> = header.iter().enumerate().map(place).collect();
        let is_known = places.iter().any(|place| place.is_some());
        is_known.then_some(places)
    }
}

/// A file without what comes before the first line.
fn content(bytes: &[u8]) -> &[u8] {
    let mut rest = without_mark(bytes);
    while let Some(after) = rest.strip_prefix(b"\n").or(rest.strip_prefix(b"\r\n")) {
        rest = after;
    }
    rest
}

/// How much of each file is enough for that, if at least one line ends there.
const ENOUGH: usize = 64 << 10;

/// Finds out what's between the values: something that splits the first line into as many values as most of the others, and into as
/// many as possible.
fn find_delimiter(samples: &[Sample], quote: Option<u8>) -> u8 {
    let mut marks = Marks::default();
    let mut score = |delimiter: u8| {
        let mut counts = vec![];
        for sample in samples.iter().filter(|sample| !sample.bytes().is_empty()) {
            let bytes = without_mark(sample.bytes());
            let start = marks.values_per_line(&bytes[..bytes.len().min(ENOUGH)], delimiter, quote, sample.lines);
            counts.extend(if start.is_empty() { marks.values_per_line(bytes, delimiter, quote, 1) } else { start });
        }
        let first = counts.first().copied().unwrap_or(1);
        let same = counts.iter().filter(|count| **count == first).count();
        if same * 2 >= counts.len() { same * (first - 1) } else { 0 }
    };
    let scores = DELIMITERS.map(|delimiter| (delimiter, score(delimiter)));
    scores.into_iter().reduce(|best, other| if other.1 > best.1 { other } else { best }).expect("there are some").0
}

/// Whether the first row has the names of the columns, given what the others could be. That's the case if one of its values doesn't
/// fit those of the others, or if all columns are text, because then nothing speaks against it.
fn is_header(first: &Row, others: &[Guess], zone: Zone) -> bool {
    let fits = |text: &[u8], ty: Type| match ty {
        Type::Text => true,
        // Whole numbers and others can be in the same column.
        Type::Int64 | Type::UInt64 | Type::Float64 => parse_value(text, Type::Float64).is_some(),
        _ => parse_value(text, ty).is_some(),
    };
    // A single row only has names if it looks like that.
    let of_first = || first.iter().map(|text| text.as_deref().map_or(Guess::Nothing, |text| Guess::new(text, zone))).collect();
    let mut guesses = if others.is_empty() { of_first() } else { others.to_vec() };
    guesses.resize(first.len().max(guesses.len()), Guess::Nothing);
    let all_text = guesses.iter().all(|guess| guess.ty() == Type::Text);
    let mut values = first.iter().zip(&guesses).filter_map(|(text, guess)| Some((text.as_deref()?, guess.ty()))).peekable();
    values.peek().is_some() && (all_text || values.any(|(text, ty)| !fits(text, ty)))
}

/// What the values of a column in the sample could be.
#[derive(Clone)]
struct Guesses {
    any: Guess,
    /// Whether all of them have the format for dates, and the one for timestamps.
    has_format: [bool; 2],
}

impl Default for Guesses {
    fn default() -> Self {
        Guesses { any: Guess::Nothing, has_format: [true; 2] }
    }
}

/// What's known about the columns while going through the sample.
struct Known<'o> {
    options: &'o Given,
    guesses: Vec<Guesses>,
    /// The formats for dates and for timestamps, if there are any.
    formats: [Option<GivenFormat>; 2],
    zone: Zone,
}

impl<'o> Known<'o> {
    fn new(options: &'o Given, zone: Zone) -> Result<Self> {
        Ok(Known { options, guesses: vec![], formats: moment_formats(options, zone)?, zone })
    }

    fn add<'a>(&mut self, row: impl Iterator<Item = Option<&'a [u8]>>) {
        for (column, text) in row.enumerate() {
            if column == self.guesses.len() {
                self.guesses.push(Guesses::default());
            }
            let guesses = &mut self.guesses[column];
            let Some(text) = text.filter(|text| !self.options.nulls.iter().any(|null| null.as_bytes() == *text)) else { continue };
            // Whatever it is, it can also be text.
            if guesses.any != Guess::Is(Type::Text) {
                guesses.any = guesses.any.or(Guess::new(text, self.zone));
            }
            for (has_format, format) in guesses.has_format.iter_mut().zip(&self.formats) {
                *has_format &= format.as_ref().is_some_and(|format| format.read.read(text).is_some());
            }
        }
    }

    /// Whether the first row has the names of the columns. With names from the query, it can also have these.
    fn has_header(&self, first: &Row) -> bool {
        let columns = &self.options.columns;
        if columns.is_empty() {
            return is_header(first, &self.guesses.iter().map(|guesses| guesses.any).collect::<Vec<_>>(), self.zone);
        }
        let is_name = |(text, (name, _)): (&Option<Cow<[u8]>>, &(String, String))| text.as_deref().is_some_and(|text| text.eq_ignore_ascii_case(name.as_bytes()));
        // Or one of its values doesn't fit.
        let misfits = |(text, (_, ty)): (&Option<Cow<[u8]>>, &(String, String))| {
            let ty = type_named(ty, self.zone).ok().and_then(Reading::parsed);
            text.as_deref().zip(ty).is_some_and(|(text, ty)| parse_value(text, ty).is_none())
        };
        first.iter().zip(columns).all(is_name) || first.iter().zip(columns).any(misfits)
    }

    /// The columns with these names in the files, and how to read them.
    fn finish(self, names: Vec<String>, nulls: &[Vec<u8>]) -> Result<Vec<(String, Reading)>> {
        let Known { options, mut guesses, formats, zone } = self;
        if !options.columns.is_empty() {
            let columns = options.columns.iter().map(|(name, ty)| Ok((name.clone(), Reading::new(type_named(ty, zone)?, nulls, &formats)?)));
            return columns.collect();
        }
        let types = given_types(options, &names, zone)?;
        guesses.resize_with(names.len(), Default::default);
        let column = |((name, guesses), given): ((String, Guesses), Option<Type>)| {
            let [is_date, is_timestamp] = [0, 1].map(|kind| guesses.has_format[kind] && guesses.any != Guess::Nothing && formats[kind].is_some());
            let ty = match given {
                Some(ty) => ty,
                None if options.all_text => Type::Text,
                None if is_date => Type::Date,
                None if is_timestamp => formats[1].as_ref().expect("there's one").read.ty,
                None => guesses.any.ty(),
            };
            // Without it in the sample, dates are read in the usual way.
            let is_used = [is_date || given == Some(Type::Date), is_timestamp || given.is_some_and(|ty| ty.is_timestamp())];
            let formats = [0, 1].map(|kind| formats[kind].clone().filter(|_| is_used[kind]));
            Ok((name, Reading { is_certain: given.is_some() || guesses.any != Guess::Nothing, ..Reading::new(ty, nulls, &formats)? }))
        };
        names.into_iter().zip(guesses).zip(types).map(column).collect()
    }
}

const NO_END: &str = "this value starts with a quote, but there's no other one that ends it";

/// The delimiter or line break after a value.
fn value_end(bytes: &[u8], start: usize, delimiter: u8, quote: Option<u8>) -> Read<usize> {
    let from = if let Some(quote) = quote.filter(|quote| bytes[start] == *quote) { quoted_end(bytes, start + 1, quote)? + 1 } else { start };
    find(bytes, from, [delimiter, b'\n']).ok_or(Broken { at: start, what: NO_END })
}

/// The place of the quote that ends a value, given where its text starts.
fn quoted_end(bytes: &[u8], start: usize, quote: u8) -> Read<usize> {
    let mut at = start;
    loop {
        at = find(bytes, at, [quote]).ok_or(Broken { at: start - 1, what: NO_END })?;
        // There's always a line break after it.
        if bytes[at + 1] != quote {
            return Ok(at);
        }
        at += 2;
    }
}

fn names(row: &Row) -> Vec<String> {
    row.iter().map(|text| String::from_utf8_lossy(text.as_deref().unwrap_or_default()).into()).collect()
}

/// Makes up the names that are missing, and changes those that come more than once, in the same way as DuckDB. The first columns can get other names.
fn column_names(header: &[String], columns: usize, others: &[String]) -> Vec<String> {
    let width = columns.saturating_sub(1).to_string().len();
    let mut names: Vec<String> = vec![];
    for number in 0..columns {
        let name = others.get(number).or(header.get(number)).filter(|name| !name.is_empty()).cloned().unwrap_or_else(|| format!("column{number:0width$}"));
        let is_taken = |name: &String| names.iter().any(|other| other.eq_ignore_ascii_case(name));
        let others = (1..).map(|i| format!("{name}_{i}"));
        let name = [name.clone()].into_iter().chain(others).find(|name| !is_taken(name)).expect("there are enough numbers");
        names.push(name);
    }
    names
}

impl Format for Csv {
    fn mark(&self, piece: &[u8], columns: &[usize], marks: &mut Marks) -> Option<[State; STATES]> {
        // Without these, only the start of a line can be found, and whatever ends by itself.
        let separators = columns.iter().any(|column| *column > 0 || self.types[*column] == Type::Text || self.has_others);
        Some(marks.mark(piece, Marker { delimiter: self.delimiter, separators, quote: self.quote }))
    }

    fn lines(&self, piece: &[u8], state: State, marks: &mut Marks) -> Option<Range<usize>> {
        marks.start_in(state);
        let from = if state == EMPTY { piece.iter().take_while(|byte| is_nothing(byte)).count() } else { 0 };
        marks.lines(from)
    }

    fn first_line<'a>(&self, line: &'a [u8]) -> Read<&'a [u8]> {
        let line = content(line);
        if self.header.is_none() || line.is_empty() {
            return Ok(line);
        }
        Ok(&line[self.read_row(line, 0, &mut vec![])?..])
    }

    fn needs_first_line(&self) -> bool {
        true
    }

    fn marks_all(&self) -> bool {
        true
    }

    fn adapt(&self, first_line: &[u8], columns: &[usize], first: &str) -> std::result::Result<Option<Box<dyn Format>>, (usize, String)> {
        let line = content(first_line);
        let Some(header) = self.header.as_ref().filter(|_| !line.is_empty()) else { return Ok(None) };
        let mut row = vec![];
        self.read_row(line, 0, &mut row).map_err(|broken| (broken.at + first_line.len() - line.len(), broken.what.into()))?;
        let names = names(&row);
        if names == *header {
            return Ok(None);
        }
        let places = self.places(&names).or(self.by_name.then(|| vec![None; header.len()]));
        let places = places.ok_or_else(|| (0, format!("the first line has other names than in {first}. {ADVICE}")))?;
        // No file has those after the header.
        if let Some(missing) = columns.iter().find(|column| !self.by_name && **column < header.len() && places[**column].is_none()) {
            return Err((0, format!("there's no column `{}`, which is in {first}. {ADVICE}", header[*missing])));
        }
        Ok(Some(Box::new(Csv { columns: names.len(), places: Some(places), ..self.clone() })))
    }

    fn finder(&self, fields: &[(usize, usize)]) -> Box<dyn Finder> {
        // If a column comes after all of those in the file, the kernel doesn't find it either.
        let place = |column: usize| self.places.as_ref().map_or(Some(column), |places| *places.get(column)?);
        let missing = fields.iter().filter(|(_, column)| place(*column).is_none()).map(|(number, _)| *number).collect();
        let mut fields: Vec<(usize, usize)> = fields.iter().filter_map(|(number, column)| Some((*number, place(*column)?))).collect();
        fields.sort_by_key(|(_, column)| *column);
        let part = |fields: &[(usize, usize)]| {
            let (numbers, columns) = fields.iter().copied().unzip();
            Part { numbers, columns, kernels: Default::default() }
        };
        Box::new(CsvFinder { delimiter: self.delimiter, quote: self.quote, with_empty: self.columns == 1, missing, parts: fields.chunks(MOST_COLUMNS).map(part).collect() })
    }

    fn converter(&self, column: usize) -> (Option<Converter>, &[u8; 256]) {
        (Some(Converter::new(self.types[column]).unwrap_or(Converter::CsvText { quote: self.quote })), &self.ends)
    }

    fn nulls(&self, width: usize) -> Option<NullsFn> {
        Some(nulls(width, self.quote))
    }

    fn value<'a>(&self, column: usize, lines: Lines<'a>, place: usize, memory: &'a mut Unescaped) -> Read<Value<'a>> {
        let (text, has_quotes) = self.raw_text(lines.bytes, place)?;
        let text = if has_quotes { unescape(text, self.quote, memory) } else { text };
        let is_null = text.is_empty() || self.types[column] != Type::Text && self.nulls.iter().any(|null| null == text);
        Ok(if is_null { Value::Null } else { Value::Text(text) })
    }
}

impl Csv {
    /// The text of a value as it is in the file, without the quotes around it, and whether there are others in it.
    fn raw_text<'a>(&self, bytes: &'a [u8], place: usize) -> Read<(&'a [u8], bool)> {
        if let Some(quote) = self.quote.filter(|quote| bytes[place] == *quote) {
            let text = &bytes[place + 1..quoted_end(bytes, place + 1, quote)?];
            return Ok((text, text.contains(&quote)));
        }
        let rest = &bytes[place..];
        Ok((&rest[..rest.iter().position(|byte| self.ends[*byte as usize] & 1 == 1).expect("each line has an end")], false))
    }
}

/// Every two quotes are one.
fn unescape<'a>(text: &[u8], quote: Option<u8>, memory: &'a mut Unescaped) -> &'a [u8] {
    let quote = quote.expect("there are some in it");
    memory.add(|to| {
        let (mut from, mut len) = (0, 0);
        while from < text.len() {
            let next = find(text, from, [quote]).map_or(text.len(), |at| at + 1);
            to[len..][..next - from].copy_from_slice(&text[from..next]);
            len += next - from;
            // Only the last part has none.
            from = next + 1;
        }
        len
    })
}

struct CsvFinder {
    delimiter: u8,
    quote: Option<u8>,
    with_empty: bool,
    /// The numbers of the fields that the file doesn't have.
    missing: Vec<usize>,
    parts: Vec<Part>,
}

/// Some columns, from left to right.
struct Part {
    /// The number of each field, and that of its column.
    numbers: Vec<usize>,
    columns: Vec<usize>,
    /// These find the columns in all lines, and in some of them.
    kernels: [OnceLock<Kernel>; 2],
}

impl Finder for CsvFinder {
    fn next(&self, from: Lines, at: usize, most: usize, found: &mut Found) -> Read<usize> {
        let to = from.bytes.len() as u64;
        for places in [&mut found.starts, &mut found.ends] {
            places.clear();
            places.reserve(most);
        }
        let (starts, ends) = (found.starts.as_mut_ptr(), found.ends.as_mut_ptr());
        let mut search = LineSearch { bytes: from.bytes.as_ptr(), breaks: from.marks.breaks(), from: at as u64, to, starts, ends };
        let count = unsafe { lines(self.with_empty)(&mut search, most) as usize };
        for places in [&mut found.starts, &mut found.ends] {
            unsafe { places.set_len(count) };
        }
        if count > 0 {
            self.find_columns(from, None, found);
        }
        if count < most && search.from < to {
            return Err(self.no_end(from.bytes, search.from as usize));
        }
        Ok(search.from as usize)
    }

    fn find(&self, lines: Lines, rows: &[u32], found: &mut Found) -> Read<()> {
        if !rows.is_empty() {
            self.find_columns(lines, Some(rows), found);
        }
        Ok(())
    }
}

impl CsvFinder {
    /// Sets the places of the columns in all rows that were found, or only in some of them.
    fn find_columns(&self, lines: Lines, rows: Option<&[u32]>, found: &mut Found) {
        let count = rows.map_or(found.starts.len(), |rows| rows.len());
        // The line break is where there's nothing, so they are null.
        for number in &self.missing {
            match rows {
                None => found.places[*number][..count].copy_from_slice(&found.ends),
                Some(rows) => rows.iter().for_each(|row| found.places[*number][*row as usize] = found.ends[*row as usize]),
            }
        }
        for Part { numbers, columns, kernels } in &self.parts {
            let places: Vec<*mut u32> = numbers.iter().map(|number| found.places[*number].as_mut_ptr()).collect();
            let some = rows.is_some();
            let kernel = kernels[some as usize].get_or_init(|| compile(|| ColumnFinder { columns: columns.clone(), some }.generate()));
            let rows = rows.map_or(std::ptr::null(), |rows| rows.as_ptr());
            let search = ColumnSearch { separators: lines.marks.separators(), starts: found.starts.as_ptr(), ends: found.ends.as_ptr(), rows, places: places.as_ptr() };
            unsafe { kernel.function::<ColumnsFn>()(&search, count) };
        }
    }

    /// Why a line has no end: one of its values starts with a quote, and nothing ends it.
    fn no_end(&self, bytes: &[u8], mut at: usize) -> Broken {
        loop {
            match value_end(bytes, at, self.delimiter, self.quote) {
                Ok(end) => at = end + 1,
                Err(broken) => return broken,
            }
        }
    }
}
