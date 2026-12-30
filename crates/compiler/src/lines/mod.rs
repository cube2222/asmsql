//! Generates the kernels that turn the fields of JSON and CSV files into values, one for each type. They get the places
//! where a field starts in many lines, and find its end themselves.
//!
//! They only know the usual ways to write a value. Rows with anything else, which includes nulls, go into a list, and
//! whoever calls them has to look at these again, with [`parse`] for example. That's rare in most files, and keeps the
//! kernels short and free of branches.
//!
//! `json.rs` and `csv.rs` have what only one of the two formats needs.

pub mod csv;
pub(crate) mod dates;
pub mod json;
mod nulls;
pub(crate) mod numbers;
pub(crate) mod parse;

pub use nulls::NullsFn;
pub use parse::{Guess, has_zone, parse};
pub(crate) use parse::{moment, whole_number};

use crate::{
    Bytes, TEXT_SLACK, Type, Zone,
    text::{constants, text_at},
};
use backend::{B16, BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::{mem::offset_of, ops::Range};

/// What a kernel makes of a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Converter {
    /// A whole number with 64 bits.
    Integer,
    /// The same without a sign. Those from 2^63 on are unusual.
    Unsigned,
    /// The closest float with 64 bits.
    Float,
    Boolean,
    Date,
    /// In microseconds.
    Timestamp,
    /// In nanoseconds. What's too far away for that is unusual.
    TimestampNs,
    /// The same as moments in UTC. Without a `Z`, it's local time in this zone.
    TimestampTz(Zone),
    TimestampTzNs(Zone),
    Time,
    TimeNs,
    /// A string in JSON, without its quotes. Anything that isn't a string is unusual, and so are escaped characters.
    JsonText,
    /// The same if [`Fields::string_ends`] is known.
    JsonLongText,
    /// Any value in JSON as it is in the file. Only null is unusual, or if there's no value.
    JsonRaw,
    /// Any field in a CSV file, whose end is marked. If it's in quotes, they aren't part of the value. Empty ones are unusual, and
    /// so are those with quotes inside of quotes.
    CsvText { quote: Option<u8> },
}

/// Some lines, and where one of their fields is.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Fields {
    /// The first line. The last one ends with a line break, and it must be possible to read [`LINES_SLACK`] bytes after that.
    /// Nothing else is certain about what's in there.
    pub start: *const u8,
    /// Where the field starts in each row, as a distance from `start`. It has to be in one of the lines.
    pub places: *const u32,
    /// What can come after a value, see [`ends`].
    pub ends: *const [u8; 256],
    /// Marks for the ends of values, and for quotes, see [`csv::Marked`]. Only for text in CSV files.
    pub separators: *const u64,
    pub quotes: *const u64,
    /// Where strings end, which is before their last quote, as distances from `start`. Can also be 0 if that isn't known, or 1 if
    /// there are escaped characters. Only for long strings in JSON.
    pub string_ends: *const u32,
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

/// Says for each byte what it ends, given those that end a value without quotes, and whether values can be in double quotes. If
/// something else comes after a value, it's unusual. So are values in other quotes.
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
            Type::UInt64 => Some(Converter::Unsigned),
            Type::Float64 => Some(Converter::Float),
            Type::Boolean => Some(Converter::Boolean),
            Type::Date => Some(Converter::Date),
            Type::Timestamp => Some(Converter::Timestamp),
            Type::TimestampNs => Some(Converter::TimestampNs),
            Type::Time => Some(Converter::Time),
            Type::TimeNs => Some(Converter::TimeNs),
            Type::TimestampTz(zone) => Some(Converter::TimestampTz(zone)),
            Type::TimestampTzNs(zone) => Some(Converter::TimestampTzNs(zone)),
            _ => None,
        }
    }

    pub fn ty(self) -> Type {
        match self {
            Converter::Integer => Type::Int64,
            Converter::Unsigned => Type::UInt64,
            Converter::Float => Type::Float64,
            Converter::Boolean => Type::Boolean,
            Converter::Date => Type::Date,
            Converter::Timestamp => Type::Timestamp,
            Converter::TimestampNs => Type::TimestampNs,
            Converter::Time => Type::Time,
            Converter::TimeNs => Type::TimeNs,
            Converter::TimestampTz(zone) => Type::TimestampTz(zone),
            Converter::TimestampTzNs(zone) => Type::TimestampTzNs(zone),
            Converter::JsonText | Converter::JsonLongText | Converter::JsonRaw | Converter::CsvText { .. } => Type::Text,
        }
    }

    pub fn generate(self) -> Function {
        match self {
            Converter::Integer | Converter::Unsigned => numbers::integers::<InLines>(self.ty()),
            Converter::Float => numbers::floats::<InLines>(Type::Float64),
            Converter::Boolean => booleans(),
            Converter::Date => dates::dates(),
            Converter::Time | Converter::TimeNs => dates::times(self.ty()),
            Converter::Timestamp | Converter::TimestampNs | Converter::TimestampTz(_) | Converter::TimestampTzNs(_) => dates::timestamps(self.ty()),
            Converter::JsonText => json::texts(false),
            Converter::JsonLongText => json::texts(true),
            Converter::JsonRaw => json::raw_values(),
            Converter::CsvText { quote } => csv::texts(quote),
        }
    }

    /// The memory that the kernels read apart from what they get as arguments, and from the [tables of zones](crate::memory_of).
    pub fn memory() -> Vec<Range<usize>> {
        [&numbers::memory()[..], &[dates::memory(), constants()]].concat()
    }
}

/// What a kernel for numbers and dates gets its values from. It goes from one value to the next one.
pub(crate) trait Source {
    fn f(&mut self) -> &mut Builder;

    /// Four bits for each of 16 characters that isn't a digit. They come from `offset` bytes after `at`, and [`digits`] made this of them.
    fn others(&mut self, digits: Val<B16>, at: Val<P>, offset: usize) -> Val<X>;

    /// Whether the value can end before this byte, as 0 or 1.
    fn ends_at(&mut self, at: Val<P>) -> Val<X>;

    /// Writes a number, and continues with the next value. If it isn't usual, others have to look at it again. After the last one, the
    /// function returns. Whatever comes after that has to be jumped to.
    fn finish(&mut self, value: Val<X>, is_usual: Val<X>, ty: Type);
}

/// A kernel that does nothing else.
pub(crate) trait OfValues: Source + Sized {
    /// Starts with the next value, and returns where it is. This also starts a new block.
    fn new() -> (Self, Val<P>);

    fn into_function(self) -> Function;
}

/// Four bits for each character that isn't a digit, given 16 of them without the `0` of ASCII.
pub(crate) fn no_digits(f: &mut Builder, digits: Val<B16>) -> Val<X> {
    let nines = f.constant::<B16>([9; 16]);
    let others = f.cmhi_16b(digits, nines);
    nibbles(f, others)
}

/// The same if the text ends at `end`, and `digits` are from `offset` bytes after `at`. Whatever comes after the end isn't part of it.
pub(crate) fn others_before(f: &mut Builder, digits: Val<B16>, end: Var<P>, at: Val<P>, offset: usize) -> Val<X> {
    let others = no_digits(f, digits);
    let left = f.distance(end, at);
    let left = if offset > 0 { f.sub_x_imm(left, offset) } else { left };
    let nibbles = f.lsl_x(left, 2);
    let (all, none) = (f.constant::<X>(u64::MAX), f.constant::<X>(0));
    let after = f.lsl_x_by(all, nibbles);
    let sixteen = f.constant::<X>(16);
    let after = f.select_x(left, Cond::Below, sixteen, after, none);
    f.orr_x(others, after)
}

/// The fields of a column, which can be in quotes.
struct InLines {
    rows: Rows,
    /// Whether this one is, as 0 or 1.
    quoted: Var<X>,
}

impl OfValues for InLines {
    fn new() -> (InLines, Val<P>) {
        let (mut rows, at) = Rows::new();
        let (at, quoted) = skip_quote(&mut rows.f, at);
        (InLines { rows, quoted }, at)
    }

    fn into_function(self) -> Function {
        self.rows.f.finish()
    }
}

impl Source for InLines {
    fn f(&mut self) -> &mut Builder {
        &mut self.rows.f
    }

    fn others(&mut self, digits: Val<B16>, _: Val<P>, _: usize) -> Val<X> {
        no_digits(&mut self.rows.f, digits)
    }

    fn ends_at(&mut self, at: Val<P>) -> Val<X> {
        let Rows { f, ends, .. } = &mut self.rows;
        let after = f.ldrb(at, 0);
        let ends = f.ldrb_at(*ends, after);
        // First the bit for plain values, and then the one for those in quotes.
        let ends = f.lsr_x_by(ends, self.quoted);
        f.and_x_imm(ends, Mask(BitRange { start: 0, len: 1 }))
    }

    fn finish(&mut self, value: Val<X>, is_usual: Val<X>, ty: Type) {
        let Rows { f, out, unusual, unusual_count, row, .. } = &mut self.rows;
        let width = ty.stored().width();
        if width == 4 { f.str_w(value, *out, 0) } else { f.str_x(value, *out, 0) }
        f.str_w_at(*row, *unusual, *unusual_count);
        let more = f.add_x_imm(*unusual_count, 1);
        let more = f.sub_x(more, is_usual);
        f.set(*unusual_count, more);
        self.rows.advance(width);
    }
}

/// A kernel that goes from row to row.
struct Rows {
    f: Builder,
    fields: Var<P>,
    /// See [`Fields`].
    start: Var<P>,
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
        let offsets = [offset_of!(Fields, start), offset_of!(Fields, places), offset_of!(Fields, ends), offset_of!(Fields, unusual)];
        let [start, places, ends, unusual] = offsets.map(|offset| {
            let pointer = f.ldr_p(fields, offset);
            f.variable(pointer)
        });
        let zero = f.mov_x_imm(0);
        let (unusual_count, row) = (f.variable(zero), f.variable(zero));
        let next = f.place_here();
        let place = f.ldr_w_at(places, row);
        let at = f.add_p(start, place);
        (Rows { f, fields, start, ends, unusual, unusual_count, row, count, out, next }, at)
    }

    /// Writes a string, and continues with the next row. After the last one, the function returns. Jumping to `unusual` skips the row instead.
    fn finish_text(mut self, text: Range<Var<P>>, unusual: Label) -> Function {
        let f = &mut self.f;
        let len = f.distance(text.end, text.start);
        let [first, rest] = text_at(f, len, text.start.fixed());
        f.stp_x(first, rest, self.out, 0);
        let next = f.place_here();
        self.advance(size_of::<Bytes>());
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
    let (mut source, at) = InLines::new();
    let f = source.f();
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
    let ends = source.ends_at(end);
    let is_usual = source.f().and_x(ends, is_word);
    source.finish(is_true, is_usual, Type::Boolean);
    source.into_function()
}

/// Four bits for each byte of a comparison.
pub(crate) fn nibbles(f: &mut Builder, mask: Val<B16>) -> Val<X> {
    let bits = f.shrn_8b(mask.cast(), 4);
    f.fmov_x_d(bits)
}
