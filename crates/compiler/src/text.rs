//! Strings, and functions of them. While a column is read, a kernel calculates a function for many strings at once.

mod like;
mod order;
mod search;

use crate::{Bounds, ColumnType, Type};
use backend::{B16, BitRange, Builder, Cond, D2, Function, Mask, P, Val, Var, X};
pub use like::Pattern;
pub use order::{CompareFn, End, TextList, TextRange, compare_columns, compare_with};
use like::is_continuation;
use std::{array::from_fn, fmt, ops::Range, sync::Arc};

/// A string the way generated code sees it: its length in 32 bits, and then all of its bytes with zeros after
/// them, or the first 4 bytes and the address of all of them.
///
/// It must be possible to read [`TEXT_SLACK`] bytes after the end of a string.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Text {
    pub first: u64,
    pub rest: u64,
}

/// The most bytes that a string can have without an address.
pub const SHORT_TEXT: usize = 12;

pub const TEXT_SLACK: usize = 64;

impl Text {
    /// It's only valid as long as the bytes are, if there are more than [`SHORT_TEXT`].
    pub fn new(bytes: &[u8]) -> Text {
        let number = |from: usize, to: usize| {
            let bytes = &bytes[from.min(bytes.len())..to.min(bytes.len())];
            bytes.iter().rev().fold(0, |number, byte| number << 8 | *byte as u64)
        };
        let len = u32::try_from(bytes.len()).expect("a string has less than 4 GB");
        let rest = if bytes.len() <= SHORT_TEXT { number(4, SHORT_TEXT) } else { bytes.as_ptr() as u64 };
        Text { first: number(0, 4) << 32 | len as u64, rest }
    }

    pub fn len(&self) -> usize {
        self.first as u32 as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the bytes are somewhere else.
    pub fn has_address(&self) -> bool {
        self.len() > SHORT_TEXT
    }

    /// # Safety
    /// If it has an address, there must be a string, for as long as the result is used.
    pub unsafe fn bytes(&self) -> &[u8] {
        let start = if self.has_address() { self.rest as *const u8 } else { (&raw const *self).cast::<u8>().wrapping_add(4) };
        unsafe { std::slice::from_raw_parts(start, self.len()) }
    }
}

/// Something about a single string that is a number.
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
    /// Any number, but always the same one for the same string.
    Hash,
    /// The first 8 bytes, with zeros after the end, as a number that has the same order.
    Prefix,
}

/// Takes strings, how many there are, and where to write the results. Always returns 0. It must be possible to read
/// [`TEXT_SLACK`] bytes after the last [`Text`].
pub type TextFn = unsafe extern "C" fn(*const Text, usize, *mut u8) -> u64;

const HASH_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// Without the sign, the order of numbers is the one of their bits.
const SIGN: u64 = 1 << 63;

impl TextFunction {
    pub fn ty(&self) -> Type {
        match self {
            TextFunction::Equals(_) | TextFunction::Within(_) | TextFunction::In(_) | TextFunction::Like(_) => Type::Boolean,
            TextFunction::Hash => Type::Int32,
            TextFunction::Length | TextFunction::Characters | TextFunction::Prefix => Type::Int64,
        }
    }

    /// How the results are stored.
    pub fn stored(&self) -> ColumnType {
        if self.bounds().is_narrow() { ColumnType::Int32 } else { ColumnType::Int64 }
    }

    pub fn bounds(&self) -> Bounds {
        match self {
            TextFunction::Like(pattern) if pattern.matches_all() => Bounds::constant(1),
            TextFunction::Equals(_) | TextFunction::Within(_) | TextFunction::In(_) | TextFunction::Like(_) => Type::Boolean.limits(),
            TextFunction::Length | TextFunction::Characters => Bounds::new(0, i32::MAX as i64),
            TextFunction::Hash => Type::Int32.limits(),
            TextFunction::Prefix => Bounds::ANY,
        }
    }

    /// A simple version, for tests.
    pub fn apply(&self, text: &[u8]) -> i64 {
        // Little-endian.
        let word = |from: usize| from_fn(|i| text.get(from + i).copied().unwrap_or(0));
        match self {
            TextFunction::Equals(other) => (**other == *text) as i64,
            TextFunction::Within(range) => range.contains(text) as i64,
            TextFunction::In(list) => list.contains(text) as i64,
            TextFunction::Like(pattern) => pattern.matches(text) as i64,
            TextFunction::Length => text.len() as i64,
            TextFunction::Characters => text.iter().filter(|byte| !is_continuation(**byte)).count() as i64,
            TextFunction::Hash => {
                let Text { first, rest } = Text::new(text);
                let mut words = vec![first];
                if text.len() <= SHORT_TEXT {
                    words.push(rest);
                } else {
                    let starts = (0..text.len() - 8).step_by(8).chain([text.len() - 8]);
                    words.extend(starts.map(|from| u64::from_le_bytes(word(from))));
                }
                let mixed = words.into_iter().fold(0, |hash: u64, word| {
                    let hash = (hash ^ word).wrapping_mul(HASH_MULTIPLIER);
                    hash ^ hash >> 32
                });
                mixed.wrapping_mul(HASH_MULTIPLIER) as i64 >> 32
            }
            TextFunction::Prefix => (u64::from_be_bytes(word(0)) ^ SIGN) as i64,
        }
    }

    /// The kernel that calculates it for many strings.
    pub fn generate(&self) -> Function {
        let mut f = Builder::new();
        let (input, left, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
        let done = f.label();
        f.branch_zero(left, done);
        let start = f.place_here();
        let (first, rest) = f.ldp_x(input, 0);
        let (first, rest) = (f.variable(first), f.variable(rest));
        let result = self.emit(&mut f, TextVars { first, rest, place: input });
        match self.stored() {
            ColumnType::Int32 => f.str_w(result, out, 0),
            ColumnType::Int64 => f.str_x(result, out, 0),
            ColumnType::Text => unreachable!("results are numbers"),
        }
        for (pointer, by) in [(input, size_of::<Text>()), (out, self.stored().width())] {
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

    /// Emits the calculation for a single string. This can start new blocks. The constants in the function have to
    /// exist for as long as the code does.
    pub fn emit(&self, f: &mut Builder, text: TextVars) -> Val<X> {
        let TextVars { first, rest, .. } = text;
        match self {
            TextFunction::Equals(text) => equals(f, first, rest, text),
            TextFunction::Within(range) => range.emit(f, text),
            TextFunction::In(list) => list.emit(f, text),
            TextFunction::Like(pattern) => search::matches(f, text, pattern),
            TextFunction::Length => length(f, first),
            TextFunction::Characters => characters(f, first, rest),
            TextFunction::Hash => hash(f, first, rest),
            TextFunction::Prefix => prefix(f, first, rest),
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
            TextFunction::Length | TextFunction::Characters | TextFunction::Hash | TextFunction::Prefix => None,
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
        parts.into_iter().map(|part| part.as_ptr() as usize..part.as_ptr() as usize + part.len()).collect()
    }
}

/// A string in generated code, as the two numbers of a [`Text`].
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
/// rest doesn't have to be loaded.
fn equals(f: &mut Builder, first: Var<X>, rest: Var<X>, text: &Arc<[u8]>) -> Val<X> {
    let expected = Text::new(text);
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

/// Counts the first bytes of all characters, 16 bytes at a time.
fn characters(f: &mut Builder, first: Var<X>, rest: Var<X>) -> Val<X> {
    // As signed numbers, all others are up to this one.
    let last_other = f.constant::<B16>([0xbf; 16]);
    let count = |f: &mut Builder, bytes: Val<B16>, matters: Option<Val<B16>>| {
        let mut firsts = f.cmgt_16b(bytes, last_other);
        if let Some(matters) = matters {
            firsts = f.and(firsts, matters);
        }
        let firsts = f.ushr_16b(firsts, 7);
        let sum = f.uaddlv_16b(firsts);
        f.fmov_x_d(sum)
    };
    // If it's short, the string is in there after its length, and has zeros after it.
    let len = length(f, first);
    let len = f.variable(len);
    let bytes = f.fmov_d_x(first);
    let bytes = f.ins_high(bytes.cast(), rest);
    let all = count(f, bytes.cast(), None);
    let unused = f.constant::<X>(16);
    let unused = f.sub_x(unused, len);
    let all = f.sub_x(all, unused);
    let all = f.variable(all);
    let done = f.label();
    f.branch_x_imm(len, Cond::BelowEq, SHORT_TEXT, done);

    let start = address(f, rest);
    let start = f.variable(start);
    let zero = f.mov_x_imm(0);
    f.set(all, zero);
    let left = f.get(len);
    let left = f.variable(left);
    let (next, end) = (f.label(), f.label());
    f.place(next);
    f.branch_x_imm(left, Cond::Below, 16, end);
    let bytes = f.ldr_q(start, 0);
    let more = count(f, bytes.cast(), None);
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
    let more = count(f, bytes.cast(), Some(matters));
    let more = f.add_x(all, more);
    f.set(all, more);
    f.place(done);
    f.get(all)
}

fn hash(f: &mut Builder, first: Var<X>, rest: Var<X>) -> Val<X> {
    let multiplier = f.constant::<X>(HASH_MULTIPLIER);
    let done = f.label();
    let mix = |f: &mut Builder, hash: Option<Var<X>>, word: Val<X>| {
        let input = hash.map_or(word, |hash| f.eor_x(hash, word));
        let product = f.mul_x(input, multiplier);
        let high = f.lsr_x(product, 32);
        f.eor_x(product, high)
    };
    let mixed = mix(f, None, first.fixed());
    let mixed = f.variable(mixed);
    let len = length(f, first);
    let len = f.variable(len);
    let last = f.variable(rest.fixed());
    f.branch_x_imm(len, Cond::BelowEq, SHORT_TEXT, done);

    // All words before the last 8 bytes, and then these.
    let start = address(f, rest);
    let at = f.variable(start);
    let left = f.sub_x_imm(len, 8);
    let end = f.add_p(start, left);
    let end = f.variable(end);
    let left = f.variable(left);
    let next = f.place_here();
    let word = f.ldr_x(at, 0);
    let more = mix(f, Some(mixed), word);
    f.set(mixed, more);
    let after = f.add_p_imm(at, 8);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 8);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
    let word = f.ldr_x(end, 0);
    f.set(last, word);

    f.place(done);
    let mixed = mix(f, Some(mixed), last.fixed());
    let hash = f.mul_x(mixed, multiplier);
    f.asr_x(hash, 32)
}

fn prefix(f: &mut Builder, first: Var<X>, rest: Var<X>) -> Val<X> {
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
            TextFunction::Hash => write!(f, "Hash"),
            TextFunction::Prefix => write!(f, "Prefix"),
        }
    }
}
