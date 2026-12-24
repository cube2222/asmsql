//! Parts of strings. The result points into the original string, or has all of its bytes if it's short.

use super::{TextVars, characters, length, text_at};
use crate::generate::first_bytes;
use backend::{B16, BitRange, Builder, Cond, D2, Label, Mask, P, Val, Var, X};

/// Some characters of a string in a row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Substring {
    /// The first one: 0 is where the string starts, or `count - start` if it counts from the end. That can be before the
    /// string starts, and then the ones before that count as well.
    from_end: bool,
    start: u64,
    /// `None` for all that come after it.
    len: Option<u64>,
}

/// Longer ones aren't supported.
const MOST: u64 = u32::MAX as u64;

impl Substring {
    /// As in SQL, where the first character is number 1. What comes before it isn't there, but counts. Negative numbers
    /// count from the end.
    pub fn new(start: i64, len: Option<u64>) -> Substring {
        let len = len.map(|len| len.min(MOST));
        match start {
            1.. => Substring { from_end: false, start: (start as u64 - 1).min(MOST), len },
            0 => Substring { from_end: false, start: 0, len: len.map(|len| len.saturating_sub(1)) },
            _ => Substring { from_end: true, start: start.unsigned_abs().min(MOST), len },
        }
    }

    /// The numbers of the first character and of the one after the last, in a string with this many.
    fn range(&self, count: usize) -> std::ops::Range<usize> {
        let (count, distance) = (count as i64, self.start as i64);
        let start = if self.from_end { count - distance } else { distance };
        let end = self.len.map_or(count, |len| start + len as i64);
        let [start, end] = [start, end].map(|at| at.clamp(0, count) as usize);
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
        let zero = f.mov_x_imm(0);
        // In bytes. If all characters before the end of the part have a single one, these are the same.
        let (from, to) = (f.variable(zero), f.uninitialized::<X>());
        // What has to be looked at for that: these bytes from the start, or from the end.
        let matters = if self.from_end { self.start } else { self.start.saturating_add(self.len.unwrap_or(0)) };
        let most = f.constant::<X>(matters);
        let size = f.select_x(len, Cond::Below, most, len, most);
        let size = f.variable(size);
        let first = if self.from_end { let before = f.sub_x(len, size); f.add_p(start, before) } else { f.get(start) };
        if matters > 0 {
            branch_if_not_ascii(f, first, size, matters, others);
        }
        let first = f.constant::<X>(self.start);
        if self.from_end {
            let first = f.sub_or_zero_x(len, first);
            f.set(from, first);
        } else {
            let first = f.select_x(len, Cond::Below, first, len, first);
            f.set(from, first);
        }
        let end = match self.len {
            None => f.get(len),
            Some(count) if self.from_end => {
                // It's before the start of the string if both of them are.
                let (more, back) = (f.constant::<X>(count), f.constant::<X>(self.start));
                let end = f.add_x(len, more);
                let end = f.sub_or_zero_x(end, back);
                f.select_x(end, Cond::Below, len, end, len)
            }
            Some(_) => f.get(size),
        };
        f.set(to, end);
        f.jump(done);

        f.place(others);
        self.emit_walk(f, text, start, len, [from, to]);
        f.place(done);
        let address = f.add_p(start, from);
        let len = f.sub_x(to, from);
        text_at(f, len, address)
    }

    /// Finds the first and last byte by going from one character to the next.
    fn emit_walk(&self, f: &mut Builder, text: TextVars, start: Var<P>, len: Var<X>, [from, to]: [Var<X>; 2]) {
        // The numbers of the characters, first of the first one, and then of how many there are.
        let first = f.constant::<X>(self.start);
        let first = f.variable(first);
        let count = f.constant::<X>(self.len.unwrap_or(0));
        let count = f.variable(count);
        if self.from_end {
            let all = characters(f, text.first, text.rest);
            let all = f.variable(all);
            let distance = f.constant::<X>(self.start);
            let end = f.add_x(all, count);
            let end = f.sub_or_zero_x(end, distance);
            let begin = f.sub_or_zero_x(all, distance);
            f.set(first, begin);
            let begin = f.get(first);
            let left = f.sub_or_zero_x(end, begin);
            f.set(count, left);
        }
        let zero = f.mov_x_imm(0);
        let at = f.variable(zero);
        walk(f, start, len, at, first);
        let begin = f.get(at);
        f.set(from, begin);
        if self.len.is_some() {
            walk(f, start, len, at, count);
        } else {
            let end = f.get(len);
            f.set(at, end);
        }
        let end = f.get(at);
        f.set(to, end);
    }
}

/// Moves a position on by some characters, but not beyond the end.
fn walk(f: &mut Builder, start: Var<P>, len: Var<X>, at: Var<X>, count: Var<X>) {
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
fn branch_if_not_ascii(f: &mut Builder, at: Val<P>, count: Var<X>, most: u64, to: Label) {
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
