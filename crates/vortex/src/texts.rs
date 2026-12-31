//! Texts, which can be compressed on their own, so that any of them can be read without the ones before it.

use crate::{
    array::Array,
    flat::u32_at,
    values::{Content, Decoded, Room, Text, Values},
};
use extension::{TEXT_SLACK, broken, require};
use std::{ops::Range, sync::Arc};

/// Texts right after each other, given where each one starts, and where the last one ends.
pub struct Plain<'a> {
    starts: Vec<usize>,
    bytes: &'a [u8],
}

impl<'a> Plain<'a> {
    /// The starts are in order.
    pub fn new(starts: Vec<usize>, bytes: &'a [u8]) -> Self {
        require(starts.last().is_none_or(|end| *end <= bytes.len()), "the texts in it end after their buffer");
        Plain { starts, bytes }
    }

    fn get(&self, number: usize) -> &'a [u8] {
        let end = *self.starts.get(number + 1).unwrap_or_else(|| broken("a code in it isn't in its dictionary"));
        &self.bytes[self.starts[number]..end]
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
    symbols: Vec<&'a [u8]>,
    codes: Plain<'a>,
}

const ESCAPE: u8 = 255;

impl<'a> Codes<'a> {
    /// Each symbol has 8 bytes in the file, of which only the first ones count.
    pub fn new(symbols: &'a [u8], lengths: &'a [u8], codes: Plain<'a>) -> Self {
        // There can be room for more of them than there are.
        require(symbols.len() / 8 >= lengths.len().min(ESCAPE as usize) && lengths.iter().all(|len| *len <= 8), "a dictionary in it has too few symbols, or too long ones");
        Codes { symbols: symbols.chunks(8).zip(lengths).map(|(symbol, len)| &symbol[..*len as usize]).collect(), codes }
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
    tokens: Plain<'a>,
    starts: Vec<usize>,
    codes: Box<Array<'a>>,
}

impl<'a> Pairs<'a> {
    pub fn new(tokens: Plain<'a>, starts: Vec<usize>, codes: Box<Array<'a>>) -> Self {
        // Without a limit for how short they are, a few bytes could stand for a text that never ends.
        require(tokens.starts.windows(2).all(|ends| (1..=16).contains(&(ends[1] - ends[0]))), "a dictionary in it has empty entries, or too long ones");
        require(starts.last().is_none_or(|end| *end <= codes.len), "the texts in it have more codes than there are");
        Pairs { tokens, starts, codes }
    }

    pub fn decode(&self, rows: &[usize], lengths: &Values, room: &Room<'a>) -> Content<'a> {
        decoded(rows, lengths, room, |row, out| {
            for start in (self.starts[row]..self.starts[row + 1]).step_by(STEP) {
                let places: Vec<usize> = (start..self.starts[row + 1].min(start + STEP)).collect();
                for code in self.codes.decode(&places, room).as_numbers() {
                    out.push(self.tokens.get(usize::try_from(*code).unwrap_or(usize::MAX - 1)));
                }
            }
        })
    }
}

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
            require((all.bytes.len() - start) as i128 == lengths.as_numbers()[i], "a text in it is longer than the file says, or shorter");
        }
        places.push(start..all.bytes.len());
    }
    all.push(&[0; TEXT_SLACK]);
    let all = Arc::new(all);
    Content::Texts(places.into_iter().map(|place| Text::Decoded(all.clone(), place)).collect())
}
