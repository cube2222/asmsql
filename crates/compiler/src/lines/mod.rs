//! Generates the kernels that turn the fields of JSON and CSV files into values, one for each type. They get the places
//! where a field starts in many lines, and find its end themselves.
//!
//! They only know the usual ways to write a value. Rows with anything else, which includes nulls, go into a list, and
//! whoever calls them has to look at these again, with [`parse`] for example. That's rare in most files, and keeps the
//! kernels short and free of branches.
//!
//! `json.rs` and `csv.rs` have what only one of the two formats needs.

pub mod csv;
mod dates;
mod json;
mod nulls;
mod numbers;
mod parse;

pub use json::{EscapedTexts, JsonFindFn, JsonFinder, JsonLines, JsonSearch, UnescapeFn, nulls as json_nulls, unescape, unescape_memory};
pub use nulls::NullsFn;
pub use parse::{Guess, parse};

use crate::{
    TEXT_SLACK, Text, Type,
    text::{constants, text_at},
};
use backend::{B16, BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::{mem::offset_of, ops::Range};

/// What a kernel makes of a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Converter {
    /// A whole number with 64 bits.
    Integer,
    /// The closest float with 64 bits.
    Float,
    Boolean,
    Date,
    /// In microseconds.
    Timestamp,
    /// A string in JSON, without its quotes. Anything that isn't a string is unusual, and so are escaped characters.
    JsonText,
    /// Any value in JSON as it is in the file. Only null is unusual, or if there's no value.
    JsonRaw,
    /// Any field in a CSV file, whose end is marked. If it's in quotes, they aren't part of the value. Empty ones are unusual, and
    /// so are those with quotes inside of quotes.
    CsvText,
}

/// Some lines, and where one of their fields is.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Fields {
    /// The first line, and the end of the last one, which is always a line break. It must be possible to read
    /// [`LINES_SLACK`] bytes after that. Nothing else is certain about what's in there.
    pub start: *const u8,
    pub end: *const u8,
    /// Where the field starts in each row, as a distance from `start`. It has to be before `end`.
    pub places: *const u32,
    /// What can come after a value, see [`ends`].
    pub ends: *const [u8; 256],
    /// Marks for the ends of values, and for quotes, see [`csv::Marked`]. Only for text in CSV files.
    pub separators: *const u64,
    pub quotes: *const u64,
    /// Gets the numbers of the rows that the kernel couldn't convert. Needs room for one more than there are rows.
    pub unusual: *mut u32,
}

/// Takes the fields, how many rows there are (at least one), and where to write the values. Returns how many rows are
/// unusual. What it writes for these can be anything.
pub type ConvertFn = unsafe extern "C" fn(*const Fields, usize, *mut u8) -> u64;

/// How many bytes kernels may read after the last line.
pub const LINES_SLACK: usize = 128;

const _: () = assert!(TEXT_SLACK <= LINES_SLACK);

/// The bits in [`ends`]: whether a value can end before this byte, and whether one in quotes can.
const ENDS_PLAIN: u8 = 1;
const ENDS_QUOTED: u8 = 2;

/// Says for each byte what it ends, given those that end a value without quotes, and whether values can be in quotes. If
/// something else comes after a value, it's unusual.
pub const fn ends(plain: &[u8], quoted: bool) -> [u8; 256] {
    let mut ends = [0; 256];
    let mut i = 0;
    while i < plain.len() {
        ends[plain[i] as usize] = ENDS_PLAIN;
        i += 1;
    }
    if quoted {
        ends[b'"' as usize] |= ENDS_QUOTED;
    }
    ends
}

impl Converter {
    /// For all types that a column of such a file can have, apart from text.
    pub fn new(ty: Type) -> Option<Converter> {
        match ty {
            Type::Int64 => Some(Converter::Integer),
            Type::Float64 => Some(Converter::Float),
            Type::Boolean => Some(Converter::Boolean),
            Type::Date => Some(Converter::Date),
            Type::Timestamp => Some(Converter::Timestamp),
            _ => None,
        }
    }

    pub fn ty(self) -> Type {
        match self {
            Converter::Integer => Type::Int64,
            Converter::Float => Type::Float64,
            Converter::Boolean => Type::Boolean,
            Converter::Date => Type::Date,
            Converter::Timestamp => Type::Timestamp,
            Converter::JsonText | Converter::JsonRaw | Converter::CsvText => Type::Text,
        }
    }

    pub fn generate(self) -> Function {
        match self {
            Converter::Integer => numbers::integers(),
            Converter::Float => numbers::floats(),
            Converter::Boolean => booleans(),
            Converter::Date => dates::dates(),
            Converter::Timestamp => dates::timestamps(),
            Converter::JsonText => json::texts(),
            Converter::JsonRaw => json::raw_values(),
            Converter::CsvText => csv::texts(),
        }
    }

    /// The memory that the kernels read apart from what they get as arguments.
    pub fn memory() -> Vec<Range<usize>> {
        [&numbers::memory()[..], &[dates::memory(), constants()]].concat()
    }
}

/// A kernel that goes from row to row.
struct Rows {
    f: Builder,
    /// See [`Fields`].
    start: Var<P>,
    end: Var<P>,
    ends: Var<P>,
    unusual: Var<P>,
    unusual_count: Var<X>,
    row: Var<X>,
    count: Var<X>,
    out: Var<P>,
    next: Label,
}

impl Rows {
    /// Starts with the next row, and returns where its field is.
    fn new() -> (Rows, Val<P>) {
        let mut f = Builder::new();
        let (fields, count, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
        let offsets = [offset_of!(Fields, start), offset_of!(Fields, end), offset_of!(Fields, places), offset_of!(Fields, ends), offset_of!(Fields, unusual)];
        let [start, end, places, ends, unusual] = offsets.map(|offset| {
            let pointer = f.ldr_p(fields, offset);
            f.variable(pointer)
        });
        let zero = f.mov_x_imm(0);
        let (unusual_count, row) = (f.variable(zero), f.variable(zero));
        let next = f.place_here();
        let place = f.ldr_w_at(places, row);
        let at = f.add_p(start, place);
        (Rows { f, start, end, ends, unusual, unusual_count, row, count, out, next }, at)
    }

    /// Whether a value can end before this byte. `quoted` is 1 if it started after a quote.
    fn ends_at(&mut self, at: Val<P>, quoted: Var<X>) -> Val<X> {
        let f = &mut self.f;
        let after = f.ldrb(at, 0);
        let ends = f.ldrb_at(self.ends, after);
        // First the bit for plain values, and then the one for those in quotes.
        let ends = f.lsr_x_by(ends, quoted);
        f.and_x_imm(ends, Mask(BitRange { start: 0, len: 1 }))
    }

    /// Writes a number, and continues with the next row. After the last one, the function returns. Whatever comes after that
    /// has to be jumped to.
    fn finish(mut self, value: Val<X>, is_usual: Val<X>, ty: Type) -> Builder {
        let f = &mut self.f;
        let width = ty.stored().width();
        if width == 4 { f.str_w(value, self.out, 0) } else { f.str_x(value, self.out, 0) }
        f.str_w_at(self.row, self.unusual, self.unusual_count);
        let more = f.add_x_imm(self.unusual_count, 1);
        let more = f.sub_x(more, is_usual);
        f.set(self.unusual_count, more);
        self.advance(width);
        self.f
    }

    /// The same for a string. Jumping to `unusual` skips the row instead.
    fn finish_text(mut self, text: Range<Var<P>>, unusual: Label) -> Function {
        let f = &mut self.f;
        let len = f.distance(text.end, text.start);
        let [first, rest] = text_at(f, len, text.start.fixed());
        f.stp_x(first, rest, self.out, 0);
        let next = f.place_here();
        self.advance(size_of::<Text>());
        let f = &mut self.f;
        f.place(unusual);
        f.str_w_at(self.row, self.unusual, self.unusual_count);
        let more = f.add_x_imm(self.unusual_count, 1);
        f.set(self.unusual_count, more);
        f.jump(next);
        self.f.finish()
    }

    fn advance(&mut self, width: usize) {
        let f = &mut self.f;
        let after = f.add_p_imm(self.out, width);
        f.set(self.out, after);
        let row = f.add_x_imm(self.row, 1);
        f.set(self.row, row);
        f.branch_x(self.row, Cond::Ne, self.count, self.next);
        let count = f.get(self.unusual_count);
        f.ret(count);
    }
}

/// Skips a quote, and returns 1 if there was one, or 0. Usually, either all values of a column have one or none. So the CPU
/// can guess that, and look at the value before it has seen what's in front of it. This starts a new block.
fn skip_quote(f: &mut Builder, at: Val<P>) -> (Val<P>, Var<X>) {
    let zero = f.mov_x_imm(0);
    let (start, quoted) = (f.variable(at), f.variable(zero));
    let first = f.ldrb(at, 0);
    let go_on = f.label();
    f.branch_x_imm(first, Cond::Ne, b'"' as usize, go_on);
    let (after, one) = (f.add_p_imm(at, 1), f.mov_x_imm(1));
    f.set(start, after);
    f.set(quoted, one);
    f.place(go_on);
    (start.fixed(), quoted)
}

/// `true` and `false`, in any case.
fn booleans() -> Function {
    let (mut rows, at) = Rows::new();
    let f = &mut rows.f;
    let (at, quoted) = skip_quote(f, at);
    let lower = f.constant::<X>(0x2020_2020);
    let [word_true, word_false] = [b"true", b"fals"].map(|word| f.constant::<X>(u32::from_le_bytes(*word) as u64));
    let (word, last) = (f.ldur_w(at, 0), f.ldrb(at, 4));
    let (word, last) = (f.orr_x(word, lower), f.orr_x(last, lower));
    let is_true = f.compare_x(word, Cond::Eq, word_true);
    let is_false = f.compare_x(word, Cond::Eq, word_false);
    let e = f.constant::<X>(0x2020_2020 | b'e' as u64);
    let has_last = f.compare_x(last, Cond::Eq, e);
    let is_false = f.and_x(is_false, has_last);
    let end = f.add_p_imm(at, 4);
    let end = f.add_p(end, is_false);
    let is_word = f.orr_x(is_true, is_false);
    let ends = rows.ends_at(end, quoted);
    let is_usual = rows.f.and_x(ends, is_word);
    rows.finish(is_true, is_usual, Type::Boolean).finish()
}

/// Searches for the first of some bytes.
struct Search<'a> {
    wanted: &'a [Val<B16>],
    /// Where to go if none comes before this.
    end: Var<P>,
    none: Label,
}

impl Search<'_> {
    /// Moves `at` to the first one. If the string is long, most of it is searched 64 bytes at once. This starts new blocks.
    fn run(&self, f: &mut Builder, at: Var<P>) {
        let (long, step, found) = (f.label(), f.label(), f.label());
        let places: Var<X> = f.uninitialized();
        let hits = self.hits(f, at, 0);
        let bits = nibbles(f, hits);
        f.set(places, bits);
        f.branch_not_zero(places, found);

        // The end is at most as far behind as the slack after it, because the search started before it.
        let after = f.add_p_imm(at, 16);
        f.set(at, after);
        f.place(long);
        self.stop_at_end(f, at);
        let hits: Vec<Val<B16>> = [0, 16, 32, 48].into_iter().map(|offset| self.hits(f, at, offset)).collect();
        let any = hits.into_iter().reduce(|a, b| f.orr(a, b)).unwrap();
        let any = nibbles(f, any);
        f.branch_not_zero(any, step);
        let after = f.add_p_imm(at, 64);
        f.set(at, after);
        f.jump(long);

        // It's one of the next 64 bytes.
        f.place(step);
        let hits = self.hits(f, at, 0);
        let bits = nibbles(f, hits);
        f.set(places, bits);
        f.branch_not_zero(places, found);
        let after = f.add_p_imm(at, 16);
        f.set(at, after);
        f.jump(step);

        f.place(found);
        let first = f.trailing_zeros_x(places);
        let first = f.lsr_x(first, 2);
        let place = f.add_p(at, first);
        f.set(at, place);
        self.stop_at_end(f, at);
    }

    fn stop_at_end(&self, f: &mut Builder, at: Var<P>) {
        let left = f.distance(self.end, at);
        f.branch_x_imm(left, Cond::Le, 0, self.none);
    }

    fn hits(&self, f: &mut Builder, at: Var<P>, offset: usize) -> Val<B16> {
        let bytes = f.ldr_q(at, offset).cast();
        let hits: Vec<Val<B16>> = self.wanted.iter().map(|wanted| f.cmeq_16b(bytes, *wanted)).collect();
        hits.into_iter().reduce(|a, b| f.orr(a, b)).unwrap()
    }
}

/// Four bits for each byte of a comparison.
fn nibbles(f: &mut Builder, mask: Val<B16>) -> Val<X> {
    let bits = f.shrn_8b(mask.cast(), 4);
    f.fmov_x_d(bits)
}
