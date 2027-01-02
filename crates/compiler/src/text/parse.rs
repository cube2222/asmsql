//! Casts from text to numbers, dates, timestamps, and true or false.
//!
//! The kernels convert the usual ways to write a value, with the same code as for [fields in files](crate::lines), and leave all others to a
//! simple version in Rust. They can't fail, because nothing knows yet whether a row matters. Instead, each string gets two numbers: its
//! value, and 0 or the address of an [`error`]. The code that uses the value looks at both.

use super::{Bytes, TextWork, WorkSize, address, blobs, json, length, uuid};
use crate::{Error, Type, calendar::DAY, front_end::dates, large};
use kernels::generate::lines::{OfValues, Source, dates::{date, time, timestamp}, moment, numbers, others_before, whole_number};
use backend::{B16, Builder, Cond, Function, Label, P, Val, Var, X};

/// More bytes of a string aren't part of the error.
pub(super) const MOST_SHOWN: usize = 100;

/// The most that an error has apart from the string. Bytes that aren't valid become up to three of them.
pub const AROUND: usize = 64;

/// The error for empty strings. They are common, and nulls look like them.
static EMPTY: [u8; 4 + 15] = *b"\x0f\0\0\0an empty string";

/// The start of a string, for an error.
pub fn shown(text: &[u8]) -> String {
    format!("'{}{}'", String::from_utf8_lossy(&text[..text.len().min(MOST_SHOWN)]), if text.len() > MOST_SHOWN { "..." } else { "" })
}

/// Texts often become bytes without a cast, such as in a comparison. So whoever gets this error may not even know that there's another way to write bytes.
const ABOUT_BYTES: &str = ". `convert_to(s, 'UTF8')` takes a text as it is";

/// The most that an [`error`] for this type has apart from the string.
pub fn around(ty: Type) -> usize {
    if ty == Type::Blob { AROUND + ABOUT_BYTES.len() } else { AROUND }
}

/// Says which string can't be converted, and to what.
pub fn description(text: &[u8], ty: Type) -> String {
    if ty == Type::Blob {
        return format!("{} to {ty}{ABOUT_BYTES}", shown(text));
    }
    if text.is_empty() { String::from_utf8_lossy(&EMPTY[4..]).into() } else { format!("{} to {ty}", shown(text)) }
}

/// The same for generated code. It starts with its size, as 32 bits.
pub fn error(text: &[u8], ty: Type) -> Vec<u8> {
    // If it only needs more than 64 bits, the planner has another way.
    if let Type::Decimal { digits: digits @ 19.., scale } = ty && large::parse::parsed(text, digits, scale).is_some() {
        return no_result(&Error::OutOfRange.to_string());
    }
    not_converted(&description(text, ty))
}

/// The same for something that can't be converted, given that and the type.
pub fn not_converted(what: &str) -> Vec<u8> {
    [&(what.len() as u32).to_le_bytes(), what.as_bytes()].concat()
}

/// Set in the size of an error that isn't about a conversion.
const IS_OTHER: u32 = 1 << 31;

/// The error of a function that has no result for some values. The text says it all.
pub fn no_result(text: &str) -> Vec<u8> {
    [&(text.len() as u32 | IS_OTHER).to_le_bytes(), text.as_bytes()].concat()
}

/// All bytes of such an error.
///
/// # Safety
/// There has to be one at the address, for as long as the result is used.
pub unsafe fn error_bytes<'a>(address: u64) -> &'a [u8] {
    let start = address as *const u8;
    unsafe { std::slice::from_raw_parts(start, 4 + (start.cast::<u32>().read_unaligned() & !IS_OTHER) as usize) }
}

/// What it says.
///
/// # Safety
/// There has to be one at the address.
pub unsafe fn error_at(address: u64) -> Error {
    let (size, text) = unsafe { error_bytes(address) }.split_at(4);
    let text = str::from_utf8(text).expect("it was a string").into();
    // The highest byte comes last.
    match size[3] & (IS_OTHER >> 24) as u8 {
        0 => Error::NotConverted(text),
        _ if text == Error::OutOfRange.to_string() => Error::OutOfRange,
        _ => Error::NoResult(text),
    }
}

/// The value of a string. `None` if it can't be converted.
///
/// As in DuckDB, spaces around it don't matter, and numbers are rounded if they have more digits than the type, where half of the last one
/// goes away from 0. A time zone changes a timestamp to UTC, and without one, it's in the zone of the type. If it becomes a date, that's the one that is written there.
pub fn parse(text: &[u8], ty: Type) -> Option<i64> {
    // There, they matter.
    let text = if matches!(ty, Type::Blob | Type::Uuid) { text } else { text.trim_ascii() };
    let has_day = matches!(ty, Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_));
    if has_day && let Some((day, rest)) = text.split_at_checked(8) && day.iter().all(u8::is_ascii_digit) && rest.first().is_none_or(|byte| b" T".contains(byte)) {
        // `20240131`, as in PostgreSQL. No other date starts like that.
        return parse(&[&day[..4], b"-", &day[4..6], b"-", &day[6..], rest].concat(), ty);
    }
    if has_day && let Some(infinite) = dates::infinite(text, ty) {
        return Some(infinite);
    }
    if has_day && text.eq_ignore_ascii_case(b"epoch") {
        return Some(0);
    }
    let readable = || str::from_utf8(text).ok();
    let value = match ty {
        Type::Time | Type::TimeNs => {
            // It can also come from a timestamp, and whether there's an offset doesn't matter.
            let (moments, day) = if ty.has_nanos() { (Type::TimestampNs, 1000 * DAY) } else { (Type::Timestamp, DAY) };
            let of_moment = |text: &str| moment(text, moments).map(|number| number.rem_euclid(day));
            let text = readable().filter(|text| text.contains(':'))?;
            dates::time(text, ty).or_else(|| of_moment(text)).or_else(|| of_moment(&format!("1970-01-01 {text}")))
        }
        Type::Boolean => return ["false", "true", "f", "t", "0", "1", "no", "yes", "n", "y"].iter().position(|word| text.eq_ignore_ascii_case(word.as_bytes())).map(|word| word as i64 % 2),
        Type::Int32 | Type::Int64 => whole_number(text, 0, false),
        // Large ones only without a point or an exponent.
        Type::UInt64 => readable()?.parse::<u64>().ok().or_else(|| whole_number(text, 0, false)?.try_into().ok()).map(|number| number as i64 ^ i64::MIN),
        Type::Decimal { scale, .. } => whole_number(text, scale, false),
        Type::Float32 => return Some(readable()?.parse::<f32>().ok()?.to_bits() as i32 as i64),
        Type::Float64 => return Some(readable()?.parse::<f64>().ok()?.to_bits() as i64),
        Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) => moment(readable()?, ty),
        Type::Date => {
            let text = readable()?;
            // If there's a time, that has to exist as well.
            dates::date(text).or_else(|| moment(text, Type::Timestamp).map(|micros| micros.div_euclid(DAY)))
        }
        // The text itself is the value.
        Type::Json => return json::is_valid(text).then_some(0),
        Type::Blob => return blobs::read(text).map(|_| 0),
        Type::Uuid => return uuid::read(text).map(|_| 0),
        // Only for constants.
        Type::Text | Type::Interval(_) | Type::List(_) | Type::LargeDecimal { .. } | Type::Struct(_) | Type::Map(_) | Type::Small(_) | Type::Array(_) => unreachable!("it's text already, or a list"),
    };
    value.filter(|value| ty.limits().contains(*value as i128))
}

/// What the kernel leaves out. `explains` says whether errors have a text. Otherwise, they only aren't 0.
pub fn parse_unusual(texts: &[Bytes], ty: Type, explains: bool, results: *mut u8, work: &mut TextWork) {
    write_unusual(texts, explains, results, work, &|text| parse(text, ty), &|text| error(text, ty));
}

/// The same for anything that reads a text, or has an error if that isn't possible.
pub(super) fn write_unusual(texts: &[Bytes], explains: bool, results: *mut u8, work: &mut TextWork, read: &dyn Fn(&[u8]) -> Option<i64>, error: &dyn Fn(&[u8]) -> Vec<u8>) {
    for (number, text) in texts.iter().enumerate() {
        let text = unsafe { text.bytes() };
        let result = read(text).map_or_else(
            || {
                if !explains {
                    return [0, 1];
                }
                let error = error(text);
                let place = work.strings;
                unsafe {
                    place.copy_from_nonoverlapping(error.as_ptr(), error.len());
                    work.strings = place.add(error.len());
                }
                [0, place as u64]
            },
            |value| [value as u64, 0],
        );
        unsafe { results.cast::<[u64; 2]>().add(number).write_unaligned(result) };
    }
}

/// `around` is the most that an error has apart from the string.
pub fn work_size(lens: impl Iterator<Item = usize>, explains: bool, around: usize) -> WorkSize {
    WorkSize { strings: if explains { lens.map(|len| 3 * len.min(MOST_SHOWN) + around).sum() } else { 0 }, ..WorkSize::default() }
}

/// See [`TextFn`](super::TextFn). Stops at the first string that isn't written in the usual way.
pub fn kernel(ty: Type) -> Function {
    match ty {
        Type::Int32 | Type::Int64 => integers(ty),
        Type::UInt64 => numbers::integers::<InTexts>(ty),
        Type::Float32 | Type::Float64 => numbers::floats::<InTexts>(ty),
        Type::Decimal { digits, scale } => {
            let (mut texts, at) = InTexts::new();
            numbers::decimal(&mut texts, at, digits, scale);
            texts.into_function()
        }
        Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) => dates_and_times(ty),
        Type::Time | Type::TimeNs => {
            let (mut texts, at) = InTexts::new();
            time(&mut texts, at, ty);
            texts.into_function()
        }
        Type::Boolean => booleans(),
        Type::Json => json::check_kernel(),
        Type::Blob => blobs::kernel(false),
        Type::Uuid => uuid::kernel(false),
        Type::Text | Type::Interval(_) | Type::List(_) | Type::LargeDecimal { .. } | Type::Struct(_) | Type::Map(_) | Type::Small(_) | Type::Array(_) => unreachable!("it's text already, or never read"),
    }
}

/// Whole strings.
pub(crate) struct InTexts {
    f: Builder,
    input: Var<P>,
    left: Var<X>,
    out: Var<P>,
    work: Var<P>,
    /// Of the current string.
    len: Var<X>,
    end: Var<P>,
    next: Label,
    of_empty: Label,
    unusual: Label,
    /// Both numbers of the result for empty strings. At first, the second one is the address of an error.
    pub(crate) empty: [u64; 2],
}

impl InTexts {
    /// Of the current string.
    pub(crate) fn end(&self) -> Var<P> {
        self.end
    }

    /// How many strings there are from the current one on.
    pub(super) fn left(&self) -> Var<X> {
        self.left
    }

    /// Where the current result goes.
    pub(crate) fn out(&self) -> Var<P> {
        self.out
    }

    /// The [`TextWork`].
    pub(crate) fn work(&self) -> Var<P> {
        self.work
    }

    /// For strings that aren't usual.
    pub(crate) fn unusual(&self) -> Label {
        self.unusual
    }

    /// Where strings go from now on that aren't usual. Returns where they went before.
    pub(super) fn set_unusual(&mut self, unusual: Label) -> Label {
        std::mem::replace(&mut self.unusual, unusual)
    }

    /// With variables that stay from one text to the next, and what they are at first.
    pub(super) fn with_state<const N: usize>(start: [u64; N]) -> (InTexts, Val<P>, [Var<X>; N]) {
        let mut f = Builder::new();
        let (input, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
        let (some, empty, unusual) = (f.label(), f.label(), f.label());
        f.branch_not_zero(left, some);
        let done = f.mov_x_imm(0);
        f.ret(done);
        f.place(some);
        let state = start.map(|number| {
            let number = f.constant::<X>(number);
            f.variable(number)
        });
        let next = f.place_here();
        let (first, rest) = f.ldp_x(input, 0);
        let (first, rest) = (f.variable(first), f.variable(rest));
        let len = length(&mut f, first);
        let len = f.variable(len);
        f.branch_zero(len, empty);
        let (inside, outside) = (f.add_p_imm(input, 4), address(&mut f, rest));
        let most = f.constant::<X>(super::SHORT_TEXT as u64);
        let at = f.select_p(len, Cond::BelowEq, most, inside, outside);
        let end = f.add_p(at, len);
        let end = f.variable(end);
        (InTexts { f, input, left, out, work, len, end, next, of_empty: empty, unusual, empty: [0, EMPTY.as_ptr() as u64] }, at, state)
    }

    /// Continues with the next string, or returns after the last one.
    pub(crate) fn advance(&mut self) {
        let f = &mut self.f;
        for pointer in [self.input, self.out] {
            let after = f.add_p_imm(pointer, size_of::<Bytes>());
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(self.left, 1);
        f.set(self.left, fewer);
        f.branch_not_zero(self.left, self.next);
        let done = f.mov_x_imm(0);
        f.ret(done);
    }
}

impl OfValues for InTexts {
    fn new() -> (InTexts, Val<P>) {
        let (texts, at, []) = InTexts::with_state([]);
        (texts, at)
    }

    fn into_function(mut self) -> Function {
        let f = &mut self.f;
        f.place(self.of_empty);
        let [first, second] = self.empty.map(|number| f.constant::<X>(number));
        f.stp_x(first, second, self.out, 0);
        self.advance();
        let mut f = self.f;
        f.place(self.unusual);
        let left = f.get(self.left);
        f.ret(left);
        f.finish()
    }
}

impl Source for InTexts {
    fn f(&mut self) -> &mut Builder {
        &mut self.f
    }

    fn others(&mut self, digits: Val<B16>, at: Val<P>, offset: usize) -> Val<X> {
        others_before(&mut self.f, digits, self.end, at, offset)
    }

    fn ends_at(&mut self, at: Val<P>) -> Val<X> {
        let zero = self.f.constant::<X>(0);
        let left = self.f.distance(self.end, at);
        self.f.compare_x(left, Cond::Eq, zero)
    }

    fn finish(&mut self, value: Val<X>, is_usual: Val<X>, _: Type) {
        let zero = self.f.constant::<X>(0);
        self.f.stp_x(value, zero, self.out, 0);
        self.f.branch_zero(is_usual, self.unusual);
        self.advance();
    }
}

/// Some programs write all numbers with a point, such as `12.0`.
fn integers(ty: Type) -> Function {
    let (mut texts, at) = InTexts::new();
    let f = &mut texts.f;
    let (at, with_point) = (f.variable(at), f.label());
    let unusual = texts.set_unusual(with_point);
    numbers::integer(&mut texts, at.fixed(), ty);
    texts.set_unusual(unusual);
    texts.f.place(with_point);
    // With 10 digits, a number may not fit in 32 bits.
    numbers::decimal(&mut texts, at.fixed(), if ty == Type::Int32 { 9 } else { 18 }, 0);
    texts.into_function()
}

/// A date alone is usual for timestamps, and the other way around.
fn dates_and_times(ty: Type) -> Function {
    let (mut texts, at) = InTexts::new();
    let f = &mut texts.f;
    let at = f.variable(at);
    let has_time = f.label();
    f.branch_x_imm(texts.len, Cond::Ne, b"0000-00-00".len(), has_time);
    date(&mut texts, at.fixed(), ty);
    texts.f.place(has_time);
    timestamp(&mut texts, at.fixed(), ty, true);
    texts.into_function()
}

/// All words are usual, but not spaces around them.
fn booleans() -> Function {
    let (mut texts, at) = InTexts::new();
    let f = &mut texts.f;
    // At most 8 bytes, without those after the end, and the length in front of them. It's in the way of longer strings, but none of them are
    // words.
    let bytes = f.ldur_x(at, 0);
    let bits = f.lsl_x(texts.len, 3);
    let all = f.constant::<X>(64);
    let missing = f.sub_x(all, bits);
    let bytes = f.lsl_x_by(bytes, missing);
    let bytes = f.lsr_x_by(bytes, missing);
    let bytes = f.add_x_lsl(bytes, texts.len, 56);
    let is_short = f.compare_x_imm(texts.len, Cond::BelowEq, 5);
    let mut is_one = |words: [&[u8]; 5]| {
        let mut any = f.mov_x_imm(0);
        for word in words {
            let mut letters = [0; 8];
            letters[..word.len()].copy_from_slice(word);
            let word_with_len = u64::from_le_bytes(letters) | (word.len() as u64) << 56;
            // Only letters have another case.
            let case = letters.map(|byte| if byte.is_ascii_lowercase() { 0x20 } else { 0 });
            let case = f.constant::<X>(u64::from_le_bytes(case));
            let small = f.orr_x(bytes, case);
            let word = f.constant::<X>(word_with_len);
            let same = f.compare_x(small, Cond::Eq, word);
            any = f.orr_x(any, same);
        }
        any
    };
    let (is_true, is_false) = (is_one([b"true", b"t", b"1", b"yes", b"y"]), is_one([b"false", b"f", b"0", b"no", b"n"]));
    let is_word = f.orr_x(is_true, is_false);
    let is_usual = f.and_x(is_word, is_short);
    texts.finish(is_true, is_usual, Type::Boolean);
    texts.into_function()
}
