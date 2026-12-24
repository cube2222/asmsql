//! CSV, and the same with tabs or something else between the values.
//!
//! This is a simple version, which looks at one value after the other. A quote only means something at the start of a value.
//! After that, only the next quote that isn't followed by another one ends it. Everywhere else, quotes are just characters.

use super::{
    Broken, Finder, Format, Found, Lines, Read, Unescaped, Value,
    json::without_mark,
    sample::Sample,
    search::{find, find_far},
    split::{STATES, Shape, State},
};
use crate::{Result, Type};
use compiler::{Converter, Guess, ends};
use std::ops::Range;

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
        let lines = Lines { bytes, has_quotes: true };
        let mut row = vec![];
        loop {
            let mut memory = Unescaped::default();
            let end = self.value_end(bytes, at)?;
            memory.start(end - at);
            row.push(self.text(lines, at, &mut memory)?.map(|text| text.to_vec()));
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

    /// The delimiter or line break after a value.
    fn value_end(&self, bytes: &[u8], start: usize) -> Read<usize> {
        let from = if bytes[start] == b'"' { quoted_end(bytes, start + 1)? + 1 } else { start };
        find(bytes, from, [self.delimiter, b'\n']).ok_or(Broken { at: start, what: NO_END })
    }

    /// The line break after the row in which this value is.
    fn row_end(&self, Lines { bytes, has_quotes }: Lines, start: usize) -> Read<usize> {
        if !has_quotes {
            return Ok(find_far(bytes, start, b'\n').expect("each line has an end"));
        }
        let mut at = start;
        loop {
            at = find(bytes, at, [b'"', b'\n']).ok_or(Broken { at: start, what: NO_END })?;
            if bytes[at] == b'\n' {
                return Ok(at);
            }
            at = if at == start || bytes[at - 1] == self.delimiter { quoted_end(bytes, at + 1)? + 1 } else { at + 1 };
        }
    }
}

const NO_END: &str = "this value starts with a quote, but there's no other one that ends it";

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

/// At the start of a value.
const START: State = State(0);
/// After that, or after a value in quotes.
const INSIDE: State = State(1);
const QUOTED: State = State(2);
/// After a quote in a value that started with one. Either that's the end of it, or another quote comes next.
const AFTER_QUOTE: State = State(3);

impl Format for Csv {
    fn has_states(&self) -> bool {
        true
    }

    fn shape(&self, piece: &[u8], state: State) -> Shape {
        let has_quotes = find_far(piece, 0, b'"').is_some();
        self.shape_with(piece, state, has_quotes)
    }

    fn shapes(&self, piece: &[u8]) -> [Shape; STATES] {
        let has_quotes = find_far(piece, 0, b'"').is_some();
        let shape = |state| self.shape_with(piece, state, has_quotes);
        let start = shape(START);
        if piece[0] == b'"' {
            return [start, shape(INSIDE), shape(QUOTED), shape(AFTER_QUOTE)];
        }
        [start.clone(), start.clone(), shape(QUOTED), start]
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
        let csv = Csv { header: None, types: vec![], ..*self };
        Box::new(CsvFinder { csv, fields })
    }

    fn converter(&self, column: usize) -> (Option<Converter>, &[u8; 256]) {
        let text = Converter::CsvText { delimiter: self.delimiter };
        (Some(Converter::new(self.types[column]).unwrap_or(text)), &self.ends)
    }

    fn value<'a>(&self, _: usize, lines: Lines<'a>, place: usize, memory: &'a mut Unescaped) -> Read<Value<'a>> {
        Ok(self.text(lines, place, memory)?.map_or(Value::Null, Value::Text))
    }
}

impl Csv {
    /// The text of a value, or `None` if it's empty.
    fn text<'a>(&self, Lines { bytes, .. }: Lines<'a>, place: usize, memory: &'a mut Unescaped) -> Read<Option<&'a [u8]>> {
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

impl Csv {
    fn shape_with(&self, piece: &[u8], state: State, has_quotes: bool) -> Shape {
        let is_start = |at: usize| if at == 0 { state == START } else { piece[at - 1] == self.delimiter || piece[at - 1] == b'\n' };
        let mut lines: Option<Range<usize>> = None;
        let shape = |end, lines| Shape { end, lines, has_quotes };
        let (mut at, mut quoted) = match state {
            QUOTED => (0, true),
            AFTER_QUOTE if piece[0] == b'"' => (1, true),
            _ => (0, false),
        };
        loop {
            if quoted {
                let end = if has_quotes { find(piece, at, [b'"']) } else { None };
                let Some(end) = end else { return shape(QUOTED, lines) };
                match piece.get(end + 1) {
                    None => return shape(AFTER_QUOTE, lines),
                    Some(b'"') => at = end + 2,
                    Some(_) => (at, quoted) = (end + 1, false),
                }
                continue;
            }
            // Up to the next value that starts with a quote.
            let mut next = at;
            let quote = loop {
                match if has_quotes { find(piece, next, [b'"']) } else { None } {
                    Some(quote) if !is_start(quote) => next = quote + 1,
                    quote => break quote,
                }
            };
            let part = &piece[at..quote.unwrap_or(piece.len())];
            if let Some(last) = part.iter().rposition(|byte| *byte == b'\n') {
                let start = lines.map_or_else(|| at + find_far(part, 0, b'\n').unwrap() + 1, |lines| lines.start);
                lines = Some(start..at + last + 1);
            }
            let Some(quote) = quote else { return shape(if is_start(piece.len()) { START } else { INSIDE }, lines) };
            (at, quoted) = (quote + 1, true);
        }
    }
}

struct CsvFinder {
    csv: Csv,
    /// The number of each field, and that of its column. Sorted by column.
    fields: Vec<(usize, usize)>,
}

impl Finder for CsvFinder {
    fn next(&self, lines: Lines, mut at: usize, most: usize, found: &mut Found) -> Read<usize> {
        while at < lines.bytes.len() && found.starts.len() < most {
            if self.csv.is_blank(lines.bytes, at) {
                at = self.csv.row_end(lines, at)? + 1;
                continue;
            }
            let last = self.find_in(lines.bytes, at, found.starts.len(), &mut found.places)?;
            let end = self.csv.row_end(lines, last)?;
            found.starts.push(at as u32);
            at = end + 1;
        }
        Ok(at)
    }

    fn find(&self, lines: Lines, rows: &[u32], found: &mut Found) -> Read<()> {
        for &row in rows {
            self.find_in(lines.bytes, found.starts[row as usize] as usize, row as usize, &mut found.places)?;
        }
        Ok(())
    }
}

impl CsvFinder {
    /// Finds the fields of a row, and returns where the last value starts that it looked at.
    fn find_in(&self, bytes: &[u8], line: usize, row: usize, places: &mut [Vec<u32>]) -> Read<usize> {
        let (mut at, mut column) = (line, 0);
        for (i, (number, wanted)) in self.fields.iter().enumerate() {
            while column < *wanted {
                let end = self.csv.value_end(bytes, at)?;
                if bytes[end] == b'\n' {
                    // The others are missing.
                    self.fields[i..].iter().for_each(|(number, _)| places[*number][row] = end as u32);
                    return Ok(end);
                }
                (at, column) = (end + 1, column + 1);
            }
            places[*number][row] = at as u32;
        }
        Ok(at)
    }
}
