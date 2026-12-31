//! Strings, and functions of them. While a column is read, a kernel calculates a function for many strings at once.

pub mod blobs;
mod calculated_like;
mod capitalize;
mod case;
mod csv;
mod digest;
mod distance;
mod encode;
mod divisor;
mod find;
mod groups;
pub mod intervals;
pub mod json;
mod like;
mod md5;
pub mod list;
pub mod moments;
mod new;
mod number_format;
mod numbers;
mod order;
mod pad;
pub(crate) mod parse;
mod path;
mod quote;
mod read_intervals;
mod regex;
mod reverse;
mod row;
mod search;
mod sha1;
mod sha256;
mod sha512;
mod substring;
mod translate;
mod trim;
pub mod uuid;

use crate::{Bounds, Bytes, ColumnType, IntervalKind, SHORT_TEXT, TEXT_SLACK, TextRange, Type, hash, large, lines::Converter, memory_of};
use backend::{B16, BitRange, Builder, Cond, D2, Function, Mask, P, Val, Var, X};
pub use calculated_like::{CalculatedLike, MOST_PIECES, Wildcards};
pub use case::Case;
pub use csv::CsvField;
pub use json::{JsonFunction, JsonRecord};
pub use find::Replace;
use intervals::IntervalPart;
pub use list::ListFunction;
pub use moments::MomentFormat;
pub use number_format::NumberFormat;
pub use numbers::{TextForms, TextNumbers, start_of};
pub use groups::{TextGroupState, TextGroups, TextGroupsFn, text_of};
pub use like::{Pattern, has_cases};
pub use order::{CompareFn, TextList, compare_columns, compare_with};
pub use pad::{LONGEST_REPEATED, MOST_PADDED, Pad};
pub use parse::{description as cannot_convert, error as unreadable, error_at, error_bytes, no_result, not_converted, parse as parse_text, shown};
pub use regex::{CalculatedRegex, Interpreter, MISSING, NO_MATCH, Regex, RegexBuffers, SEPARATOR, WorkSize};
pub use row::{Nulls, RowFn, RowFunction, run_rows};
pub use substring::Substring;
pub use translate::Translate;
pub use trim::Trim;
use find::{Needle, PartNumber};
use like::is_continuation;
pub use digest::DigestKind;
pub use encode::Encoding;
use new::NEW_TEXT_SLACK;
use std::{array::from_fn, fmt, mem::offset_of, ops::Range, sync::Arc};

/// A string in a query. Generated code has the address of its bytes, which never move, and can also read what's after them.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ConstantText {
    padded: Arc<[u8]>,
}

impl ConstantText {
    pub fn new(text: &[u8]) -> ConstantText {
        ConstantText { padded: [text, &[0; TEXT_SLACK]].concat().into() }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.padded[..self.padded.len() - TEXT_SLACK]
    }

    pub fn text(&self) -> Bytes {
        Bytes::new(self.bytes())
    }

    /// Everything that can be read.
    pub fn memory(&self) -> Range<usize> {
        let range = self.padded.as_ptr_range();
        range.start as usize..range.end as usize
    }
}

impl fmt::Debug for ConstantText {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self.bytes()))
    }
}

/// Something about a single string: a number, or another string.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum TextFunction {
    /// Whether it's the same string.
    Equals(Arc<[u8]>),
    /// Whether it's in this range, which has at least one end.
    Within(TextRange),
    /// Whether it's one of these.
    In(Arc<TextList>),
    /// Whether it matches the pattern.
    Like(Arc<Pattern>),
    /// In bytes.
    Length,
    /// The number of characters in UTF-8, going by their first bytes.
    Characters,
    /// The number of the first character in Unicode, or 0 if there's none.
    CodePoint,
    /// Any number, but always the same one for the same string.
    Hash,
    /// The same with 64 bits.
    LongHash,
    /// This many bits of the first 8 bytes, with zeros after the end, as a number that has the same order.
    Prefix(u32),
    /// A number with the same order, given some other strings.
    Number(Arc<TextNumbers>),
    /// A part of it, which is a string again.
    Substring(Substring),
    /// The same without some characters at its ends.
    Trim(Trim),
    /// What's between two delimiters, by its number. That's counted from 1, or from the end if it's negative, but isn't 0.
    Split { delimiter: ConstantText, number: i64 },
    /// The number of the character where this first comes, counted from 1, or 0 if it's nowhere.
    Position(ConstantText),
    /// The same string with another case.
    Case(Case),
    /// Only the first letters of words are in uppercase.
    Capitalize,
    Replace(Replace),
    /// With quotes where a printed list needs them, see [`quote`].
    Quote,
    /// As a string in JSON, with its quotes.
    JsonString,
    /// As a field of a CSV file.
    Csv(CsvField),
    /// As a part of a [path](path), with escapes.
    PathPart,
    /// An interval with [all of its parts](intervals), as it's printed.
    IntervalText { is_large: bool },
    /// The last character comes first.
    Reverse,
    /// A number, which has the right digits after the point already, in a format of `to_char`.
    FormatNumber(Arc<NumberFormat>),
    /// Such as `md5`, as hexadecimal digits.
    Digest(DigestKind),
    /// The bytes as characters, such as in base64. Or what these stand for, if it [is right](TextFunction::IsEncoded).
    Encode(Encoding),
    Decode(Encoding),
    IsEncoded(Encoding),
    /// The [bytes](blobs) that a text stands for. If it doesn't stand for any, that's nothing, and [`Parse`](Self::Parse) says so.
    ReadBytes,
    /// Whether it's valid UTF-8.
    IsUtf8,
    /// With other characters in place of some of them.
    Translate(Translate),
    Pad(Pad),
    /// Several times the same, but at most [`LONGEST_REPEATED`] bytes.
    Repeat(u32),
    /// Whether it matches a regular expression, or a string that's made from the matches.
    Regex(Arc<Regex>),
    /// The months or days of a stored interval, see [`intervals`].
    IntervalPart { part: IntervalPart, is_large: bool },
    /// What [large ones](IntervalKind::Large) are compared by.
    IntervalLength,
    /// The value that it stands for. This gives two numbers, like a string: the second one isn't 0 if it doesn't stand for one. If
    /// `explains`, that's the address of an error. See [`Expr::parsed`](crate::Expr::parsed).
    Parse { ty: Type, explains: bool },
    /// The same for a decimal with [128 bits](crate::large), which is an empty text if there's none.
    LargeDecimal { digits: u8, scale: u8 },
    /// The [stored](intervals) interval that it stands for. If there's none, the result is an [error](error_at) that's longer than any interval, or an empty text without `explains`.
    ReadInterval { explains: bool, can_be_cut: bool },
    /// The same for a date or a timestamp in a format.
    ParseMoment { format: Arc<MomentFormat>, explains: bool },
    /// A value in JSON. If there's none, the second number of the result is [`json::MISSING`]. See [`Expr::json`](crate::Expr::json).
    Json(JsonFunction),
    /// Whether a value is anywhere in JSON.
    JsonContains(Arc<json::Contains>),
    /// Several of these at once. The result is a string with all of their results.
    JsonRecord(JsonRecord),
    /// The one with this number.
    JsonEntry(usize),
    /// The string is a list.
    List(ListFunction),
}

/// Takes strings, how many there are, and where to write the results. It must be possible to read [`TEXT_SLACK`] bytes after the
/// last [`Bytes`]. Returns how many strings are left, which is more than 0 if it can't do the next one. See [`run_text`].
///
/// The last one is only for functions that [need it](TextFunction::needs_work). The memory has to be as large as
/// [`TextFunction::work_size`] says. New strings are somewhere in it, and this moves on to where more of them can go.
pub type TextFn = unsafe extern "C" fn(*const Bytes, usize, *mut u8, *mut TextWork) -> usize;

/// Calculates a function for some strings. `other` returns the kernel for those that the first one can't do, if there is one.
///
/// # Safety
/// See [`TextFn`].
pub unsafe fn run_text(function: &TextFunction, kernel: TextFn, other: impl Fn() -> TextFn, texts: &[Bytes], results: *mut u8, work: &mut TextWork) {
    let width = function.stored().width();
    let run = |start: usize, work: &mut TextWork| unsafe { kernel(texts[start..].as_ptr(), texts.len() - start, results.add(start * width), work) };
    let mut left = run(0, work);
    // If one of them comes after the other, the first kernel would only try each one for nothing.
    let mut most = 1;
    while left > 0 {
        let now = most.min(left);
        let start = texts.len() - left;
        let (some, to) = (&texts[start..start + now], results.wrapping_add(start * width));
        match function {
            TextFunction::Parse { ty, explains } => parse::parse_unusual(some, *ty, *explains, to, work),
            TextFunction::ParseMoment { format, explains } => moments::read_unusual(format, some, *explains, to, work),
            TextFunction::LargeDecimal { digits, scale } => unsafe { large::parse::parse_unusual(some, *digits, *scale, to.cast(), work) },
            TextFunction::ReadBytes => blobs::read_unusual(some, to.cast(), work),
            TextFunction::ReadInterval { explains, can_be_cut } => read_intervals::read_unusual(some, *explains, *can_be_cut, to.cast(), work),
            TextFunction::Json(function) => json::find_unusual(std::slice::from_ref(function), some, to, work),
            TextFunction::JsonContains(contains) => some.iter().enumerate().for_each(|(i, text)| unsafe { to.cast::<i32>().add(i).write_unaligned(contains.apply(text.bytes()) as i32) }),
            TextFunction::JsonRecord(record) => json::find_unusual(&record.functions, some, to, work),
            _ => _ = unsafe { other()(some.as_ptr(), now, to, work) },
        }
        let before = left - now;
        left = if before > 0 { run(texts.len() - before, work) } else { 0 };
        most = if left == before { most * 2 } else { 1 };
    }
}

/// Memory that some functions of text work with.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TextWork {
    /// Where new strings go.
    pub strings: *mut u8,
    /// For regular expressions: what else can be tried, and what has failed before.
    pub stack: *mut u8,
    pub bitmap: *mut u8,
}

/// Without the sign, the order of numbers is the one of their bits.
const SIGN: u64 = 1 << 63;

/// What a value is, for whoever wants to keep it for longer than what it's made of. Everything but a single number is stored like a text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Contents {
    Number,
    /// A text, a list, JSON, or anything else that's stored like them. If a value in JSON isn't there, the second number says so instead of having an address.
    Text,
    /// A number, and next to it one that says whether it's there.
    TwoNumbers,
    /// The same, but the second one can also be the address of an [error](error_at).
    NumberOrError,
}

impl TextFunction {
    /// Whether it matches a pattern.
    pub fn like(pattern: Pattern) -> TextFunction {
        match pattern.only() {
            Some(text) => TextFunction::Equals(text.into()),
            None => TextFunction::Like(Arc::new(pattern)),
        }
    }

    pub fn ty(&self) -> Type {
        match self {
            TextFunction::List(function) => function.ty(),
            TextFunction::Equals(_) | TextFunction::Within(_) | TextFunction::In(_) | TextFunction::Like(_) | TextFunction::JsonContains(_) | TextFunction::IsEncoded(_) | TextFunction::IsUtf8 => Type::Boolean,
            TextFunction::Hash | TextFunction::CodePoint => Type::Int32,
            TextFunction::Length | TextFunction::Characters | TextFunction::Prefix(_) | TextFunction::Number(_) | TextFunction::Position(_) | TextFunction::LongHash | TextFunction::IntervalPart { .. } => Type::Int64,
            TextFunction::Substring(_) | TextFunction::Trim(_) | TextFunction::Split { .. } | TextFunction::IntervalLength => Type::Text,
            TextFunction::JsonRecord(_) | TextFunction::JsonEntry(_) => Type::Text,
            TextFunction::LargeDecimal { digits, scale } => Type::LargeDecimal { digits: *digits, scale: *scale },
            TextFunction::ReadInterval { .. } => Type::Interval(IntervalKind::Parts),
            TextFunction::ReadBytes => Type::Blob,
            _ if self.makes_text() => Type::Text,
            TextFunction::Regex(regex) => regex.ty(),
            TextFunction::Parse { ty, .. } => *ty,
            TextFunction::ParseMoment { format, .. } => format.ty,
            TextFunction::Json(function) => function.ty(),
            _ => unreachable!("these make text"),
        }
    }

    /// Whether it writes new strings, one at a time.
    fn makes_text(&self) -> bool {
        if let TextFunction::List(function) = self {
            return function.makes_text();
        }
        matches!(self, TextFunction::Case(_) | TextFunction::Capitalize | TextFunction::Replace(_) | TextFunction::Quote | TextFunction::Csv(_) | TextFunction::PathPart | TextFunction::IntervalText { .. } | TextFunction::JsonString | TextFunction::Reverse | TextFunction::FormatNumber(_) | TextFunction::Digest(_) | TextFunction::Encode(_) | TextFunction::Decode(_) | TextFunction::Translate(_) | TextFunction::Pad(_) | TextFunction::Repeat(_) | TextFunction::LargeDecimal { .. } | TextFunction::ReadInterval { .. } | TextFunction::ReadBytes)
    }

    /// How the results are stored.
    pub fn stored(&self) -> ColumnType {
        match self.ty() {
            _ if self.has_second_number() => ColumnType::Text,
            ty if ty.is_text() => ColumnType::Text,
            _ if self.bounds().is_narrow() => ColumnType::Int32,
            _ => ColumnType::Int64,
        }
    }

    pub fn bounds(&self) -> Bounds {
        match self {
            TextFunction::Like(pattern) if pattern.matches_all() => Bounds::constant(1),
            TextFunction::Equals(_) | TextFunction::Within(_) | TextFunction::In(_) | TextFunction::Like(_) | TextFunction::IsEncoded(_) | TextFunction::IsUtf8 => Type::Boolean.limits(),
            TextFunction::Length | TextFunction::Characters | TextFunction::Position(_) => Bounds::new(0, i32::MAX as i64),
            TextFunction::CodePoint => Bounds::new(0, 0x1f_ffff),
            TextFunction::Prefix(64) => Bounds::ANY,
            TextFunction::IntervalPart { part: IntervalPart::Months | IntervalPart::Days, .. } => Type::Int32.limits(),
            TextFunction::Prefix(bits) => Bounds::new(0, i64::MAX >> (63 - bits)),
            TextFunction::Number(numbers) => numbers.bounds(),
            TextFunction::List(function) => function.bounds(),
            // Unlike in a cast, there's always a day in a format.
            TextFunction::ParseMoment { format, .. } => format.ty.limits(),
            _ => self.ty().values(),
        }
    }

    /// A simple version, for tests and constants. Only for functions whose result is a number.
    pub fn apply(&self, text: &[u8]) -> i64 {
        // Little-endian.
        let word = |from: usize| from_fn(|i| text.get(from + i).copied().unwrap_or(0));
        match self {
            TextFunction::Equals(other) => (**other == *text) as i64,
            TextFunction::Within(range) => range.contains(text) as i64,
            TextFunction::In(list) => list.contains(text) as i64,
            TextFunction::Like(pattern) => pattern.matches(text) as i64,
            TextFunction::IsEncoded(encoding) => encoding.simple_is_encoded(text) as i64,
            TextFunction::IsUtf8 => str::from_utf8(text).is_ok() as i64,
            TextFunction::JsonContains(contains) => contains.apply(text) as i64,
            TextFunction::Length => text.len() as i64,
            TextFunction::Characters => text.iter().filter(|byte| !is_continuation(**byte)).count() as i64,
            TextFunction::CodePoint => String::from_utf8_lossy(text).chars().next().map_or(0, |char| char as i64),
            TextFunction::Hash => hash::of_text(text) as i64,
            TextFunction::LongHash => hash::long_of_text(text),
            TextFunction::Position(needle) => find::simple_position(needle.bytes(), text) as i64,
            TextFunction::Prefix(64) => (u64::from_be_bytes(word(0)) ^ SIGN) as i64,
            TextFunction::Prefix(bits) => (u64::from_be_bytes(word(0)) >> (64 - bits)) as i64,
            TextFunction::Number(numbers) => numbers.of(text),
            TextFunction::Regex(regex) => regex.apply(text),
            TextFunction::IntervalPart { part, .. } => intervals::simple_part(*part, text),
            TextFunction::List(function) => function.apply(text),
            TextFunction::Parse { ty, .. } => parse_text(text, *ty).unwrap_or(0),
            TextFunction::ParseMoment { format, .. } => format.read(text).unwrap_or(0),
            _ => unreachable!("the result is a string"),
        }
    }

    /// The same for the others.
    pub fn apply_text(&self, text: &[u8]) -> Vec<u8> {
        match self {
            TextFunction::Substring(substring) => substring.apply(text).to_vec(),
            TextFunction::Trim(trim) => trim.apply(text).to_vec(),
            TextFunction::Split { delimiter, number } => find::simple_split(delimiter.bytes(), text, *number).to_vec(),
            TextFunction::Case(case) => case.apply(text),
            TextFunction::Capitalize => capitalize::simple(text),
            TextFunction::Replace(replace) => replace.apply(text),
            TextFunction::Quote => quote::simple(text),
            TextFunction::JsonString => json::string::simple(text),
            TextFunction::Csv(field) => field.apply(text),
            TextFunction::PathPart => path::simple(text),
            TextFunction::IntervalText { .. } => intervals::simple_text(text),
            TextFunction::IntervalLength => intervals::simple_length(text),
            TextFunction::Reverse => reverse::simple(text),
            TextFunction::FormatNumber(format) => format.apply(text),
            TextFunction::Digest(kind) => kind.simple(text),
            TextFunction::Encode(encoding) => encoding.simple_encode(text),
            TextFunction::Decode(encoding) => encoding.simple_decode(text),
            TextFunction::Translate(translate) => translate.apply(text),
            TextFunction::Pad(pad) => pad.apply(text),
            TextFunction::Repeat(count) => pad::simple_repeat(text, *count as i64),
            TextFunction::Regex(regex) => regex.apply_text(text),
            TextFunction::List(function) => function.apply_text(text),
            TextFunction::LargeDecimal { digits, scale } => large::parse::parsed(text, *digits, *scale).map_or(vec![], large::to_bytes),
            TextFunction::ReadBytes => blobs::read(text).unwrap_or_default(),
            TextFunction::ReadInterval { explains, can_be_cut } => read_intervals::simple(text, *explains, *can_be_cut),
            // It stays as it is, and the second number says whether it's valid.
            TextFunction::Parse { ty: Type::Json, .. } => text.to_vec(),
            TextFunction::Json(_) => unreachable!("there may be no result"),
            _ => unreachable!("the result is a number"),
        }
    }

    /// Whether there's a second number that matters, although the result isn't text: the address of an error, or whether there's a value.
    pub fn has_second_number(&self) -> bool {
        self.is_list_that_can_fail() || matches!(self, TextFunction::Parse { .. } | TextFunction::ParseMoment { .. } | TextFunction::Json(_))
    }

    fn is_list_that_can_fail(&self) -> bool {
        matches!(self, TextFunction::List(function) if function.can_fail())
    }

    /// Whether the second number of a result can be the address of an [error](error_at).
    pub fn has_errors(&self) -> bool {
        self.is_list_that_can_fail() || matches!(self, TextFunction::Parse { explains: true, .. } | TextFunction::ParseMoment { explains: true, .. } | TextFunction::Json(JsonFunction { form: json::Form::Cast(_) | json::Form::Is(_), .. }))
    }

    /// What the result is. Several functions at once have no single one.
    pub fn contents(&self) -> Contents {
        match self {
            TextFunction::JsonRecord(_) | TextFunction::JsonEntry(_) => unreachable!("only the single values are used"),
            TextFunction::Json(function) if function.ty().is_text() => Contents::Text,
            _ if self.has_errors() => Contents::NumberOrError,
            _ if self.has_second_number() => Contents::TwoNumbers,
            _ if self.stored() == ColumnType::Text => Contents::Text,
            _ => Contents::Number,
        }
    }

    /// The kernel for strings that [the first one](Self::generate) can't do, if there are such.
    pub fn generate_other(&self) -> Option<Function> {
        if let TextFunction::Regex(regex) = self { regex.generate_other() } else { None }
    }

    /// The kernel that calculates it for many strings.
    pub fn generate(&self) -> Function {
        match self {
            TextFunction::Hash => return hash::of_texts(),
            TextFunction::Regex(regex) => return regex.generate(),
            TextFunction::Case(case) => return case::kernel(*case),
            TextFunction::Parse { ty, .. } => return parse::kernel(*ty),
            TextFunction::ParseMoment { format, .. } => return format.kernel(),
            TextFunction::LargeDecimal { digits, scale } => return large::parse::kernel(*digits, *scale),
            TextFunction::ReadInterval { explains, .. } => return read_intervals::kernel(*explains),
            TextFunction::ReadBytes => return blobs::kernel(true),
            TextFunction::Json(function) => return json::find_kernel(std::slice::from_ref(function), false),
            TextFunction::JsonContains(contains) => return contains.kernel(),
            TextFunction::JsonRecord(record) => return json::find_kernel(&record.functions, false),
            _ => {}
        }
        let mut f = Builder::new();
        let (input, left, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
        let strings = self.makes_text().then(|| {
            let work = f.parameter::<P>();
            let strings = f.ldr_p(work, offset_of!(TextWork, strings));
            f.variable(strings)
        });
        let done = f.label();
        f.branch_zero(left, done);
        let start = f.place_here();
        let (first, rest) = f.ldp_x(input, 0);
        let (first, rest) = (f.variable(first), f.variable(rest));
        let text = TextVars { first, rest, place: input };
        if let Some(strings) = strings {
            let [first, rest] = self.emit_new(&mut f, text, strings);
            f.stp_x(first, rest, out, 0);
        } else if self.stored() == ColumnType::Text {
            let [first, rest] = self.emit_text(&mut f, text);
            f.stp_x(first, rest, out, 0);
        } else {
            let result = self.emit(&mut f, text);
            if self.stored() == ColumnType::Int32 { f.str_w(result, out, 0) } else { f.str_x(result, out, 0) }
        }
        for (pointer, by) in [(input, size_of::<Bytes>()), (out, self.stored().width())] {
            let next = f.add_p_imm(pointer, by);
            f.set(pointer, next);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, start);
        f.place(done);
        let ok = f.mov_x_imm(0);
        f.ret(ok);
        f.finish()
    }

    /// If it only looks for values in JSON, what it does for each text. Then it can also run [right in a file](extension::Unread).
    pub fn in_json(&self) -> Option<&[JsonFunction]> {
        match self {
            TextFunction::Json(function) => Some(std::slice::from_ref(function)),
            TextFunction::JsonRecord(record) => Some(&record.functions),
            _ => None,
        }
    }

    /// Whether its kernel gets a [`TextWork`].
    pub fn needs_work(&self) -> bool {
        self.makes_text() || self.has_second_number() || matches!(self, TextFunction::Regex(_) | TextFunction::JsonRecord(_))
    }

    /// How much memory that needs for strings with these lengths.
    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        match self {
            TextFunction::Regex(regex) => regex.work_size(lens),
            TextFunction::Case(case) => case.work_size(lens),
            // As for the others.
            TextFunction::Capitalize => Case::Upper.work_size(lens),
            TextFunction::Replace(replace) => WorkSize { strings: lens.map(|len| replace.longest(len)).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() },
            TextFunction::Quote | TextFunction::Csv(_) => WorkSize { strings: lens.map(quote::longest).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() },
            TextFunction::IntervalText { .. } => intervals::text_size(lens.count()),
            TextFunction::PathPart => WorkSize { strings: lens.map(path::longest).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() },
            TextFunction::JsonString => WorkSize { strings: lens.map(json::string::longest).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() },
            TextFunction::Reverse => reverse::work_size(lens),
            TextFunction::FormatNumber(format) => format.work_size(lens.count()),
            TextFunction::Digest(kind) => kind.work_size(lens.count()),
            TextFunction::Encode(encoding) => encoding.encoded_size(lens),
            TextFunction::Decode(encoding) => encoding.decoded_size(lens),
            TextFunction::Translate(translate) => translate.work_size(lens),
            TextFunction::Pad(pad) => pad.work_size(lens),
            TextFunction::Repeat(count) => WorkSize { strings: lens.map(|len| pad::repeated(len, *count as i64)).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() },
            TextFunction::Parse { explains, ty } => parse::work_size(lens, *explains, parse::around(*ty)),
            TextFunction::ReadBytes => WorkSize { strings: lens.sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() },
            TextFunction::ParseMoment { format, explains } => parse::work_size(lens, *explains, format.around()),
            TextFunction::LargeDecimal { .. } => WorkSize { strings: lens.count() * large::LONGEST + NEW_TEXT_SLACK, ..WorkSize::default() },
            TextFunction::ReadInterval { .. } => read_intervals::work_size(lens),
            TextFunction::Json(function) => function.work_size(lens),
            TextFunction::JsonRecord(record) => record.work_size(lens),
            TextFunction::List(function) => function.work_size(lens),
            _ => WorkSize::default(),
        }
    }

    /// Emits the calculation for a single string, unless it's one that has a kernel of its own. This can start new blocks. The constants in the function have to
    /// exist for as long as the code does.
    pub fn emit(&self, f: &mut Builder, text: TextVars) -> Val<X> {
        let TextVars { first, rest, .. } = text;
        match self {
            TextFunction::Equals(text) => equals(f, first, rest, text),
            TextFunction::Within(range) => order::emit_range(range, f, text),
            TextFunction::In(list) => list.emit(f, text),
            TextFunction::Like(pattern) => search::matches(f, text, pattern),
            TextFunction::IsEncoded(encoding) => encoding.is_encoded(f, text),
            TextFunction::IsUtf8 => blobs::is_utf8(f, text),
            TextFunction::Length => length(f, first),
            TextFunction::Characters => characters(f, first, rest),
            TextFunction::CodePoint => code_point(f, text),
            TextFunction::Hash => hash::emit_text(f, first, rest),
            TextFunction::LongHash => hash::emit_long_text(f, first, rest),
            TextFunction::Prefix(bits) => prefix(f, first, rest, *bits),
            TextFunction::Number(numbers) => numbers.emit(f, text),
            TextFunction::IntervalPart { part, is_large } => intervals::part(f, *part, *is_large, text),
            TextFunction::Position(needle) => find::position(f, &Needle::Constant(needle.clone()), text),
            TextFunction::List(function) => function.emit(f, text),
            _ => unreachable!("the result is a string, or it has a kernel of its own"),
        }
    }

    /// The same if the result is a string.
    pub fn emit_text(&self, f: &mut Builder, text: TextVars) -> [Val<X>; 2] {
        match self {
            TextFunction::Substring(substring) => substring.emit(f, text),
            TextFunction::Trim(trim) => trim.emit(f, text),
            TextFunction::Split { delimiter, number } => find::split(f, &Needle::Constant(delimiter.clone()), text, PartNumber::Constant(*number)),
            TextFunction::IntervalLength => intervals::length_of_large(f, text),
            TextFunction::JsonEntry(number) => {
                let record = address(f, text.rest);
                let (first, rest) = f.ldp_x(record, number * size_of::<Bytes>());
                [first, rest]
            }
            TextFunction::List(function) => function.emit_text(f, text),
            _ => unreachable!("the result is a number"),
        }
    }

    /// The same if it's a new string. It goes to `strings`, which moves on.
    fn emit_new(&self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        match self {
            TextFunction::Capitalize => capitalize::emit(f, text, strings),
            TextFunction::Replace(replace) => replace.emit(f, text, strings),
            TextFunction::Quote => quote::emit(f, text, strings),
            TextFunction::Csv(field) => field.emit(f, text, strings),
            TextFunction::PathPart => path::emit(f, text, strings),
            TextFunction::IntervalText { is_large } => intervals::print(f, *is_large, text, strings),
            TextFunction::JsonString => json::string::emit(f, text, strings),
            TextFunction::Reverse => reverse::emit(f, text, strings),
            TextFunction::FormatNumber(format) => format.emit(f, text, strings),
            TextFunction::Digest(kind) => kind.emit(f, text, strings),
            TextFunction::Encode(encoding) => encoding.encode(f, text, strings),
            TextFunction::Decode(encoding) => encoding.decode(f, text, strings),
            TextFunction::Translate(translate) => translate.emit(f, text, strings),
            TextFunction::Pad(pad) => pad.emit(f, text, strings),
            TextFunction::Repeat(count) => {
                let count = f.constant(*count as u64);
                pad::repeat(f, text, count, strings)
            }
            TextFunction::List(function) => function.emit_new(f, text, strings),
            _ => unreachable!("it has a kernel of its own"),
        }
    }

    /// The strings for which it can be 1, if it's a condition, and whether it's 1 for all of them.
    pub fn range(&self) -> Option<(TextRange, bool)> {
        match self {
            TextFunction::Equals(text) => Some((TextRange::only(text), true)),
            TextFunction::Within(range) => Some((range.clone(), true)),
            TextFunction::In(list) => Some((list.range(), false)),
            TextFunction::Like(pattern) => {
                let (prefix, is_all) = pattern.prefix();
                (!prefix.is_empty()).then(|| (TextRange::starting_with(&prefix), is_all))
            }
            _ => None,
        }
    }

    /// The memory of the function itself that its code reads.
    pub fn memory(&self) -> Vec<Range<usize>> {
        let parts: Vec<&[u8]> = match self {
            TextFunction::Equals(text) => vec![text],
            TextFunction::Within(TextRange { from, to }) => from.iter().chain(to).map(|end| &*end.text).collect(),
            TextFunction::In(list) => list.memory().collect(),
            _ => vec![],
        };
        let constants_of = |text: &ConstantText| vec![text.memory()];
        let of_kernel = match self {
            TextFunction::Regex(regex) => regex.memory(),
            TextFunction::Encode(encoding) | TextFunction::Decode(encoding) | TextFunction::IsEncoded(encoding) => encoding.memory(),
            TextFunction::Number(numbers) => numbers.memory(),
            TextFunction::Case(case) => case.memory(),
            TextFunction::Capitalize => capitalize::memory(),
            TextFunction::Position(text) | TextFunction::Split { delimiter: text, .. } => constants_of(text),
            TextFunction::Replace(replace) => replace.memory().to_vec(),
            TextFunction::Pad(pad) => pad.memory(),
            TextFunction::Translate(translate) => translate.memory(),
            TextFunction::IntervalText { .. } => crate::generate::constants(),
            TextFunction::Parse { ty, .. } => [Converter::memory(), ty.zone().map_or(vec![], memory_of)].concat(),
            TextFunction::ParseMoment { format, .. } => format.memory(),
            TextFunction::LargeDecimal { .. } => large::parse::memory(),
            TextFunction::ReadInterval { .. } => read_intervals::memory(),
            TextFunction::ReadBytes => Encoding::Hex.memory(),
            TextFunction::FormatNumber(format) => vec![format.memory()],
            TextFunction::Json(function) => function.memory(),
            TextFunction::JsonString => vec![json::string::memory()],
            TextFunction::PathPart => vec![path::memory()],
            TextFunction::JsonRecord(record) => record.memory(),
            TextFunction::List(function) => function.memory(),
            _ => vec![],
        };
        parts.into_iter().map(|part| part.as_ptr() as usize..part.as_ptr() as usize + part.len()).chain(of_kernel).chain([constants()]).collect()
    }
}

/// A string in generated code, as the two numbers of a [`Bytes`].
#[derive(Clone, Copy)]
pub struct TextVars {
    pub first: Var<X>,
    pub rest: Var<X>,
    /// Where both are in memory. It must be possible to read [`TEXT_SLACK`] bytes after them.
    pub place: Var<P>,
}

impl TextVars {
    /// Where its bytes are, also if they are part of the two numbers.
    fn start(self, f: &mut Builder) -> Val<P> {
        let len = length(f, self.first);
        let (inside, outside) = (f.add_p_imm(self.place, 4), address(f, self.rest));
        let most = f.constant::<X>(SHORT_TEXT as u64);
        f.select_p(len, Cond::BelowEq, most, inside, outside)
    }
}

/// In bytes, from the first number of a text.
pub fn length(f: &mut Builder, first: Var<X>) -> Val<X> {
    f.and_x_imm(first, Mask(BitRange { start: 0, len: 32 }))
}

/// The address of a string that has one, from its second number.
pub fn address(f: &mut Builder, rest: Var<X>) -> Val<P> {
    let zero = f.constant::<P>(0);
    f.add_p(zero, rest)
}

/// The bits of a short string with each length. The others have to be 0.
static BITS: [[u64; 2]; SHORT_TEXT + 1] = {
    let mut bits = [[u64::MAX; 2]; SHORT_TEXT + 1];
    let mut len = 0;
    while len < SHORT_TEXT {
        let all = (1u128 << (32 + 8 * len)) - 1;
        bits[len] = [all as u64, (all >> 64) as u64];
        len += 1;
    }
    bits
};

/// The memory that [`text_at`] reads apart from the string.
pub fn constants() -> Range<usize> {
    let range = BITS.as_ptr_range();
    range.start as usize..range.end as usize
}

/// The two numbers of the string with this length at an address. This reads at least the first 12 bytes there.
pub fn text_at(f: &mut Builder, len: Val<X>, address: Val<P>) -> [Val<X>; 2] {
    let (start, rest) = (f.ldr_x(address, 0), f.ldur_x(address, 4));
    let first = f.add_x_lsl(len, start, 32);
    numbers_at(f, len, first, rest, address)
}

/// The same, given the length together with the first 4 bytes, and the 8 bytes after them. There's no branch for short
/// strings, because they are often mixed with others.
pub fn numbers_at(f: &mut Builder, len: Val<X>, first: Val<X>, rest: Val<X>, address: Val<P>) -> [Val<X>; 2] {
    let (bits, longest) = (f.constant::<P>(BITS.as_ptr() as u64), f.constant::<X>(SHORT_TEXT as u64));
    let row = f.select_x(len, Cond::Above, longest, longest, len);
    let bits = f.add_p_scaled(bits, row, 4);
    let (first_bits, rest_bits) = f.ldp_x(bits, 0);
    let (first, rest) = (f.and_x(first, first_bits), f.and_x(rest, rest_bits));
    let zero = f.constant::<P>(0);
    let address = f.distance(address, zero);
    [first, f.select_x(len, Cond::Above, longest, address, rest)]
}

/// Emits the comparison of two strings, each given by its two numbers. The result is -1 if the left one comes first, 0 if
/// they are the same, and otherwise 1. This starts new blocks. Most strings differ in the first 12 bytes, and then nothing
/// else is looked at.
pub fn compare_texts(f: &mut Builder, left: [Var<X>; 2], right: [Var<X>; 2]) -> Val<X> {
    let done = f.label();
    // What decides: the next bytes of both, as numbers with the same order, or their lengths in the end.
    let [a, b] = [left, right].map(|[first, _]| {
        let bytes = f.lsr_x(first, 32);
        let number = f.rev_x(bytes);
        f.variable(number)
    });
    f.branch_x(a, Cond::Ne, b, done);

    // Short strings have zeros after them. If all 12 bytes are the same, the lengths decide for those.
    for ([first, rest], to) in [(left, a), (right, b)] {
        let is_short = f.label();
        let bytes = f.variable(rest.fixed());
        let len = length(f, first);
        f.branch_x_imm(len, Cond::BelowEq, SHORT_TEXT, is_short);
        let start = address(f, rest);
        let more = f.ldur_x(start, 4);
        f.set(bytes, more);
        f.place(is_short);
        let number = f.rev_x(bytes);
        f.set(to, number);
    }
    f.branch_x(a, Cond::Ne, b, done);
    let ends = f.label();
    let lens = [left, right].map(|[first, _]| {
        let len = length(f, first);
        f.variable(len)
    });
    let shorter = f.select_x(lens[0], Cond::Below, lens[1], lens[0], lens[1]);
    let shorter = f.variable(shorter);
    f.branch_x_imm(shorter, Cond::BelowEq, SHORT_TEXT, ends);

    // Both have an address. The last 8 bytes of the shorter one can overlap with those before.
    let starts = [left, right].map(|[_, rest]| {
        let start = address(f, rest);
        f.variable(start)
    });
    let last = f.sub_x_imm(shorter, 8);
    let last = f.variable(last);
    let at = f.constant::<X>(SHORT_TEXT as u64);
    let at = f.variable(at);
    let load = |f: &mut Builder, at: Var<X>| {
        for (start, to) in starts.into_iter().zip([a, b]) {
            let from = f.add_p(start, at);
            let bytes = f.ldr_x(from, 0);
            let number = f.rev_x(bytes);
            f.set(to, number);
        }
    };
    let (next, end) = (f.label(), f.label());
    f.place(next);
    f.branch_x(at, Cond::AboveEq, last, end);
    load(f, at);
    f.branch_x(a, Cond::Ne, b, done);
    let after = f.add_x_imm(at, 8);
    f.set(at, after);
    f.jump(next);
    f.place(end);
    load(f, last);
    f.branch_x(a, Cond::Ne, b, done);

    f.place(ends);
    for (len, to) in lens.into_iter().zip([a, b]) {
        let len = f.get(len);
        f.set(to, len);
    }
    f.place(done);
    let above = f.compare_x(a, Cond::Above, b);
    let below = f.compare_x(a, Cond::Below, b);
    f.sub_x(above, below)
}

/// Without any branches. If the length or the first 4 bytes differ, the string is replaced by the constant, so that the
/// rest doesn't have to be loaded. The constant has to exist for as long as the code does.
pub(crate) fn equals(f: &mut Builder, first: Var<X>, rest: Var<X>, text: &[u8]) -> Val<X> {
    let expected = Bytes::new(text);
    let same = f.constant::<X>(expected.first);
    let mut different = f.eor_x(first, same);
    if !expected.has_address() {
        let same = f.constant::<X>(expected.rest);
        let bits = f.eor_x(rest, same);
        different = f.orr_x(different, bits);
    } else {
        let (theirs, ours) = (address(f, rest), f.constant::<P>(expected.rest));
        let theirs = f.select_p(first, Cond::Eq, same, theirs, ours);
        let word = |from: usize| u64::from_le_bytes(from_fn(|i| text[from + i]));
        if text.len() < 16 {
            // Together with the first 4 bytes, these are all of them.
            for from in [4, text.len() - 8] {
                let (bits, same) = (f.ldur_x(theirs, from), f.constant::<X>(word(from)));
                let bits = f.eor_x(bits, same);
                different = f.orr_x(different, bits);
            }
        } else {
            // The last one overlaps with the one before.
            let last = text.len() - 16;
            let mut all: Option<Val<D2>> = None;
            for from in (0..last).step_by(16).chain([last]) {
                let at = f.add_bytes(theirs, from);
                let (bits, same) = (f.ldr_q(at, 0), f.constant::<D2>([word(from), word(from + 8)]));
                let bits = f.eor(bits.cast(), same);
                all = Some(all.map_or(bits, |all| f.orr(all, bits)));
            }
            let all = all.expect("it isn't empty");
            for half in [f.fmov_x_d(all.cast()), f.umov_x_high(all)] {
                different = f.orr_x(different, half);
            }
        }
    }
    let zero = f.constant::<X>(0);
    f.compare_x(different, Cond::Eq, zero)
}

/// Counts the first bytes of all characters.
fn characters(f: &mut Builder, first: Var<X>, rest: Var<X>) -> Val<X> {
    // If it's short, the string is in there after its length, and has zeros after it.
    let len = length(f, first);
    let len = f.variable(len);
    let bytes = f.fmov_d_x(first);
    let bytes = f.ins_high(bytes.cast(), rest);
    let all = count_firsts(f, bytes.cast(), None);
    let unused = f.constant::<X>(16);
    let unused = f.sub_x(unused, len);
    let all = f.sub_x(all, unused);
    let all = f.variable(all);
    let done = f.label();
    f.branch_x_imm(len, Cond::BelowEq, SHORT_TEXT, done);
    let start = address(f, rest);
    let count = characters_at(f, start, len.fixed());
    f.set(all, count);
    f.place(done);
    f.get(all)
}

/// The same for this many bytes at an address, 16 of them at a time. This starts new blocks.
fn characters_at(f: &mut Builder, start: Val<P>, len: Val<X>) -> Val<X> {
    let (start, zero, left) = (f.variable(start), f.mov_x_imm(0), f.variable(len));
    let all = f.variable(zero);
    let (next, end) = (f.label(), f.label());
    f.place(next);
    f.branch_x_imm(left, Cond::Below, 16, end);
    let bytes = f.ldr_q(start, 0);
    let more = count_firsts(f, bytes.cast(), None);
    let more = f.add_x(all, more);
    f.set(all, more);
    let after = f.add_p_imm(start, 16);
    f.set(start, after);
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.jump(next);
    f.place(end);
    let bytes = f.ldr_q(start, 0);
    let left = f.dup_16b(left);
    let numbers = f.constant::<B16>(from_fn(|i| i as u8));
    let matters = f.cmgt_16b(left, numbers);
    let more = count_firsts(f, bytes.cast(), Some(matters));
    f.add_x(all, more)
}

/// How many of the bytes are the first ones of a character.
fn count_firsts(f: &mut Builder, bytes: Val<B16>, matters: Option<Val<B16>>) -> Val<X> {
    // As signed numbers, all others are up to this one.
    let last_other = f.constant::<B16>([0xbf; 16]);
    let mut firsts = f.cmgt_16b(bytes, last_other);
    if let Some(matters) = matters {
        firsts = f.and(firsts, matters);
    }
    let firsts = f.ushr_16b(firsts, 7);
    let sum = f.uaddlv_16b(firsts);
    f.fmov_x_d(sum)
}

/// The number of the first character. Without any, all bytes are 0.
fn code_point(f: &mut Builder, text: TextVars) -> Val<X> {
    let start = text.start(f);
    let bytes = f.ldur_w(start, 0);
    let first = f.and_x_imm(bytes, Mask(BitRange { start: 0, len: 8 }));
    let result = f.variable(first);
    let done = f.label();
    f.branch_x_imm(result, Cond::Below, 0x80, done);

    // As many bytes as the first one starts with ones. All others have 6 bits, and the first one those after its ones and a zero.
    let ones = f.lsl_x(first, 56);
    let all = f.constant::<X>(u64::MAX);
    let ones = f.eor_x(ones, all);
    let count = f.leading_zeros_x(ones);
    let most = f.constant::<X>(4);
    let count = f.select_x(count, Cond::Above, most, most, count);
    let first_bits = f.constant::<X>(0x7f);
    let first_bits = f.lsr_x_by(first_bits, count);
    let mut number = f.and_x(first, first_bits);
    for byte in 1..4 {
        let bits = f.ubfx_x(bytes, BitRange { start: 8 * byte, len: 6 });
        number = f.lsl_x(number, 6);
        number = f.orr_x(number, bits);
    }
    let unused = f.sub_x(most, count);
    let six = f.constant::<X>(6);
    let unused = f.mul_x(unused, six);
    let number = f.lsr_x_by(number, unused);
    f.set(result, number);
    f.place(done);
    f.get(result)
}

fn prefix(f: &mut Builder, first: Var<X>, rest: Var<X>, bits: u32) -> Val<X> {
    let done = f.label();
    let bytes = f.lsr_x(first, 32);
    let bytes = f.add_x_lsl(bytes, rest, 32);
    let bytes = f.variable(bytes);
    let len = length(f, first);
    f.branch_x_imm(len, Cond::BelowEq, SHORT_TEXT, done);
    let start = address(f, rest);
    let start = f.ldr_x(start, 0);
    f.set(bytes, start);
    f.place(done);
    let number = f.rev_x(bytes);
    if bits < 64 {
        return f.lsr_x(number, 64 - bits as usize);
    }
    let sign = f.constant::<X>(SIGN);
    f.eor_x(number, sign)
}

impl fmt::Debug for TextFunction {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            TextFunction::Equals(text) => write!(f, "Equals({:?})", String::from_utf8_lossy(text)),
            TextFunction::Within(range) => write!(f, "Within({range:?})"),
            TextFunction::In(list) => write!(f, "In({list:?})"),
            TextFunction::Like(pattern) => write!(f, "Like({pattern:?})"),
            TextFunction::Length => write!(f, "Length"),
            TextFunction::Characters => write!(f, "Characters"),
            TextFunction::CodePoint => write!(f, "CodePoint"),
            TextFunction::Hash => write!(f, "Hash"),
            TextFunction::LongHash => write!(f, "LongHash"),
            TextFunction::Prefix(bits) => write!(f, "Prefix({bits})"),
            TextFunction::Number(numbers) => write!(f, "Number({numbers:?})"),
            TextFunction::IntervalPart { part, is_large } => write!(f, "{}{part:?}", if *is_large { "Large" } else { "" }),
            TextFunction::IntervalLength => write!(f, "IntervalLength"),
            TextFunction::Substring(substring) => write!(f, "{substring:?}"),
            TextFunction::Trim(trim) => write!(f, "{trim:?}"),
            TextFunction::Split { delimiter, number } => write!(f, "Split({delimiter:?}, {number})"),
            TextFunction::Position(needle) => write!(f, "Position({needle:?})"),
            TextFunction::Case(case) => write!(f, "{case:?}"),
            TextFunction::Capitalize => write!(f, "Capitalize"),
            TextFunction::Replace(replace) => write!(f, "{replace:?}"),
            TextFunction::Quote => write!(f, "Quote"),
            TextFunction::JsonString => write!(f, "JsonString"),
            TextFunction::Csv(field) => write!(f, "{field:?}"),
            TextFunction::PathPart => write!(f, "PathPart"),
            TextFunction::IntervalText { is_large } => write!(f, "{}IntervalText", if *is_large { "Large" } else { "" }),
            TextFunction::Reverse => write!(f, "Reverse"),
            TextFunction::FormatNumber(format) => write!(f, "{format:?}"),
            TextFunction::Digest(kind) => write!(f, "{kind:?}"),
            TextFunction::Encode(encoding) => write!(f, "Encode({encoding:?})"),
            TextFunction::Decode(encoding) => write!(f, "Decode({encoding:?})"),
            TextFunction::IsEncoded(encoding) => write!(f, "IsEncoded({encoding:?})"),
            TextFunction::ReadBytes => write!(f, "ReadBytes"),
            TextFunction::IsUtf8 => write!(f, "IsUtf8"),
            TextFunction::Translate(translate) => write!(f, "{translate:?}"),
            TextFunction::Pad(pad) => write!(f, "{pad:?}"),
            TextFunction::Repeat(count) => write!(f, "Repeat({count})"),
            TextFunction::Parse { ty, .. } => write!(f, "Parse({ty})"),
            TextFunction::ParseMoment { format, .. } => write!(f, "ParseMoment({format:?})"),
            TextFunction::LargeDecimal { .. } | TextFunction::ReadInterval { .. } => write!(f, "Parse({})", self.ty()),
            TextFunction::Json(function) => write!(f, "{function:?}"),
            TextFunction::JsonRecord(record) => write!(f, "{:?}", record.functions),
            TextFunction::JsonContains(contains) => write!(f, "JsonContains({contains})"),
            TextFunction::JsonEntry(number) => write!(f, "Entry({number})"),
            TextFunction::Regex(regex) => write!(f, "{regex:?}"),
            TextFunction::List(function) => write!(f, "{function:?}"),
        }
    }
}
