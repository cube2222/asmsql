//! Texts, which can be compressed on their own, so that any of them can be read without the ones before it.

use crate::{
    array::{Array, Ascending},
    flat::u32_at,
    kernels::{LONGEST_SYMBOL, LONGEST_TOKEN},
    values::{Content, Decoded, Room, Text, Values},
};
use extension::{TEXT_SLACK, broken, require};
use std::{ops::Range, sync::Arc};

/// Texts right after each other, given where each one starts, and where the last one ends.
pub struct Plain<'a> {
    pub starts: Ascending<'a>,
    pub bytes: &'a [u8],
}

impl<'a> Plain<'a> {
    fn get(&self, number: usize) -> &'a [u8] {
        let starts = self.starts.all();
        let end = *starts.get(number + 1).unwrap_or_else(|| broken("a code in it isn't in its dictionary"));
        self.bytes.get(starts[number]..end).unwrap_or_else(|| broken("the texts in it end after their buffer"))
    }

    pub fn decode(&self, rows: &[usize]) -> Values<'a> {
        Values { content: Content::Texts(rows.iter().map(|row| Text::InFile(self.get(*row))).collect()), valid: None }
    }
}

/// 16 bytes for each text: its length (u32), and then either all of it, or its first 4 bytes, the number of a buffer (u32), and where it starts in there (u32).
pub struct Views<'a> {
    pub views: &'a [u8],
    pub buffers: Vec<&'a [u8]>,
}

/// The most bytes that a text can have without a buffer.
const SHORT: usize = 12;

impl<'a> Views<'a> {
    pub fn decode(&self, rows: &[usize], is_valid: impl Fn(usize) -> bool) -> Content<'a> {
        let text = |(i, row): (usize, &usize)| {
            // What's there for nulls can refer to anything.
            if !is_valid(i) {
                return Text::InFile(&[]);
            }
            let view = &self.views[row * 16..][..16];
            let [len, _, buffer, start] = [0, 4, 8, 12].map(|at| u32_at(view, at) as usize);
            if len <= SHORT {
                return Text::InFile(&view[4..4 + len]);
            }
            let buffer: &'a [u8] = self.buffers.get(buffer).unwrap_or_else(|| broken("a text in it is in a buffer that isn't there"));
            Text::InFile(buffer.get(start..start + len).unwrap_or_else(|| broken("a text in it ends after its buffer")))
        };
        Content::Texts(rows.iter().enumerate().map(text).collect())
    }
}

/// Texts with FSST: each byte is a code for up to 8 bytes, and [`ESCAPE`] says that the next byte is only itself.
pub struct Codes<'a> {
    pub symbols: Vec<&'a [u8]>,
    pub codes: Plain<'a>,
}

const ESCAPE: u8 = 255;

impl<'a> Codes<'a> {
    /// Each symbol has 8 bytes in the file, of which only the first ones count.
    pub fn new(symbols: &'a [u8], lengths: &'a [u8], codes: Plain<'a>) -> Self {
        // There can be room for more of them than there are.
        require(symbols.len() / LONGEST_SYMBOL >= lengths.len().min(ESCAPE as usize) && lengths.iter().all(|len| *len as usize <= LONGEST_SYMBOL), "a dictionary in it has too few symbols, or too long ones");
        Codes { symbols: symbols.chunks(LONGEST_SYMBOL).zip(lengths).map(|(symbol, len)| &symbol[..*len as usize]).collect(), codes }
    }

    /// `lengths` says how long each text is, unless it's null.
    pub fn decode(&self, rows: &[usize], lengths: &Values, room: &Room<'a>) -> Content<'a> {
        decoded(rows, lengths, room, |row, out| {
            let mut codes = self.codes.get(row).iter();
            while let Some(code) = codes.next() {
                match (code, self.symbols.get(*code as usize)) {
                    (&ESCAPE, _) => out.push(&[*codes.next().unwrap_or_else(|| broken("a text in it isn't complete"))]),
                    (_, Some(symbol)) => out.push(symbol),
                    _ => broken("a code in it isn't in its dictionary"),
                }
            }
        })
    }
}

/// Texts with [OnPair](https://github.com/spiraldb/onpair): codes for up to 16 bytes each, given where those of each text start.
pub struct Pairs<'a> {
    pub tokens: Plain<'a>,
    pub starts: Ascending<'a>,
    pub codes: Box<Array<'a>>,
}

impl<'a> Pairs<'a> {
    pub fn decode(&self, rows: &[usize], lengths: &Values, room: &Room<'a>) -> Content<'a> {
        let starts = self.starts.all();
        require(tokens_are_fine(self.tokens.starts.all()), UNUSUAL_TOKENS);
        require(starts.last().is_none_or(|end| *end <= self.codes.len), MISSING_CODES);
        decoded(rows, lengths, room, |row, out| {
            for start in (starts[row]..starts[row + 1]).step_by(STEP) {
                let places: Vec<usize> = (start..starts[row + 1].min(start + STEP)).collect();
                for code in self.codes.decode(&places, room).as_numbers() {
                    out.push(self.tokens.get(usize::try_from(*code).unwrap_or(usize::MAX - 1)));
                }
            }
        })
    }
}

/// Without a limit for how short they are, a few bytes could stand for a text that never ends.
pub fn tokens_are_fine(starts: &[usize]) -> bool {
    starts.windows(2).all(|ends| (1..=LONGEST_TOKEN).contains(&(ends[1] - ends[0])))
}

pub const UNUSUAL_TOKENS: &str = "a dictionary in it has empty entries, or too long ones";
pub const MISSING_CODES: &str = "the texts in it have more codes than there are";
pub const OTHER_LENGTH: &str = "a text in it is longer than the file says, or shorter";

/// How many codes are decoded at once. There can be any number of them for a text.
const STEP: usize = 1024;

/// Decodes texts one after the other, and compares their lengths with what the file says.
fn decoded<'a>(rows: &[usize], lengths: &Values, room: &Room<'a>, mut decode: impl FnMut(usize, &mut Decoded<'a>)) -> Content<'a> {
    let mut all = Decoded::new(room.another());
    let mut places: Vec<Range<usize>> = vec![];
    for (i, row) in rows.iter().enumerate() {
        let start = all.bytes.len();
        if lengths.is_valid(i) {
            decode(*row, &mut all);
            require((all.bytes.len() - start) as i128 == lengths.as_numbers()[i], OTHER_LENGTH);
        }
        places.push(start..all.bytes.len());
    }
    all.push(&[0; TEXT_SLACK]);
    let all = Arc::new(all);
    Content::Texts(places.into_iter().map(|place| Text::Decoded(all.clone(), place)).collect())
}
