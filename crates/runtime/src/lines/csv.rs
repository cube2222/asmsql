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
    ends,
};
use std::{ops::Range, sync::OnceLock};

/// If there's only one column, an empty line is a row with a null.
pub const SHORTEST_LINE: usize = 1;

pub struct Csv {
    delimiter: u8,
    columns: usize,
    /// The names in the first line of every file, unless there aren't any.
    header: Option<Vec<String>>,
    ends: [u8; 256],
    types: Vec<Type>,
}

impl Csv {
    /// Also returns the names and types of the columns.
    pub fn new(samples: &[Sample], delimiter: u8) -> Result<(Csv, Vec<(String, Type)>)> {
        let mut csv = Csv { delimiter, columns: 0, header: None, ends: ends(&[delimiter, b'\n', b'\r'], true), types: vec![] };
        let mut guesses: Vec<Guess> = vec![];
        let samples = samples.iter().filter(|sample| !without_mark(sample.bytes()).is_empty());
        for (i, sample) in samples.enumerate() {
            let mut bytes = without_mark(sample.bytes());
            let error = |at: usize, what: &str| sample.error(at, what);
            if i == 0 {
                let (row, end) = csv.row(bytes, 0).map_err(|broken| error(broken.at, broken.what))?;
                // Names are text. So if anything else is in the first line, it's a row like all others.
                let is_name = |text: &Option<Vec<u8>>| text.as_ref().is_none_or(|text| Guess::new(text) == Guess::Is(Type::Text));
                if row.iter().all(is_name) && row.iter().any(|text| text.is_some()) {
                    csv.header = Some(names(&row));
                    bytes = &bytes[end..];
                }
                csv.columns = row.len();
            } else {
                bytes = csv.first_line(bytes).map_err(|broken| error(broken.at, broken.what))?;
            }
            let skipped = sample.bytes().len() - bytes.len();
            let (mut at, mut lines) = (0, 0);
            while at < bytes.len() && lines < sample.lines {
                let (row, end) = match csv.row(bytes, at) {
                    Ok(row) => row,
                    // The sample ends in the middle of a value.
                    Err(_) if !sample.is_whole => break,
                    Err(broken) => return Err(error(broken.at + skipped, broken.what)),
                };
                if !csv.is_blank(bytes, at) {
                    if csv.header.is_none() {
                        csv.columns = csv.columns.max(row.len());
                    }
                    guesses.resize(csv.columns, Guess::Nothing);
                    guesses.iter_mut().zip(&row).for_each(|(guess, text)| *guess = guess.or(text.as_ref().map_or(Guess::Nothing, |text| Guess::new(text))));
                    lines += 1;
                }
                at = end;
            }
        }
        guesses.resize(csv.columns, Guess::Nothing);
        let names = column_names(csv.header.as_deref().unwrap_or_default(), csv.columns);
        csv.types = guesses.into_iter().map(Guess::ty).collect();
        let columns = names.into_iter().zip(csv.types.iter().copied()).collect();
        Ok((csv, columns))
    }

    /// All values of a row, and where the next one starts.
    fn row(&self, bytes: &[u8], mut at: usize) -> Read<(Vec<Option<Vec<u8>>>, usize)> {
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

    /// Whether there's nothing in a line that could be a row.
    fn is_blank(&self, bytes: &[u8], line: usize) -> bool {
        self.columns != 1 && (bytes[line] == b'\n' || bytes[line] == b'\r' && bytes[line + 1] == b'\n')
    }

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

fn names(row: &[Option<Vec<u8>>]) -> Vec<String> {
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
        let kind = Marker { delimiter: self.delimiter, separators: columns.iter().any(|column| *column > 0 || self.types[*column] == Type::Text) };
        Some(marks.mark(piece, kind, self.columns))
    }

    fn lines(&self, _: &[u8], state: State, marks: &mut Marks) -> Option<Range<usize>> {
        marks.start_in(state);
        marks.lines()
    }

    fn first_line<'a>(&self, line: &'a [u8]) -> Read<&'a [u8]> {
        let line = without_mark(line);
        let Some(header) = self.header.as_ref().filter(|_| !line.is_empty()) else { return Ok(line) };
        let (row, end) = self.row(line, 0)?;
        if names(&row) != *header {
            return Err(Broken { at: 0, what: "the first line has other names than in the first file" });
        }
        Ok(&line[end..])
    }

    fn finder(&self, fields: &[(usize, usize)]) -> Box<dyn Finder> {
        let mut fields = fields.to_vec();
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
