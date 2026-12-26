//! Functions that look for one string within another: `position`, `split_part` and `replace`.
//!
//! As for [`LIKE`](super::search), two of its bytes are compared at 64 places at once, and then all of them where both are right:
//!
//! ```text
//! next 64 places → where both bytes are right → is it the whole string? → a match
//!       ↑                       ↑    no ↓                                    ↓
//!       └──── no more places ───┴───────┴────────────────────────────────────┘
//! ```

use super::{
    ConstantText, SHORT_TEXT, TextVars, characters_at, length,
    new::NewString,
    search::{BLOCK, differs, places, share_of_byte},
    substring::part,
};
use crate::generate::{branch_if_any, first_bytes};
use backend::{B16, Builder, Cond, D2, Label, P, Q, Val, Var, X};
use std::array::from_fn;

/// What to look for.
#[derive(Clone)]
pub enum Needle {
    /// It has to exist for as long as the code does.
    Constant(ConstantText),
    Text { start: Var<P>, len: Var<X> },
}

impl Needle {
    /// Of a string in generated code.
    pub fn of(f: &mut Builder, text: TextVars) -> Needle {
        let (start, len) = (text.start(f), length(f, text.first));
        Needle::Text { start: f.variable(start), len: f.variable(len) }
    }

    fn len(&self, f: &mut Builder) -> Val<X> {
        match self {
            Needle::Constant(text) => f.constant(text.bytes().len() as u64),
            Needle::Text { len, .. } => len.fixed(),
        }
    }

    /// Jumps if it's not what's at this place. It's certain that the right bytes are at those that were compared before.
    fn compare(&self, f: &mut Builder, at: Val<P>, to: Label) {
        match self {
            Needle::Constant(text) => {
                let bytes = text.bytes();
                if bytes.len() > 2 {
                    let different = differs(f, at, bytes, &vec![0; bytes.len()]);
                    f.branch_not_zero(different, to);
                }
            }
            Needle::Text { start, len } => {
                let same = f.label();
                let (at, start, left) = (f.variable(at), f.get(*start), f.get(*len));
                let (start, left) = (f.variable(start), f.variable(left));
                f.branch_x_imm(left, Cond::BelowEq, 2, same);
                let (next, last) = (f.label(), f.label());
                f.place(next);
                let sides = [at, start].map(|side| f.ldr_q(side, 0));
                let different = f.eor::<Q>(sides[0], sides[1]);
                f.branch_x_imm(left, Cond::BelowEq, 16, last);
                branch_if_any(f, different, to);
                for side in [at, start] {
                    let after = f.add_p_imm(side, 16);
                    f.set(side, after);
                }
                let fewer = f.sub_x_imm(left, 16);
                f.set(left, fewer);
                f.jump(next);
                f.place(last);
                let sides = [at, start].map(|side| f.ldr_q(side, 0));
                let different = f.eor::<Q>(sides[0], sides[1]);
                let [inside] = first_bytes(f, left);
                let different = f.and::<Q>(different, inside);
                branch_if_any(f, different, to);
                f.place(same);
            }
        }
    }
}

/// Which two bytes of a string to look for: those that should be the rarest ones.
fn rarest(bytes: &[u8]) -> Vec<usize> {
    let mut places: Vec<usize> = (0..bytes.len()).collect();
    places.sort_by_key(|place| share_of_byte(bytes[*place]));
    places.truncate(2);
    places
}

/// Emits a loop over all places in a string where the needle is, from the first one on. They don't overlap. `found` gets the place in bytes, and
/// has to jump somewhere else, or on to the next one. After the last one, the code goes on here. If the needle is empty, it's nowhere.
pub fn each_match(f: &mut Builder, needle: &Needle, start: Var<P>, len: Var<X>, found: impl FnOnce(&mut Builder, Var<X>, Label)) {
    let end = f.label();
    // The bytes to compare, and how far each of them is from the start of the needle.
    let probes: Vec<(Val<X>, Val<B16>)> = match needle {
        Needle::Constant(text) => {
            if text.bytes().is_empty() {
                return f.place(end);
            }
            let probe = |place: usize| (f.constant::<X>(place as u64), f.constant::<B16>([text.bytes()[place]; 16]));
            rarest(text.bytes()).into_iter().map(probe).collect()
        }
        Needle::Text { start, len } => {
            f.branch_zero(*len, end);
            let last = f.sub_x_imm(*len, 1);
            let last = f.variable(last);
            let at = f.add_p(*start, last);
            let bytes = [f.ld1r_16b(*start), f.ld1r_16b(at)].map(|byte| f.variable(byte));
            vec![(f.constant::<X>(0), bytes[0].fixed()), (last.fixed(), bytes[1].fixed())]
        }
    };
    let size = needle.len(f);
    let limit = f.sub_x(len, size);
    let limit = f.variable(limit);
    f.branch_x_imm(limit, Cond::Lt, 0, end);
    let zero = f.mov_x_imm(0);
    // The first of the places that are compared at once, and where the last match has ended.
    let (at, after) = (f.variable(zero), f.variable(zero));
    let can_overlap = !matches!(needle, Needle::Constant(text) if text.bytes().len() == 1);

    let (candidate, next_block) = (f.label(), f.label());
    let block = f.place_here();
    let from = f.add_p(start, at);
    let hits: Vec<[Val<B16>; BLOCK / 16]> = probes.iter().map(|(offset, byte)| {
        let from = f.add_p(from, *offset);
        let [(a, b), (c, d)] = [0, 32].map(|offset| f.ldp_q(from, offset));
        [a, b, c, d].map(|bytes| f.cmeq_16b(bytes.cast(), *byte))
    }).collect();
    let hits = hits.into_iter().reduce(|a, b| from_fn(|i| f.and(a[i], b[i]))).expect("there's at least one byte");
    let any = hits.into_iter().reduce(|a, b| f.orr(a, b)).expect("there are several");
    // The sum of both halves is only 0 if they are.
    let any = f.addp_d(any.cast::<D2>());
    let any = f.fmov_x_d(any);
    f.branch_zero(any, next_block);
    let left = places(f, hits);
    let left = f.variable(left);

    f.place(candidate);
    f.branch_zero(left, next_block);
    let first = f.trailing_zeros_x(left);
    let place = f.add_x(at, first);
    let place = f.variable(place);
    let fewer = f.sub_x_imm(left, 1);
    let fewer = f.and_x(left, fewer);
    f.set(left, fewer);
    f.branch_x(place, Cond::Gt, limit, end);
    if can_overlap {
        f.branch_x(place, Cond::Below, after, candidate);
        let from = f.add_p(start, place);
        needle.compare(f, from, candidate);
        let size = needle.len(f);
        let past = f.add_x(place, size);
        f.set(after, past);
    }
    found(f, place, candidate);

    f.place(next_block);
    let next = f.add_x_imm(at, BLOCK);
    f.set(at, next);
    f.branch_x(at, Cond::Le, limit, block);
    f.place(end);
}

/// `position`: the number of the character where the needle starts, counted from 1. 0 if it's nowhere, and 1 if it's empty.
pub fn position(f: &mut Builder, needle: &Needle, text: TextVars) -> Val<X> {
    let (start, len) = (text.start(f), length(f, text.first));
    let (start, len) = (f.variable(start), f.variable(len));
    let (size, zero) = (needle.len(f), f.constant::<X>(0));
    let is_empty = f.compare_x(size, Cond::Eq, zero);
    let result = f.variable(is_empty);
    let done = f.label();
    each_match(f, needle, start, len, |f, place, _| {
        let before = characters_at(f, start.fixed(), place.fixed());
        let number = f.add_x_imm(before, 1);
        f.set(result, number);
        f.jump(done);
    });
    f.place(done);
    f.get(result)
}

/// A simple version.
pub fn simple_position(needle: &[u8], text: &[u8]) -> usize {
    let place = (0..=text.len()).find(|at| text[*at..].starts_with(needle));
    place.map_or(0, |place| text[..place].iter().filter(|byte| !super::is_continuation(**byte)).count() + 1)
}

/// Which part of a string `split_part` returns, counted from 1, or from the end if it's negative.
#[derive(Clone, Copy)]
pub enum PartNumber {
    Constant(i64),
    Number(Var<X>),
}

/// `split_part`: what's between two needles, or before the first and after the last one. It's empty if there are fewer parts.
pub fn split(f: &mut Builder, delimiter: &Needle, text: TextVars, number: PartNumber) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let (start, len) = (f.variable(start), f.variable(len));
    // How many parts end before the right one does.
    let left = match number {
        PartNumber::Constant(number) => f.constant::<X>(number as u64),
        PartNumber::Number(number) => number.fixed(),
    };
    let left = f.variable(left);
    let is_from_start = f.label();
    if !matches!(number, PartNumber::Constant(1..)) {
        // From the end, the number depends on how many parts there are.
        f.branch_x_imm(left, Cond::Gt, 0, is_from_start);
        let more = f.add_x_imm(left, 2);
        f.set(left, more);
        each_match(f, delimiter, start, len, |f, _, next| {
            let more = f.add_x_imm(left, 1);
            f.set(left, more);
            f.jump(next);
        });
    }
    f.place(is_from_start);
    let (zero, end) = (f.mov_x_imm(0), f.get(len));
    let (from, to) = (f.variable(zero), f.variable(end));
    let (done, none) = (f.label(), f.label());
    f.branch_x_imm(left, Cond::Le, 0, none);
    each_match(f, delimiter, start, len, |f, place, next| {
        let is_other = f.label();
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, is_other);
        let end = f.get(place);
        f.set(to, end);
        f.jump(done);
        f.place(is_other);
        let size = delimiter.len(f);
        let after = f.add_x(place, size);
        f.set(from, after);
        f.jump(next);
    });
    // The last part has no delimiter after it.
    f.branch_x_imm(left, Cond::Eq, 1, done);
    f.place(none);
    let end = f.get(len);
    f.set(from, end);
    f.place(done);
    part(f, start, [from, to])
}

/// A simple version.
pub fn simple_split<'a>(delimiter: &[u8], text: &'a [u8], number: i64) -> &'a [u8] {
    let mut parts = vec![];
    let mut rest = text;
    while !delimiter.is_empty() && let Some(place) = (0..rest.len()).find(|at| rest[*at..].starts_with(delimiter)) {
        parts.push(&rest[..place]);
        rest = &rest[place + delimiter.len()..];
    }
    parts.push(rest);
    let place = if number < 0 { parts.len() as i64 + number } else { number - 1 };
    usize::try_from(place).ok().and_then(|place| parts.get(place)).copied().unwrap_or(b"")
}

/// `replace` for all places where the needle is. The result is the same string if it's nowhere.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Replace {
    from: ConstantText,
    to: ConstantText,
}

impl Replace {
    pub fn new(from: &[u8], to: &[u8]) -> Replace {
        Replace { from: ConstantText::new(from), to: ConstantText::new(to) }
    }

    pub fn apply(&self, text: &[u8]) -> Vec<u8> {
        simple_replace(text, self.from.bytes(), self.to.bytes())
    }

    /// How many bytes the new string of one with this length can have.
    pub fn longest(&self, len: usize) -> usize {
        longest_replaced(len, self.from.bytes().len(), self.to.bytes().len())
    }

    pub fn memory(&self) -> [std::ops::Range<usize>; 2] {
        [&self.from, &self.to].map(ConstantText::memory)
    }

    /// Emits it for a single string. This starts new blocks. New strings go to `strings`, which moves on.
    pub fn emit(&self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        match (self.from.bytes(), self.to.bytes()) {
            (&[from], &[to]) => replace_byte(f, text, strings, from, to),
            _ => replace(f, text, strings, &Needle::Constant(self.from.clone()), &Needle::Constant(self.to.clone())),
        }
    }
}

impl std::fmt::Debug for Replace {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Replace({:?}, {:?})", self.from, self.to)
    }
}

pub fn longest_replaced(len: usize, from: usize, to: usize) -> usize {
    len + len.checked_div(from).unwrap_or(0) * to.saturating_sub(from)
}

/// A simple version.
pub fn simple_replace(text: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let (mut result, mut at) = (vec![], 0);
    while at < text.len() {
        if !from.is_empty() && text[at..].starts_with(from) {
            result.extend(to);
            at += from.len();
        } else {
            result.push(text[at]);
            at += 1;
        }
    }
    result
}

/// See [`Replace`].
pub fn replace(f: &mut Builder, text: TextVars, strings: Var<P>, from: &Needle, to: &Needle) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let (start, len) = (f.variable(start), f.variable(len));
    let result = [text.first, text.rest].map(|number| {
        let number = f.get(number);
        f.variable(number)
    });
    let new = NewString::new(f, strings);
    // Up to where everything is in the new string.
    let zero = f.mov_x_imm(0);
    let done = f.variable(zero);
    each_match(f, from, start, len, |f, place, next| {
        let (at, size) = (f.add_p(start, done), f.sub_x(place, done));
        new.append(f, at, size);
        match to {
            Needle::Constant(text) => new.append_constant(f, text),
            Needle::Text { start, len } => new.append(f, start.fixed(), len.fixed()),
        }
        let size = from.len(f);
        let after = f.add_x(place, size);
        f.set(done, after);
        f.jump(next);
    });
    // Each match has at least one byte.
    let is_same = f.label();
    f.branch_zero(done, is_same);
    let (at, size) = (f.add_p(start, done), f.sub_x(len, done));
    new.append(f, at, size);
    let numbers = new.finish(f);
    result.iter().zip(numbers).for_each(|(number, new)| f.set(*number, new));
    f.place(is_same);
    result.map(|number| f.get(number))
}

/// The same for a single byte that becomes another one. Then nothing moves, and there's nothing to search for.
fn replace_byte(f: &mut Builder, text: TextVars, strings: Var<P>, from: u8, to: u8) -> [Val<X>; 2] {
    let (from, bits) = (f.constant::<B16>([from; 16]), f.constant::<B16>([from ^ to; 16]));
    let changes = |f: &mut Builder, bytes: Val<B16>| {
        let found = f.cmeq_16b(bytes, from);
        f.and::<B16>(found, bits)
    };
    let (long, done) = (f.label(), f.label());
    let len = length(f, text.first);
    let len = f.variable(len);
    let result: [Var<X>; 2] = from_fn(|_| f.uninitialized());
    f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);
    // Its bytes come after the length, and what's after the end stays as it is.
    let bytes = f.fmov_d_x(text.first);
    let bytes: Val<B16> = f.ins_high(bytes.cast(), text.rest).cast();
    let numbers = f.constant::<B16>(from_fn(|i| (i as u8).wrapping_sub(4)));
    let count = f.dup_16b(len);
    let inside = f.cmhi_16b(count, numbers);
    let bits = changes(f, bytes);
    let bits = f.and::<B16>(bits, inside);
    let new = f.eor::<B16>(bytes, bits);
    let numbers = [f.fmov_x_d(new.cast()), f.umov_x_high(new.cast::<D2>())];
    result.iter().zip(numbers).for_each(|(result, number)| f.set(*result, number));
    f.jump(done);

    f.place(long);
    let start = super::address(f, text.rest);
    let (at, to, left) = (f.variable(start), f.get(strings), f.get(len));
    let (to, left) = (f.variable(to), f.variable(left));
    let next = f.place_here();
    let bytes = f.ldr_q(at, 0).cast();
    let bits = changes(f, bytes);
    let new = f.eor::<B16>(bytes, bits);
    f.str_q(new.cast::<Q>(), to, 0);
    for pointer in [at, to] {
        let after = f.add_p_imm(pointer, 16);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
    let first = f.ldr_w(strings, 0);
    let first = f.add_x_lsl(len, first, 32);
    let zero = f.constant::<P>(0);
    let rest = f.distance(strings, zero);
    result.iter().zip([first, rest]).for_each(|(result, number)| f.set(*result, number));
    let after = f.add_p(strings, len);
    f.set(strings, after);
    f.place(done);
    result.map(|number| f.get(number))
}
