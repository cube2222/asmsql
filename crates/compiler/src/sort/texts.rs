//! Sorting by strings. Rows with the same first bytes are compared by the next ones, starting where not all of them are
//! the same anymore.

use super::{Loop, SortState, number, pointer};
use crate::{Bytes, KeyText, Order, SHORT_TEXT};
use backend::{BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::{cmp::Ordering, mem::offset_of};

/// A part of the key of a row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    /// It starts at [`Place::START`].
    Word(usize),
    /// A string, by its position in [`Order::texts`], from this byte on.
    Text { number: usize, depth: usize },
}

/// The next 7 bytes of a string as a number with the same order, and after them how many bytes are left from there on, or
/// 8 if it's more than 7. So if these are the same, and it's less than 8, then so are the strings.
pub fn string_word(text: &[u8], from: usize) -> u64 {
    let left = text.len() - from;
    let byte = |i: usize| text.get(from + i).copied().unwrap_or(0) as u64;
    (0..7).fold(0, |word, i| word << 8 | byte(i)) << 8 | left.min(8) as u64
}

impl Place {
    pub const START: Place = Place::Word(0);
}

impl Order {
    /// Compares the keys of two rows that are the same before this place, without any generated code.
    ///
    /// # Safety
    /// Their strings have to exist.
    pub unsafe fn compare(&self, from: Place, a: &[i64], b: &[i64]) -> Ordering {
        let mut place = Some(from);
        while let Some(at) = place {
            let order = match at {
                Place::Word(word) => {
                    let [a, b] = [a, b].map(|row| row[word] as u64 & self.mask(word));
                    a.cmp(&b)
                }
                Place::Text { number, .. } => {
                    let KeyText { at, descending, .. } = self.texts[number];
                    let [a, b] = [a, b].map(|row| Bytes { first: row[at] as u64, rest: row[at + 1] as u64 });
                    let order = unsafe { a.bytes().cmp(b.bytes()) };
                    if descending { order.reverse() } else { order }
                }
            };
            if order.is_ne() {
                return order;
            }
            place = self.after(at);
        }
        Ordering::Equal
    }

    fn key_words(&self) -> usize {
        self.key_bits.div_ceil(64)
    }

    /// What decides about rows where everything up to this word or string is the same.
    pub fn after(&self, place: Place) -> Option<Place> {
        let word = match place {
            Place::Word(word) => word + 1,
            Place::Text { number, .. } => self.texts[number].after,
        };
        if let Place::Word(_) = place
            && let Some(number) = self.texts.iter().position(|text| text.after == word)
        {
            return Some(Place::Text { number, depth: 0 });
        }
        (word < self.key_words()).then_some(Place::Word(word))
    }

    /// The same for rows that also have this word at a place. If that's in a string, it's a [`string_word`], or the opposite.
    pub fn after_word(&self, place: Place, word: u64) -> Option<Place> {
        if let Place::Text { number, depth } = place {
            let word = if self.texts[number].descending { !word } else { word };
            if word & 0xff == 8 {
                return Some(Place::Text { number, depth: depth + 7 });
            }
        }
        self.after(place)
    }

    /// The bits of a word that belong to the key.
    pub fn mask(&self, word: usize) -> u64 {
        let ignored = ((word + 1) * 64).saturating_sub(self.key_bits);
        u64::MAX << ignored
    }
}

/// A string of a row.
#[derive(Clone, Copy)]
pub struct StringVars {
    pub start: Var<P>,
    pub len: Var<X>,
}

const LENGTH: Mask = Mask(BitRange { start: 0, len: 32 });

impl StringVars {
    /// Where its bytes are, also if they are in the row.
    pub fn load(f: &mut Builder, row: impl backend::Argument<P>, at: Var<X>) -> StringVars {
        let place = f.add_p(row, at);
        let (first, rest) = f.ldp_x(place, 0);
        let len = f.and_x_imm(first, LENGTH);
        let zero = f.constant::<P>(0);
        let (inside, outside) = (f.add_p_imm(place, 4), f.add_p(zero, rest));
        let most = f.constant::<X>(SHORT_TEXT as u64);
        let start = f.select_p(len, Cond::BelowEq, most, inside, outside);
        StringVars { start: f.variable(start), len: f.variable(len) }
    }

    /// See [`string_word`]. It must have this many bytes.
    pub fn word(self, f: &mut Builder, from: Var<X>) -> Val<X> {
        let most = f.constant::<X>(8);
        let left = f.sub_x(self.len, from);
        let left = f.select_x(left, Cond::Below, most, left, most);
        // 7 if it's 8.
        let extra = f.lsr_x(left, 3);
        let bytes = f.sub_x(left, extra);
        let bits = f.lsl_x(bytes, 3);
        let ignored = f.constant::<X>(u64::MAX >> 8);
        let ignored = f.lsr_x_by(ignored, bits);
        let word = f.ldr_x_byte(self.start, from);
        let word = f.rev_x(word);
        let word = f.lsr_x(word, 8);
        let ignored = f.and_x(word, ignored);
        let word = f.sub_x(word, ignored);
        f.add_x_lsl(left, word, 8)
    }
}

/// Finds the first byte that differs in two strings, given that all before `at` are the same. Continues with `at` set to
/// that, or to `end`, if it's not before that. It must be possible to read 8 bytes after the end.
pub fn find_difference(f: &mut Builder, starts: [Var<P>; 2], at: Var<X>, end: Var<X>) {
    let (next, different, too_far, done) = (f.label(), f.label(), f.label(), f.label());
    f.place(next);
    f.branch_x(at, Cond::AboveEq, end, too_far);
    let words = starts.map(|start| f.ldr_x_byte(start, at));
    let bits = f.eor_x(words[0], words[1]);
    let bits = f.variable(bits);
    f.branch_not_zero(bits, different);
    let after = f.add_x_imm(at, 8);
    f.set(at, after);
    f.jump(next);
    f.place(different);
    let same = f.trailing_zeros_x(bits);
    let same = f.lsr_x(same, 3);
    let same = f.add_x(at, same);
    f.set(at, same);
    f.branch_x(at, Cond::Below, end, done);
    f.place(too_far);
    let last = f.get(end);
    f.set(at, last);
    f.place(done);
}

/// Continues at one of these if the first string is smaller or larger, or else here. Their first bytes are known to be the
/// same, and `at` is how many.
fn branch_on_order(f: &mut Builder, [a, b]: [StringVars; 2], at: Var<X>, smaller: Label, larger: Label) {
    let shorter = f.select_x(a.len, Cond::Below, b.len, a.len, b.len);
    let shorter = f.variable(shorter);
    find_difference(f, [a.start, b.start], at, shorter);
    let ends = f.label();
    f.branch_x(at, Cond::Eq, shorter, ends);
    let bytes = [a, b].map(|text| f.ldrb_at(text.start, at));
    f.branch_x(bytes[0], Cond::Below, bytes[1], smaller);
    f.jump(larger);
    f.place(ends);
    f.branch_x(a.len, Cond::Below, b.len, smaller);
    f.branch_x(a.len, Cond::Above, b.len, larger);
}

/// The row or pair that comes a bit later, or near the end, the current one. Strings are all over the memory, so it takes a
/// while to get them.
pub fn ahead(f: &mut Builder, row: Var<P>, left: Var<X>, size: usize) -> Val<P> {
    const ROWS: usize = 12;
    let (rows, later) = (f.constant::<X>(ROWS as u64), f.add_bytes(row, ROWS * size));
    f.select_p(left, Cond::Above, rows, later, row)
}

/// Prefetches the bytes of a string from one on, given where its two numbers are. If they are in there already, this must
/// not try to use them as an address, because looking for one that doesn't exist takes long.
pub fn prefetch(f: &mut Builder, place: Val<P>, from: Val<X>) {
    let (first, rest) = f.ldp_x(place, 0);
    let len = f.and_x_imm(first, LENGTH);
    let (most, zero) = (f.constant::<X>(SHORT_TEXT as u64), f.constant::<P>(0));
    let outside = f.add_p(zero, rest);
    let start = f.select_p(len, Cond::Above, most, outside, place);
    let at = f.add_p(start, from);
    f.prefetch(at, 0);
}

pub fn load_texts() -> Function {
    const PAIR: usize = 16;
    let mut f = Builder::new();
    let (first, count, state) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let text = number(&mut f, state, offset_of!(SortState, text));
    let depth = number(&mut f, state, offset_of!(SortState, depth));
    let flip = number(&mut f, state, offset_of!(SortState, flip));
    // All of them are compared with this one.
    let row = f.ldr_p(first, 8);
    let other = StringVars::load(&mut f, row, text);
    let same = f.get(other.len);
    let same = f.variable(same);

    let pair = f.get(first);
    let pair = f.variable(pair);
    let left = f.get(count);
    let left = f.variable(left);
    let (next, found) = (f.label(), f.label());
    let start = f.place_here();
    let later = ahead(&mut f, pair, left, PAIR);
    let row = f.ldr_p(later, 8);
    let place = f.add_p(row, text);
    prefetch(&mut f, place, depth.fixed());
    let row = f.ldr_p(pair, 8);
    let string = StringVars::load(&mut f, row, text);
    let shorter = f.select_x(string.len, Cond::Below, same, string.len, same);
    f.set(same, shorter);
    // Rows often have the same string from a dictionary.
    let distance = f.distance(string.start, other.start);
    f.branch_zero(distance, next);
    let at = f.get(depth);
    let at = f.variable(at);
    find_difference(&mut f, [string.start, other.start], at, same);
    let at = f.get(at);
    f.set(same, at);
    f.branch_x(same, Cond::BelowEq, depth, found);
    f.place(next);
    advance(&mut f, pair, left, PAIR);
    f.branch_not_zero(left, start);
    f.place(found);

    let again = f.get(first);
    f.set(pair, again);
    let again = f.get(count);
    f.set(left, again);
    let start = f.place_here();
    let row = f.ldr_p(pair, 8);
    let string = StringVars::load(&mut f, row, text);
    let word = string.word(&mut f, same);
    let word = f.eor_x(word, flip);
    f.str_x(word, pair, 0);
    advance(&mut f, pair, left, PAIR);
    f.branch_not_zero(left, start);
    let same = f.get(same);
    f.ret(same);
    f.finish()
}

/// To the next row, or pair.
fn advance(f: &mut Builder, row: Var<P>, left: Var<X>, size: usize) {
    let next = f.add_bytes(row, size);
    f.set(row, next);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
}

pub fn insert_texts(descending: bool) -> Function {
    const PAIR: usize = 16;
    let (mut l, (text, depth, first)) = Loop::new(|f, state| {
        let first = f.ldr_p(state, offset_of!(SortState, output));
        (number(f, state, offset_of!(SortState, text)), number(f, state, offset_of!(SortState, depth)), f.variable(first))
    });
    let f = &mut l.f;
    let row = f.ldr_p(l.row, 8);
    let row = f.variable(row);
    let string = StringVars::load(f, row, text);
    let place = f.get(l.row);
    let place = f.variable(place);
    let (move_up, found) = (f.label(), f.label());
    let compare = f.place_here();
    let distance = f.distance(place, first);
    f.branch_zero(distance, found);
    let before = f.sub_p_imm(place, PAIR);
    let before = f.ldr_p(before, 8);
    let before = f.variable(before);
    let other = StringVars::load(f, before, text);
    let at = f.get(depth);
    let at = f.variable(at);
    let (smaller, larger) = if descending { (found, move_up) } else { (move_up, found) };
    branch_on_order(f, [string, other], at, smaller, larger);
    f.jump(found);
    f.place(move_up);
    f.str_p(before, place, 8);
    let up = f.sub_p_imm(place, PAIR);
    f.set(place, up);
    f.jump(compare);
    f.place(found);
    // The words are the same everywhere.
    f.str_p(row, place, 8);
    l.next(2);
    l.finish()
}

pub fn copy_texts(words: usize) -> Function {
    let (mut l, (text, to, end, count)) = Loop::new(|f, state| {
        let none = f.mov_x_imm(0);
        (
            number(f, state, offset_of!(SortState, text)),
            pointer(f, state, offset_of!(SortState, copies)),
            pointer(f, state, offset_of!(SortState, copies_end)),
            f.variable(none),
        )
    });
    let f = &mut l.f;
    let (next, full) = (f.label(), f.label());
    let place = f.add_p(l.row, text);
    let place = f.variable(place);
    let (first, rest) = f.ldp_x(place, 0);
    let len = f.and_x_imm(first, LENGTH);
    let len = f.variable(len);
    let zero = f.constant::<P>(0);
    let from = f.add_p(zero, rest);
    let from = f.variable(from);
    f.branch_x_imm(len, Cond::BelowEq, SHORT_TEXT, next);
    let room = f.distance(end, to);
    f.branch_x(room, Cond::Below, len, full);
    f.str_p(to, place, 8);
    let zero = f.mov_x_imm(0);
    let at = f.variable(zero);
    let more = f.place_here();
    let (source, target) = (f.add_p(from, at), f.add_p(to, at));
    let (a, b) = f.ldp_q(source, 0);
    f.stp_q(a, b, target, 0);
    let after = f.add_x_imm(at, 32);
    f.set(at, after);
    f.branch_x(at, Cond::Below, len, more);
    let after = f.add_p(to, len);
    f.set(to, after);
    f.place(next);
    let more = f.add_x_imm(count, 1);
    f.set(count, more);
    l.next(words);
    let f = &mut l.f;
    f.place(full);
    f.str_p(to, l.state, offset_of!(SortState, copies));
    let count = f.get(count);
    f.ret(count);
    l.f.finish()
}
