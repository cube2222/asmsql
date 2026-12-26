//! Parts of strings. The result points into the original string, or has all of its bytes if it's short.

use super::{TextVars, characters, length, text_at};
use crate::generate::first_bytes;
use backend::{B16, BitRange, Builder, Cond, D2, Label, Mask, P, Val, Var, X};

/// Some characters of a string in a row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Substring {
    /// The first one, and the one after the last. If that's before the first one, there are none.
    start: Place,
    end: Place,
}

/// Between two characters of a string. If it has fewer, it's the start or the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Place {
    /// After this many of them.
    After(u64),
    /// Before this many of the last ones.
    Before(u64),
}

/// Longer ones aren't supported.
const MOST: u64 = u32::MAX as u64;

const END: Place = Place::Before(0);

impl Substring {
    /// As in SQL, where the first character is number 1. What comes before it isn't there, but counts. Negative numbers
    /// count from the end.
    pub fn new(start: i64, len: Option<u64>) -> Substring {
        let len = len.map(|len| len.min(MOST));
        let from = start.unsigned_abs().min(MOST);
        match start {
            1.. => Substring { start: Place::After(from - 1), end: len.map_or(END, |len| Place::After(from - 1 + len)) },
            0 => Substring { start: Place::After(0), end: len.map_or(END, |len| Place::After(len.saturating_sub(1))) },
            _ => Substring { start: Place::Before(from), end: len.map_or(END, |len| Place::Before(from.saturating_sub(len))) },
        }
    }

    /// From one place to another, both counted from 0. What's before the start isn't there.
    pub fn between(from: i64, to: Option<i64>) -> Substring {
        let place = |characters: i64| Place::After(characters.clamp(0, MOST as i64) as u64);
        Substring { start: place(from), end: to.map_or(END, place) }
    }

    /// The first characters of a string, or all but the last ones if the number is negative.
    pub fn left(count: i64) -> Substring {
        let size = count.unsigned_abs().min(MOST);
        Substring { start: Place::After(0), end: if count < 0 { Place::Before(size) } else { Place::After(size) } }
    }

    /// The last ones, or all but the first ones.
    pub fn right(count: i64) -> Substring {
        let size = count.unsigned_abs().min(MOST);
        Substring { start: if count < 0 { Place::After(size) } else { Place::Before(size) }, end: END }
    }

    /// The numbers of the first character and of the one after the last, in a string with this many.
    fn range(&self, count: usize) -> std::ops::Range<usize> {
        let [start, end] = [self.start, self.end].map(|place| match place {
            Place::After(characters) => count.min(characters as usize),
            Place::Before(characters) => count.saturating_sub(characters as usize),
        });
        start..end.max(start)
    }

    /// A simple version, for tests and constants.
    pub fn apply<'a>(&self, text: &'a [u8]) -> &'a [u8] {
        let starts: Vec<usize> = (0..text.len()).filter(|at| !super::is_continuation(text[*at])).chain([text.len()]).collect();
        let range = self.range(starts.len() - 1);
        &text[starts[range.start]..starts[range.end]]
    }

    /// Emits it for a single string. This starts new blocks.
    pub fn emit(&self, f: &mut Builder, text: TextVars) -> [Val<X>; 2] {
        let (start, len) = (text.start(f), length(f, text.first));
        let (start, len) = (f.variable(start), f.variable(len));
        let (others, done) = (f.label(), f.label());
        // In bytes. If all characters between a place and the end that it's counted from have a single one, these are the same.
        let counted = |of: fn(Place) -> Option<u64>| [self.start, self.end].into_iter().filter_map(of).max().unwrap_or(0);
        let from_start = counted(|place| if let Place::After(count) = place { Some(count) } else { None });
        let from_end = counted(|place| if let Place::Before(count) = place { Some(count) } else { None });
        for (count, is_end) in [(from_start, false), (from_end, true)] {
            if count > 0 {
                let most = f.constant::<X>(count);
                let size = f.select_x(len, Cond::Below, most, len, most);
                let size = f.variable(size);
                let first = if is_end { let before = f.sub_x(len, size); f.add_p(start, before) } else { f.get(start) };
                branch_if_not_ascii(f, first, size, count, others);
            }
        }
        let [from, to] = [self.start, self.end].map(|place| {
            let byte = place.byte(f, len);
            f.variable(byte)
        });
        f.jump(done);

        f.place(others);
        let count = if from_end > 0 { characters(f, text.first, text.rest) } else { f.mov_x_imm(0) };
        let count = f.variable(count);
        let zero = f.mov_x_imm(0);
        let at = f.variable(zero);
        let first = self.start.character(f, count);
        let first = f.variable(first);
        walk(f, start, len, at, first);
        let begin = f.get(at);
        f.set(from, begin);
        if self.end == END {
            let end = f.get(len);
            f.set(to, end);
        } else {
            let [first, last] = [self.start, self.end].map(|place| place.character(f, count));
            let more = f.sub_or_zero_x(last, first);
            let more = f.variable(more);
            walk(f, start, len, at, more);
            let end = f.get(at);
            f.set(to, end);
        }
        f.place(done);
        part(f, start, [from, to])
    }
}

/// The two numbers of what's between two places in a string, in bytes. It's empty if the second one comes first.
pub(super) fn part(f: &mut Builder, start: Var<P>, [from, to]: [Var<X>; 2]) -> [Val<X>; 2] {
    let address = f.add_p(start, from);
    let len = f.sub_or_zero_x(to, from);
    text_at(f, len, address)
}

impl Place {
    /// Where it is in a string with this many bytes, if each character that matters has a single one.
    fn byte(self, f: &mut Builder, len: Var<X>) -> Val<X> {
        match self {
            Place::After(characters) => {
                let characters = f.constant::<X>(characters);
                f.select_x(len, Cond::Below, characters, len, characters)
            }
            _ => self.character(f, len),
        }
    }

    /// How many characters come before it in a string with this many. If it's counted from the start, that can be more than there are.
    fn character(self, f: &mut Builder, count: Var<X>) -> Val<X> {
        match self {
            Place::After(characters) => f.constant(characters),
            END => f.get(count),
            Place::Before(characters) => {
                let characters = f.constant::<X>(characters);
                f.sub_or_zero_x(count, characters)
            }
        }
    }
}

/// Moves a position on by some characters, but not beyond the end.
pub(super) fn walk(f: &mut Builder, start: Var<P>, len: Var<X>, at: Var<X>, count: Var<X>) {
    let done = f.label();
    let next = f.place_here();
    f.branch_zero(count, done);
    f.branch_x(at, Cond::AboveEq, len, done);
    let fewer = f.sub_x_imm(count, 1);
    f.set(count, fewer);
    let same = f.place_here();
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::AboveEq, len, done);
    let byte = f.ldrb_at(start, at);
    let kind = f.and_x_imm(byte, Mask(BitRange { start: 6, len: 2 }));
    f.branch_x_imm(kind, Cond::Eq, 0x80, same);
    f.jump(next);
    f.place(done);
}

/// Jumps if one of these bytes isn't a character of its own. There are at most `most`.
pub(super) fn branch_if_not_ascii(f: &mut Builder, at: Val<P>, count: Var<X>, most: u64, to: Label) {
    let last_ascii = f.constant::<B16>([0x7f; 16]);
    let is_any = |f: &mut Builder, bits: Val<B16>| {
        // The sum of both halves is only 0 if they are, as all bits of a byte are the same.
        let any = f.addp_d(bits.cast::<D2>());
        f.fmov_x_d(any)
    };
    let (at, left) = (f.variable(at), f.get(count));
    let left = f.variable(left);
    let last = f.label();
    if most > 16 {
        let next = f.place_here();
        f.branch_x_imm(left, Cond::BelowEq, 16, last);
        let bytes = f.ldr_q(at, 0);
        let others = f.cmhi_16b(bytes.cast(), last_ascii);
        let any = is_any(f, others);
        f.branch_not_zero(any, to);
        let after = f.add_p_imm(at, 16);
        f.set(at, after);
        let fewer = f.sub_x_imm(left, 16);
        f.set(left, fewer);
        f.jump(next);
    }
    f.place(last);
    let bytes = f.ldr_q(at, 0);
    let others = f.cmhi_16b(bytes.cast(), last_ascii);
    let [inside] = first_bytes(f, left);
    let others = f.and(others, inside.cast());
    let any = is_any(f, others);
    f.branch_not_zero(any, to);
}
