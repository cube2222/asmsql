//! Functions of several values in a row, of which mostly at least one is text. If all but one of them are constants, it's mostly a
//! [`TextFunction`](super::TextFunction) instead, whose code is made for these.
//!
//! The values are calculated first, for all rows of a batch, and then a kernel makes the results:
//!
//! ```text
//! columns → pipeline → texts and numbers of each row → kernel → a text or a number for each row
//! ```

use super::{
    Bytes, CalculatedLike, CalculatedRegex, ConstantText, NEW_TEXT_SLACK, Replace, Substring, TextFunction, TextVars, TextWork, WorkSize, Translate, compare_texts, constants,
    find::{self, Needle, PartNumber, longest_replaced},
    distance, divisor, intervals, json::{self, JsonChange}, length, list::{self, ListRow}, pad,
    substring::{branch_if_not_ascii, part, walk},
    translate, uuid,
};
use crate::{Bounds, ColumnType, IntervalKind, Type, UUID_LEN, large::{self, LargeFunction}};
use backend::{Builder, Cond, Function, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of, ops::Range, slice::from_raw_parts};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowFunction {
    /// Of a text, the characters between two places, counted from 0. If there's no end, that's [`RowFunction::NO_END`].
    Substring,
    /// Of a text, the bytes between two places, counted from 0. These have to be whole characters.
    Part,
    /// A text this many times. The result has at most [`LONGEST_REPEATED`](super::LONGEST_REPEATED) bytes.
    Repeat,
    /// Where the second text comes first in the first one, see [`TextFunction::Position`](super::TextFunction::Position).
    Position,
    /// The first text with the third one in place of the second one.
    Replace,
    /// The first text with other characters in place of some, see [`translate`]. These are in the second one, and the others at the same places in the third one.
    Translate,
    /// A part of the first text, which the second one splits. See [`TextFunction::Split`](super::TextFunction::Split).
    Split,
    /// The larger or the smaller one of two texts. Unlike for all others, null doesn't count.
    Extreme { largest: bool },
    /// Whether the first text matches a pattern that's made from all others.
    Like(CalculatedLike),
    /// What a regular expression finds in the first text. The others are the pattern, and maybe a replacement. There's no kernel for that, because each pattern gets its own
    /// if it comes often enough. If one is broken, the row has no result.
    Regex(CalculatedRegex),
    /// Of a list, or of values that become one. `of` is the type of its values.
    List { of: Type, kind: ListRow },
    /// Something that's calculated from decimals, of which some can need more than 64 bits. For a few rare functions, there's no kernel.
    Large(LargeFunction),
    /// JSON that's changed.
    Json(JsonChange),
    /// An interval with all of its parts, from its length, its days and its months, see [`intervals`]. A large one comes from its months, days and microseconds.
    Interval,
    LargeInterval,
    /// The largest number that divides two others, see [`divisor`].
    Gcd,
    /// How many characters are different between two texts, see [`distance`].
    Levenshtein,
    /// A [UUID](uuid), given both halves as numbers with the same order.
    Uuid,
}

/// What a null among the values means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nulls {
    /// The result is null as well.
    Result,
    /// It doesn't count, so the result is only null if all values are.
    Ignored,
    /// It's a part of the result, which is never null.
    Kept,
}

/// Takes the values of each row, how many rows there are, and where to write the results. It must be possible to read
/// [`TEXT_SLACK`](super::TEXT_SLACK) bytes after the last value. The memory for new strings has to be as large as [`RowFunction::work_size`] says. Returns how
/// many rows are left, which is more than 0 if it can't do the next one. See [`run_rows`].
pub type RowFn = unsafe extern "C" fn(*const u64, usize, *mut u8, *mut TextWork) -> usize;

/// Calculates a function for this many rows, given their values and the kernel. Plain Rust does those for which that one stops.
///
/// # Safety
/// See [`RowFn`].
pub unsafe fn run_rows(function: RowFunction, kernel: RowFn, values: &[u64], rows: usize, results: *mut u8, work: &mut TextWork) {
    let (width, size) = (function.width(), function.stored().width());
    let run = |start: usize, work: &mut TextWork| unsafe { kernel(values[start * width..].as_ptr(), rows - start, results.add(start * size), work) };
    let mut left = run(0, work);
    if left == 0 {
        return;
    }
    if let RowFunction::Large(function) = function {
        // There's no kernel for this one.
        for (row, values) in values.chunks_exact(width).take(rows).enumerate() {
            let to = unsafe { results.add(row * size) };
            unsafe { run_large(function, values, to, work) };
        }
        return;
    }
    let mut buffer = vec![];
    // As in `run_text`.
    let mut most = 1;
    while left > 0 {
        let (now, start) = (most.min(left), rows - left);
        for (row, values) in values[start * width..].chunks_exact(width).take(now).enumerate() {
            let text = |number: usize| unsafe { (*values[2 * number..].as_ptr().cast::<Bytes>()).bytes() };
            match function {
                RowFunction::Like(like) => {
                    let matches = like.matches(text(0), (1..function.texts()).map(text), &mut buffer);
                    unsafe { results.cast::<i32>().add(start + row).write(matches as i32) };
                }
                RowFunction::Levenshtein => unsafe { results.cast::<i64>().add(start + row).write(distance::simple(text(0), text(1))) },
                RowFunction::Json(change) => unsafe { write_new(&change.apply(&texts_of(values)), results.add((start + row) * size), work) },
                _ => unreachable!("all others do every row"),
            }
        }
        let before = left - now;
        left = if before > 0 { run(rows - before, work) } else { 0 };
        most = if left == before { most * 2 } else { 1 };
    }
}

/// Calculates the result of a single row, and writes it.
unsafe fn run_large(function: LargeFunction, values: &[u64], to: *mut u8, work: &mut TextWork) {
    let (texts, numbers) = values.split_at(2 * function.large as usize);
    let texts = texts.chunks_exact(2).map(|text| large::from_bytes(unsafe { (*text.as_ptr().cast::<Bytes>()).bytes() }));
    let numbers: Vec<i128> = texts.chain(numbers.iter().map(|number| *number as i64 as i128)).collect();
    if !function.ty().is_text() {
        return unsafe { to.cast::<i64>().write_unaligned(function.apply(&numbers)) };
    }
    unsafe { write_new(&function.apply_text(&numbers), to, work) };
}

/// The texts of a row that has nothing else.
///
/// # Safety
/// They have to be there for as long as the result.
unsafe fn texts_of<'a>(values: &[u64]) -> Vec<&'a [u8]> {
    values.chunks_exact(2).map(|text| unsafe { from_raw_parts(text.as_ptr().cast::<Bytes>(), 1)[0].bytes() }).collect()
}

/// How long the result for a row can be.
///
/// # Safety
/// See [`texts_of`].
unsafe fn longest_changed(change: JsonChange, values: &[u64]) -> usize {
    let texts = unsafe { texts_of(values) };
    change.longest(&texts)
}

/// Writes a new text that's the result of a row.
unsafe fn write_new(result: &[u8], to: *mut u8, work: &mut TextWork) {
    unsafe {
        let place = work.strings;
        place.copy_from_nonoverlapping(result.as_ptr(), result.len());
        let text = Bytes::new(from_raw_parts(place, result.len()));
        work.strings = place.add(if text.has_address() { result.len() } else { 0 });
        to.cast::<Bytes>().write_unaligned(text);
    }
}

impl RowFunction {
    pub const NO_END: i64 = i64::MAX;

    /// How many texts it needs, which come first.
    pub fn texts(self) -> usize {
        match self {
            RowFunction::Substring | RowFunction::Part | RowFunction::Repeat => 1,
            RowFunction::Position | RowFunction::Split | RowFunction::Extreme { .. } | RowFunction::Levenshtein => 2,
            RowFunction::Replace | RowFunction::Translate => 3,
            RowFunction::Like(like) => 1 + like.pieces(),
            RowFunction::Interval | RowFunction::LargeInterval | RowFunction::Gcd | RowFunction::Uuid => 0,
            RowFunction::Regex(regex) => regex.texts(),
            RowFunction::List { of, kind } => kind.texts(of),
            RowFunction::Large(function) => function.large as usize,
            RowFunction::Json(change) => change.texts(),
        }
    }

    /// And how many numbers.
    pub fn numbers(self) -> usize {
        match self {
            RowFunction::Interval | RowFunction::LargeInterval => 3,
            RowFunction::Substring | RowFunction::Part | RowFunction::Gcd | RowFunction::Uuid => 2,
            RowFunction::Repeat | RowFunction::Split => 1,
            RowFunction::Position | RowFunction::Replace | RowFunction::Translate | RowFunction::Extreme { .. } | RowFunction::Like(_) | RowFunction::Regex(_) | RowFunction::Json(_) | RowFunction::Levenshtein => 0,
            RowFunction::List { of, kind } => kind.numbers(of),
            RowFunction::Large(function) => function.small as usize,
        }
    }

    /// If a null doesn't make the result null, the kernel gets a number for each value at the end, which is 1 if there is one, and 0 if it's null.
    pub fn nulls(self) -> Nulls {
        match self {
            RowFunction::Extreme { .. } | RowFunction::List { kind: ListRow::Concat, .. } => Nulls::Ignored,
            RowFunction::List { kind: ListRow::Make(_) | ListRow::Item, .. } => Nulls::Kept,
            _ => Nulls::Result,
        }
    }

    /// How many numbers with 64 bits a row has.
    pub fn width(self) -> usize {
        2 * self.texts() + self.numbers() + if self.nulls() == Nulls::Result { 0 } else { self.texts() + self.numbers() }
    }

    pub fn ty(self) -> Type {
        match self {
            RowFunction::Position | RowFunction::Gcd | RowFunction::Levenshtein => Type::Int64,
            RowFunction::Like(_) => Type::Boolean,
            RowFunction::Regex(regex) => regex.ty(),
            RowFunction::List { of, kind } => kind.ty(of),
            RowFunction::Large(function) => function.ty(),
            RowFunction::Interval => Type::Interval(IntervalKind::Parts),
            RowFunction::LargeInterval => Type::Interval(IntervalKind::Large),
            RowFunction::Json(_) => Type::Json,
            RowFunction::Uuid => Type::Uuid,
            _ => Type::Text,
        }
    }

    /// Without null.
    pub fn bounds(self) -> Bounds {
        match self {
            RowFunction::Position | RowFunction::Levenshtein | RowFunction::List { kind: ListRow::Position | ListRow::CountCommon, .. } => Bounds::new(0, i32::MAX as i64),
            RowFunction::Large(function) => function.bounds(),
            _ => self.ty().values(),
        }
    }

    pub fn stored(self) -> ColumnType {
        self.ty().stored()
    }

    /// The memory that it needs, given the values of all rows.
    pub fn work_size(self, values: &[u64]) -> WorkSize {
        let stack = if let RowFunction::Json(_) = self { json::STACK_OF_CHANGES } else { 0 };
        WorkSize { strings: self.size_of_strings(values), stack, ..WorkSize::default() }
    }

    /// How many bytes all of its new strings need.
    fn size_of_strings(self, values: &[u64]) -> usize {
        let len = |row: &[u64], text: usize| Bytes { first: row[2 * text], rest: 0 }.len();
        let rows = values.chunks_exact(self.width());
        match self {
            RowFunction::Repeat => rows.map(|row| pad::repeated(len(row, 0), row[2] as i64)).sum::<usize>() + NEW_TEXT_SLACK,
            RowFunction::Replace => rows.map(|row| longest_replaced(len(row, 0), len(row, 1), len(row, 2))).sum::<usize>() + NEW_TEXT_SLACK,
            RowFunction::Translate => rows.map(|row| translate::longest(len(row, 0))).sum::<usize>() + NEW_TEXT_SLACK,
            RowFunction::List { of, kind } => kind.work_size(of, values, rows.len()),
            RowFunction::Large(function) if function.ty().is_text() => rows.len() * function.longest() + NEW_TEXT_SLACK,
            RowFunction::Interval | RowFunction::LargeInterval => rows.len() * intervals::LARGE + NEW_TEXT_SLACK,
            RowFunction::Uuid => rows.len() * UUID_LEN + NEW_TEXT_SLACK,
            RowFunction::Json(change) => rows.map(|row| unsafe { longest_changed(change, row) }).sum::<usize>() + NEW_TEXT_SLACK,
            _ => 0,
        }
    }

    /// Whether a result could be longer than a string can be, given the values of all rows.
    pub fn is_too_long(self, values: &[u64]) -> bool {
        let mut rows = values.chunks_exact(self.width());
        match self {
            RowFunction::List { of, kind } => rows.any(|row| kind.is_too_long(of, row)),
            RowFunction::Json(change) => rows.any(|row| unsafe { longest_changed(change, row) } > u32::MAX as usize),
            _ => false,
        }
    }

    /// Whether a row can have no result, which is an error.
    pub fn can_fail(self) -> bool {
        matches!(self, RowFunction::Regex(_))
    }

    /// The memory of the function itself that its code reads.
    pub fn memory(self) -> Vec<Range<usize>> {
        let of_kernel = match self {
            RowFunction::Large(_) => crate::generate::constants(),
            RowFunction::Json(_) => json::memory_of_changes(),
            _ => vec![],
        };
        [vec![constants()], of_kernel].concat()
    }

    /// A simple version, for tests and constants. Only for functions whose result is a number.
    pub fn apply(self, texts: &[&[u8]], numbers: &[i64]) -> i64 {
        match self {
            RowFunction::Position => find::simple_position(texts[1], texts[0]) as i64,
            RowFunction::Gcd => divisor::simple(numbers[0], numbers[1]),
            RowFunction::Levenshtein => distance::simple(texts[0], texts[1]),
            RowFunction::Like(like) => like.constant(&texts[1..]).matches(texts[0]) as i64,
            RowFunction::Regex(regex) => regex.regex(&texts[1..]).expect("it isn't broken").apply(texts[0]),
            RowFunction::List { of, kind: ListRow::OfVectors(function) } => function.apply(of, [texts[0], texts[1]]),
            RowFunction::List { of, kind: kind @ ListRow::CountCommon } => list::simple_two(kind, of, [texts[0], texts[1]]),
            RowFunction::List { of, kind } => kind.with_constants(of, &texts[1..].iter().map(|text| Some(*text)).collect::<Vec<_>>(), numbers).expect("the others are constants").apply(texts[0]),
            RowFunction::Large(function) => function.apply(&large_values(texts, numbers)),
            _ => unreachable!("the result is a string"),
        }
    }

    /// The same for the others.
    pub fn apply_text(self, texts: &[&[u8]], numbers: &[i64]) -> Vec<u8> {
        match self {
            RowFunction::Substring => {
                let starts: Vec<usize> = (0..texts[0].len()).filter(|at| !super::is_continuation(texts[0][*at])).chain([texts[0].len()]).collect();
                let [from, to] = [numbers[0], numbers[1]].map(|place| starts[place.clamp(0, starts.len() as i64 - 1) as usize]);
                texts[0][from..to.max(from)].to_vec()
            }
            RowFunction::Part => {
                let [from, to] = [numbers[0], numbers[1]].map(|place| place.clamp(0, texts[0].len() as i64) as usize);
                texts[0][from.min(to)..to].to_vec()
            }
            RowFunction::Repeat => pad::simple_repeat(texts[0], numbers[0]),
            RowFunction::Replace => find::simple_replace(texts[0], texts[1], texts[2]),
            RowFunction::Translate => translate::simple(texts[0], texts[1], texts[2]),
            RowFunction::Split => find::simple_split(texts[1], texts[0], numbers[0]).to_vec(),
            RowFunction::Extreme { largest } => if (texts[0] > texts[1]) == largest { texts[0] } else { texts[1] }.to_vec(),
            RowFunction::List { of, kind: ListRow::Concat } => list::simple_concat(of, [texts[0], texts[1]]),
            RowFunction::List { of, kind: ListRow::Common } => list::simple_common(of, [texts[0], texts[1]]),
            RowFunction::List { of, kind: ListRow::Resize { fills } } => list::simple_resize(of, texts[0], numbers[0], fills),
            RowFunction::List { of, kind: ListRow::Series } => list::simple_series(of, [numbers[0], numbers[1], numbers[2]]),
            RowFunction::List { of, kind } => {
                let function = kind.with_constants(of, &texts[1..].iter().map(|text| Some(*text)).collect::<Vec<_>>(), numbers);
                function.expect("the others are constants").apply_text(texts[0])
            }
            RowFunction::Regex(regex) => TextFunction::Regex(regex.regex(&texts[1..]).expect("it isn't broken").into()).apply_text(texts[0]),
            RowFunction::Large(function) => function.apply_text(&large_values(texts, numbers)),
            RowFunction::Interval => intervals::simple_pack([numbers[0], numbers[1], numbers[2]]),
            RowFunction::LargeInterval => intervals::simple_pack_large([numbers[0], numbers[1], numbers[2]]),
            RowFunction::Uuid => uuid::from_numbers([numbers[0], numbers[1]]).to_vec(),
            RowFunction::Json(change) => change.apply(texts),
            RowFunction::Position | RowFunction::Like(_) | RowFunction::Gcd | RowFunction::Levenshtein => unreachable!("the result is a number"),
        }
    }

    /// The same as a function of only the first text, if there are constants for all others. `None` as well if they are broken.
    pub fn with_constants(self, texts: &[Option<&[u8]>], numbers: &[i64]) -> Option<TextFunction> {
        Some(match self {
            RowFunction::Substring => TextFunction::Substring(Substring::between(numbers[0], (numbers[1] != RowFunction::NO_END).then_some(numbers[1]))),
            RowFunction::Repeat => TextFunction::Repeat(numbers[0].clamp(0, u32::MAX as i64) as u32),
            RowFunction::Position => TextFunction::Position(ConstantText::new(texts[0]?)),
            RowFunction::Replace => TextFunction::Replace(Replace::new(texts[0]?, texts[1]?)),
            RowFunction::Translate => TextFunction::Translate(Translate::new(texts[0]?, texts[1]?)),
            RowFunction::Split => TextFunction::Split { delimiter: ConstantText::new(texts[0]?), number: numbers[0] },
            RowFunction::Extreme { .. } | RowFunction::Large(_) | RowFunction::Json(_) | RowFunction::Interval | RowFunction::LargeInterval | RowFunction::Gcd | RowFunction::Levenshtein | RowFunction::Uuid | RowFunction::Part => return None,
            RowFunction::Like(like) => TextFunction::like(like.constant(&texts.iter().copied().collect::<Option<Vec<_>>>()?)),
            RowFunction::Regex(regex) => TextFunction::Regex(regex.regex(&texts.iter().copied().collect::<Option<Vec<_>>>()?).ok()?.into()),
            RowFunction::List { of, kind } => TextFunction::List(kind.with_constants(of, texts, numbers)?),
        })
    }

    /// See [`RowFn`].
    pub fn generate(self) -> Function {
        if let RowFunction::List { of, kind: ListRow::Make(count) } = self {
            return list::make_kernel(of, count);
        }
        if let RowFunction::List { of, kind: ListRow::Item } = self {
            return list::item_kernel(of);
        }
        if let RowFunction::Like(like) = self {
            return like.kernel();
        }
        if self == RowFunction::Levenshtein {
            return distance::kernel();
        }
        if let RowFunction::Json(change) = self {
            return json::change_kernel(change).unwrap_or_else(leaves_all_out);
        }
        if let RowFunction::Large(function) = self {
            return function.kernel().unwrap_or_else(leaves_all_out);
        }
        let mut builder = Builder::new();
        let f = &mut builder;
        let (values, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
        let strings = f.ldr_p(work, offset_of!(TextWork, strings));
        let strings = f.variable(strings);
        let done = f.label();
        f.branch_zero(left, done);
        let next = f.place_here();
        let texts: Vec<TextVars> = (0..self.texts()).map(|text| {
            let place = f.add_p_imm(values, text * size_of::<Bytes>());
            let (first, rest) = f.ldp_x(place, 0);
            TextVars { first: f.variable(first), rest: f.variable(rest), place: f.variable(place) }
        }).collect();
        let numbers: Vec<Var<X>> = (2 * self.texts()..self.width()).map(|word| {
            let number = f.ldr_x(values, word * size_of::<u64>());
            f.variable(number)
        }).collect();
        if self.stored() == ColumnType::Text {
            let [first, rest] = self.emit(f, &texts, &numbers, strings);
            f.stp_x(first, rest, out, 0);
        } else {
            let result = match self {
                RowFunction::List { of, kind } => kind.emit(f, of, &texts, &numbers),
                RowFunction::Gcd => divisor::emit(f, [numbers[0], numbers[1]]),
                _ => {
                    let needle = Needle::of(f, texts[1]);
                    find::position(f, &needle, texts[0])
                }
            };
            if self.stored() == ColumnType::Int32 { f.str_w(result, out, 0) } else { f.str_x(result, out, 0) }
        }
        for (pointer, by) in [(values, self.width() * size_of::<u64>()), (out, self.stored().width())] {
            let after = f.add_p_imm(pointer, by);
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, next);
        f.place(done);
        let ok = f.mov_x_imm(0);
        f.ret(ok);
        builder.finish()
    }

    fn emit(self, f: &mut Builder, texts: &[TextVars], numbers: &[Var<X>], strings: Var<P>) -> [Val<X>; 2] {
        match self {
            RowFunction::Substring => substring(f, texts[0], [numbers[0], numbers[1]]),
            RowFunction::Part => {
                let (start, len, zero) = (texts[0].start(f), length(f, texts[0].first), f.constant::<X>(0));
                let mut within = |place: Var<X>, most: Val<X>| {
                    let place = f.select_x(place, Cond::Gt, zero, place.fixed(), zero);
                    f.select_x(place, Cond::Below, most, place, most)
                };
                let to = within(numbers[1], len);
                let from = within(numbers[0], to);
                let (start, len) = (f.add_p(start, from), f.sub_x(to, from));
                super::text_at(f, len, start)
            }
            RowFunction::Repeat => pad::repeat(f, texts[0], numbers[0].fixed(), strings),
            RowFunction::Replace => {
                let [from, to] = [1, 2].map(|text| Needle::of(f, texts[text]));
                find::replace(f, texts[0], strings, &from, &to)
            }
            RowFunction::Translate => translate::emit(f, [texts[0], texts[1], texts[2]], strings),
            RowFunction::Split => {
                let delimiter = Needle::of(f, texts[1]);
                find::split(f, &delimiter, texts[0], PartNumber::Number(numbers[0]))
            }
            RowFunction::Extreme { largest } => {
                let [left, right] = [texts[0], texts[1]].map(|text| [text.first, text.rest]);
                let order = compare_texts(f, left, right);
                let (zero, one) = (f.constant::<X>(0), f.constant::<X>(1));
                let is_left = f.compare_x(order, if largest { Cond::Gt } else { Cond::Lt }, zero);
                // If one of them is null, it's the other one.
                let is_missing = f.sub_x(one, numbers[1]);
                let is_left = f.orr_x(is_left, is_missing);
                let is_left = f.and_x(is_left, numbers[0]);
                from_fn(|half| f.select_x(is_left, Cond::Ne, zero, left[half], right[half]))
            }
            RowFunction::List { of, kind } => kind.emit_text(f, of, texts, numbers, strings),
            RowFunction::Interval => intervals::pack(f, [numbers[0], numbers[1], numbers[2]], strings),
            RowFunction::LargeInterval => intervals::pack_large(f, [numbers[0], numbers[1], numbers[2]], strings),
            RowFunction::Uuid => uuid::emit(f, [numbers[0], numbers[1]], strings),
            RowFunction::Position | RowFunction::Like(_) | RowFunction::Regex(_) | RowFunction::Large(_) | RowFunction::Json(_) | RowFunction::Gcd | RowFunction::Levenshtein => {
                unreachable!("the result is a number, or it has a kernel of its own, or none")
            }
        }
    }
}

/// All values of a [`LargeFunction`].
fn large_values(texts: &[&[u8]], numbers: &[i64]) -> Vec<i128> {
    texts.iter().map(|text| large::from_bytes(text)).chain(numbers.iter().map(|number| *number as i128)).collect()
}

/// A kernel that can't do any row.
fn leaves_all_out() -> Function {
    let mut f = Builder::new();
    let (_, left, _, _) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    f.ret(left);
    f.finish()
}

/// The characters between two places, counted from 0. This starts new blocks.
fn substring(f: &mut Builder, text: TextVars, places: [Var<X>; 2]) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let (start, len) = (f.variable(start), f.variable(len));
    let zero = f.constant::<X>(0);
    let places = places.map(|place| {
        let place = f.select_x(place, Cond::Gt, zero, place.fixed(), zero);
        f.variable(place)
    });
    let no_end = f.constant::<X>(RowFunction::NO_END as u64);
    let (others, done) = (f.label(), f.label());
    // If all characters before both places have a single byte, these are the same in bytes.
    let last = f.select_x(places[1], Cond::Eq, no_end, places[0], places[1]);
    let matters = f.select_x(last, Cond::Below, len, last, len);
    let matters = f.variable(matters);
    branch_if_not_ascii(f, start.fixed(), matters, u64::MAX, others);
    let bytes = places.map(|place| {
        let byte = f.select_x(place, Cond::Below, len, place, len);
        f.variable(byte)
    });
    f.jump(done);

    f.place(others);
    let zero = f.mov_x_imm(0);
    let at = f.variable(zero);
    let more = f.sub_or_zero_x(places[1], places[0]);
    let more = f.variable(more);
    walk(f, start, len, at, places[0]);
    let from = f.get(at);
    f.set(bytes[0], from);
    walk(f, start, len, at, more);
    let to = f.get(at);
    f.set(bytes[1], to);
    f.place(done);
    part(f, start, bytes)
}
