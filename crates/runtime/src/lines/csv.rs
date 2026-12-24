//! CSV, and the same with tabs or something else between the values.
//!
//! A quote only means something at the start of a value. After that, only the next quote that isn't followed by another one ends
//! it. Everywhere else, quotes are just characters.
//!
//! First, all delimiters and line breaks of a piece are marked, except for those in quotes (`marks.rs`). Then lines and columns are
//! found by counting these marks. The simple code that looks at one value after the other is only for the sample, for headers, and
//! for finding out what's wrong with a file.

use super::{
    Broken, Finder, Format, Found, Lines, Marks, Read, Unescaped, Value,
    json::without_mark,
    marks::{EMPTY, is_nothing},
    sample::Sample,
    search::find,
    split::{STATES, State},
};
use crate::{
    Result, Type,
    kernels::{compile, lines, nulls},
};
use backend::Kernel;
use compiler::{
    Converter, Guess,
    csv::{ColumnFinder, ColumnSearch, ColumnsFn, LineSearch, MOST_COLUMNS, Marker, NullsFn},
    ends, parse_value,
};
use std::{ops::Range, sync::OnceLock};

/// If there's only one column, an empty line is a row with a null.
pub const SHORTEST_LINE: usize = 1;

/// What can be between values, if nobody says what it is. If several would work equally well, it's the first one.
const DELIMITERS: [u8; 4] = [b',', b'|', b';', b'\t'];

/// A row with its values, or nothing where they are null.
type Row = Vec<Option<Vec<u8>>>;

#[derive(Clone)]
pub struct Csv {
    delimiter: u8,
    columns: usize,
    /// The names in the first line of every file, unless there aren't any.
    header: Option<Vec<String>>,
    /// Which column of the file each column of the table is, if they aren't the same. Some may be missing.
    places: Option<Vec<Option<usize>>>,
    /// Whether that can happen, because there are several files.
    has_others: bool,
    ends: [u8; 256],
    types: Vec<Type>,
}

impl Csv {
    /// Given the start of the first files, and how many there are. Also returns the names and types of the columns.
    pub fn new(samples: &[Sample], files: usize, delimiter: Option<u8>) -> Result<(Csv, Vec<(String, Type)>)> {
        let delimiter = delimiter.unwrap_or_else(|| find_delimiter(samples));
        let mut csv = Csv { delimiter, columns: 0, header: None, places: None, has_others: files > 1, ends: ends(&[delimiter, b'\n', b'\r'], true), types: vec![] };
        let mut samples = samples.iter().filter(|sample| !content(sample.bytes()).is_empty());
        let Some(first) = samples.next() else { return Ok((csv, vec![])) };
        let mut rows = csv.rows(first)?;
        if is_header(&rows[0], &rows[1..]) {
            csv.header = Some(names(&rows.remove(0)));
        }
        rows.truncate(first.lines);
        for sample in samples {
            let mut others = csv.rows(sample)?;
            if csv.header.is_some() {
                let places = csv.places(&names(&others.remove(0))).map_err(|what| sample.error(0, what))?;
                let value = |row: &mut Row, place: &Option<usize>| place.and_then(|place| row.get_mut(place)?.take());
                others.iter_mut().for_each(|row| *row = places.iter().map(|place| value(row, place)).collect());
            }
            rows.extend(others.into_iter().take(sample.lines));
        }
        if csv.header.is_none() {
            csv.columns = rows.iter().map(|row| row.len()).max().unwrap_or(0);
        }
        csv.types = guesses(&rows, csv.columns).into_iter().map(Guess::ty).collect();
        let names = column_names(csv.header.as_deref().unwrap_or_default(), csv.columns);
        let columns = names.into_iter().zip(csv.types.iter().copied()).collect();
        Ok((csv, columns))
    }

    /// The first rows of a file that isn't empty, including the names of the columns if it has them, so that's at least one. The first
    /// file says how many columns there are.
    fn rows(&mut self, sample: &Sample) -> Result<Vec<Row>> {
        let bytes = content(sample.bytes());
        let (mut at, mut rows) = (0, vec![]);
        while at < bytes.len() && rows.len() <= sample.lines {
            let (row, end) = match self.row(bytes, at) {
                Ok(row) => row,
                // The sample ends in the middle of a value.
                Err(_) if !sample.is_whole && !rows.is_empty() => break,
                Err(broken) => return Err(sample.error(broken.at + sample.bytes().len() - bytes.len(), broken.what)),
            };
            if self.columns == 0 {
                self.columns = row.len();
            }
            // If there's only one column, a line with nothing in it is a row.
            if self.columns == 1 || !matches!(&bytes[at..end], b"\n" | b"\r\n") {
                rows.push(row);
            }
            at = end;
        }
        Ok(rows)
    }

    /// All values of a row, and where the next one starts.
    fn row(&self, bytes: &[u8], mut at: usize) -> Read<(Row, usize)> {
        let mut row = vec![];
        loop {
            let mut memory = Unescaped::default();
            let end = value_end(bytes, at, self.delimiter)?;
            memory.start(end - at);
            row.push(self.text(bytes, at, &mut memory)?.map(|text| text.to_vec()));
            at = end + 1;
            if bytes[end] == b'\n' {
                return Ok((row, at));
            }
        }
    }

    /// Where the columns of the table are in a file with these names. If a name comes more than once, so does the column. Fails if
    /// none of them are there.
    fn places(&self, names: &[String]) -> std::result::Result<Vec<Option<usize>>, String> {
        let header = self.header.as_deref().unwrap_or_default();
        let place = |(column, name): (usize, &String)| {
            let before = header[..column].iter().filter(|other| other.eq_ignore_ascii_case(name)).count();
            names.iter().enumerate().filter(|(_, other)| other.eq_ignore_ascii_case(name)).nth(before).map(|(place, _)| place)
        };
        let places: Vec<Option<usize>> = header.iter().enumerate().map(place).collect();
        let is_known = places.iter().any(|place| place.is_some());
        is_known.then_some(places).ok_or_else(|| "the first line has other names than in the first file".into())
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

/// Finds out what's between the values: something that splits the first line into as many values as most of the others, and into as
/// many as possible.
fn find_delimiter(samples: &[Sample]) -> u8 {
    let mut marks = Marks::default();
    let mut score = |delimiter: u8| {
        let mut counts = vec![];
        for sample in samples.iter().filter(|sample| !sample.bytes().is_empty()) {
            counts.extend(marks.values_per_line(without_mark(sample.bytes()), delimiter).into_iter().take(sample.lines));
        }
        let first = counts.first().copied().unwrap_or(1);
        let same = counts.iter().filter(|count| **count == first).count();
        if same * 2 >= counts.len() { same * (first - 1) } else { 0 }
    };
    let scores = DELIMITERS.map(|delimiter| (delimiter, score(delimiter)));
    scores.into_iter().reduce(|best, other| if other.1 > best.1 { other } else { best }).expect("there are some").0
}

/// Whether the first row has the names of the columns. That's the case if one of its values doesn't fit those of the others, or if
/// all columns are text, because then nothing speaks against it.
fn is_header(first: &Row, others: &[Row]) -> bool {
    let fits = |text: &[u8], ty: Type| match ty {
        Type::Text => true,
        // Whole numbers and others can be in the same column.
        Type::Int64 | Type::Float64 => parse_value(text, Type::Float64).is_some(),
        _ => parse_value(text, ty).is_some(),
    };
    // A single row only has names if it looks like that.
    let rows = if others.is_empty() { std::slice::from_ref(first) } else { others };
    let types: Vec<Type> = guesses(rows, first.len()).into_iter().map(Guess::ty).collect();
    let mut values = first.iter().zip(&types).filter_map(|(text, ty)| Some((text.as_ref()?, *ty))).peekable();
    values.peek().is_some() && (types.iter().all(|ty| *ty == Type::Text) || values.any(|(text, ty)| !fits(text, ty)))
}

/// What the values of each column could be.
fn guesses(rows: &[Row], columns: usize) -> Vec<Guess> {
    let mut guesses = vec![Guess::Nothing; columns];
    for row in rows {
        guesses.iter_mut().zip(row).for_each(|(guess, text)| *guess = guess.or(text.as_ref().map_or(Guess::Nothing, |text| Guess::new(text))));
    }
    guesses
}

const NO_END: &str = "this value starts with a quote, but there's no other one that ends it";

/// The delimiter or line break after a value.
fn value_end(bytes: &[u8], start: usize, delimiter: u8) -> Read<usize> {
    let from = if bytes[start] == b'"' { quoted_end(bytes, start + 1)? + 1 } else { start };
    find(bytes, from, [delimiter, b'\n']).ok_or(Broken { at: start, what: NO_END })
}

/// The place of the quote that ends a value, given where its text starts.
fn quoted_end(bytes: &[u8], start: usize) -> Read<usize> {
    let mut at = start;
    loop {
        at = find(bytes, at, [b'"']).ok_or(Broken { at: start - 1, what: NO_END })?;
        // There's always a line break after it.
        if bytes[at + 1] != b'"' {
            return Ok(at);
        }
        at += 2;
    }
}

fn names(row: &Row) -> Vec<String> {
    row.iter().map(|text| text.as_ref().map_or(String::new(), |text| String::from_utf8_lossy(text).into())).collect()
}

/// Makes up the names that are missing, and changes those that come more than once, in the same way as DuckDB.
fn column_names(header: &[String], columns: usize) -> Vec<String> {
    let width = columns.saturating_sub(1).to_string().len();
    let mut names: Vec<String> = vec![];
    for number in 0..columns {
        let name = header.get(number).filter(|name| !name.is_empty()).cloned().unwrap_or_else(|| format!("column{number:0width$}"));
        let is_taken = |name: &String| names.iter().any(|other| other.eq_ignore_ascii_case(name));
        let others = (1..).map(|i| format!("{name}_{i}"));
        let name = [name.clone()].into_iter().chain(others).find(|name| !is_taken(name)).expect("there are enough numbers");
        names.push(name);
    }
    names
}

impl Format for Csv {
    fn explore(&self, piece: &[u8], columns: &[usize], marks: &mut Marks) -> Option<[State; STATES]> {
        // Without these, only the start of a line can be found, and whatever ends by itself.
        let separators = columns.iter().any(|column| *column > 0 || self.types[*column] == Type::Text || self.has_others);
        Some(marks.mark(piece, Marker { delimiter: self.delimiter, separators }))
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
        let (_, end) = self.row(line, 0)?;
        Ok(&line[end..])
    }

    fn adapt(&self, first_line: &[u8], columns: &[usize]) -> std::result::Result<Option<Box<dyn Format>>, (usize, String)> {
        let line = content(first_line);
        let Some(header) = self.header.as_ref().filter(|_| !line.is_empty()) else { return Ok(None) };
        let (row, _) = self.row(line, 0).map_err(|broken| (broken.at + first_line.len() - line.len(), broken.what.into()))?;
        let names = names(&row);
        if names == *header {
            return Ok(None);
        }
        let places = self.places(&names).map_err(|what| (0, what))?;
        if let Some(missing) = columns.iter().find(|column| places[**column].is_none()) {
            return Err((0, format!("there's no column `{}`, which is in the first file", header[*missing])));
        }
        Ok(Some(Box::new(Csv { columns: names.len(), places: Some(places), ..self.clone() })))
    }

    fn finder(&self, fields: &[(usize, usize)]) -> Box<dyn Finder> {
        let place = |column: usize| self.places.as_ref().map_or(column, |places| places[column].expect("the file has all columns that are needed"));
        let mut fields: Vec<(usize, usize)> = fields.iter().map(|(number, column)| (*number, place(*column))).collect();
        fields.sort_by_key(|(_, column)| *column);
        let part = |fields: &[(usize, usize)]| {
            let (numbers, columns) = fields.iter().copied().unzip();
            Part { numbers, columns, kernels: Default::default() }
        };
        Box::new(CsvFinder { delimiter: self.delimiter, with_empty: self.columns == 1, parts: fields.chunks(MOST_COLUMNS).map(part).collect() })
    }

    fn converter(&self, column: usize) -> (Option<Converter>, &[u8; 256]) {
        (Some(Converter::new(self.types[column]).unwrap_or(Converter::CsvText)), &self.ends)
    }

    fn nulls(&self, width: usize) -> Option<NullsFn> {
        Some(nulls(width))
    }

    fn value<'a>(&self, _: usize, lines: Lines<'a>, place: usize, memory: &'a mut Unescaped) -> Read<Value<'a>> {
        Ok(self.text(lines.bytes, place, memory)?.map_or(Value::Null, Value::Text))
    }
}

impl Csv {
    /// The text of a value, or `None` if it's empty.
    fn text<'a>(&self, bytes: &'a [u8], place: usize, memory: &'a mut Unescaped) -> Read<Option<&'a [u8]>> {
        let text = if bytes[place] == b'"' {
            let text = &bytes[place + 1..quoted_end(bytes, place + 1)?];
            if text.contains(&b'"') { unescape(text, memory) } else { text }
        } else {
            let rest = &bytes[place..];
            &rest[..rest.iter().position(|byte| self.ends[*byte as usize] & 1 == 1).expect("each line has an end")]
        };
        Ok((!text.is_empty()).then_some(text))
    }
}

/// Every two quotes are one.
fn unescape<'a>(text: &[u8], memory: &'a mut Unescaped) -> &'a [u8] {
    memory.add(|to| {
        let (mut from, mut len) = (0, 0);
        while from < text.len() {
            let next = find(text, from, [b'"']).map_or(text.len(), |at| at + 1);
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
    with_empty: bool,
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
            match value_end(bytes, at, self.delimiter) {
                Ok(end) => at = end + 1,
                Err(broken) => return broken,
            }
        }
    }
}
