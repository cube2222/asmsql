//! `LIKE` with a pattern that is calculated for each row, at least in parts.
//!
//! The constants in it say where each `%` is. So what's between two of them becomes a text of its own, a **piece**, and the kernel is made for how
//! many there are, and where:
//!
//! ```text
//! s LIKE 'a' || x || '%,' || y || ',%'    →    s starts with 'a' || x, and ',' || y || ',' comes somewhere after that
//! ```
//!
//! That's only right if `x` and `y` have no wildcard in them. Numbers never do. For other values, the kernel looks at each piece before it uses it. If
//! there's one, plain Rust [does that row](matches). The same goes for all rows if the constants don't say enough.

use super::{
    Pattern, TextVars,
    find::{Needle, compare_bytes, each_match},
    is_continuation,
};
use crate::generate::{branch_if_any, first_bytes};
use backend::{B16, Builder, Cond, Function, Label, P, Q, Val, Var, X};
use std::{borrow::Cow, iter::repeat_n};

/// How the pattern of a row is put together from the texts after the first one, which is the text to compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CalculatedLike {
    /// These pieces have to come one after the other, with anything before, between and after them.
    Pieces {
        count: usize,
        /// Whether there's nothing before the first one.
        at_start: bool,
        /// And after the last one.
        at_end: bool,
        wildcards: Wildcards,
    },
    /// The whole pattern is a single text.
    Whole { escape: Option<char>, ignores_case: bool },
}

/// What a `%`, a `_` or a backslash in a piece means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Wildcards {
    /// Itself.
    Themselves,
    /// The same as in a constant, with this character instead of the backslash. Only the values can have one, and not the constants around them. If the character
    /// is `%`, there's only one piece, because nothing separates them.
    Special { escape: Option<char> },
}

impl CalculatedLike {
    /// Whether a text has another one somewhere, or right at the start or the end.
    pub fn containing(at_start: bool, at_end: bool) -> CalculatedLike {
        CalculatedLike::Pieces { count: 1, at_start, at_end, wildcards: Wildcards::Themselves }
    }

    /// How many texts there are after the first one.
    pub fn pieces(self) -> usize {
        match self {
            CalculatedLike::Pieces { count, .. } => count,
            CalculatedLike::Whole { .. } => 1,
        }
    }

    /// Which character makes the next one stand for itself, and whether upper and lower case are the same.
    pub fn options(self) -> (Option<char>, bool) {
        match self {
            CalculatedLike::Pieces { wildcards: Wildcards::Themselves, .. } => (Some('\\'), false),
            CalculatedLike::Pieces { wildcards: Wildcards::Special { escape }, .. } => (escape, false),
            CalculatedLike::Whole { escape, ignores_case } => (escape, ignores_case),
        }
    }

    /// Whether another pattern for the values could say more. If not, they are all that matters.
    pub fn is_exact(self) -> bool {
        matches!(self, CalculatedLike::Pieces { wildcards: Wildcards::Themselves, .. })
    }

    /// The pattern, given what's in place of each `%`, and the pieces.
    pub fn joined<T: Clone>(self, any: T, pieces: impl IntoIterator<Item = T>) -> Vec<T> {
        let CalculatedLike::Pieces { at_start, at_end, .. } = self else { return pieces.into_iter().collect() };
        let mut all: Vec<T> = repeat_n(any.clone(), !at_start as usize).collect();
        for (number, piece) in pieces.into_iter().enumerate() {
            all.extend(repeat_n(any.clone(), (number > 0) as usize));
            all.push(piece);
        }
        all.extend(repeat_n(any, !at_end as usize));
        all
    }

    /// The pattern of a row, which means the same with [these options](Self::options).
    pub fn pattern<'a>(self, pieces: &[&'a [u8]]) -> Cow<'a, [u8]> {
        if let (CalculatedLike::Whole { .. }, [only]) = (self, pieces) {
            return Cow::Borrowed(only);
        }
        let pieces = pieces.iter().map(|piece| if self.is_exact() { escaped(piece) } else { piece.to_vec() });
        Cow::Owned(self.joined(b"%".to_vec(), pieces).concat())
    }

    /// The same as a constant.
    pub fn constant(self, pieces: &[&[u8]]) -> Pattern {
        let (escape, ignores_case) = self.options();
        Pattern::new(&String::from_utf8_lossy(&self.pattern(pieces)), escape, ignores_case)
    }

    /// Whether the text of a row matches.
    pub fn matches(self, text: &[u8], pieces: &[&[u8]]) -> bool {
        match self.options() {
            (escape, false) => matches(text, &self.pattern(pieces), escape),
            _ => self.constant(pieces).matches(text),
        }
    }

    /// See [`RowFn`](super::RowFn). It stops at rows that need [`matches`](Self::matches).
    pub fn kernel(self) -> Function {
        let mut builder = Builder::new();
        let f = &mut builder;
        let (values, left, out, _) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
        let end = f.label();
        if let CalculatedLike::Pieces { count, at_start, at_end, wildcards } = self {
            f.branch_zero(left, end);
            let next = f.place_here();
            let fails = f.label();
            let no = f.mov_x_imm(0);
            let result = f.variable(no);
            let text = Rest::new(f, values, 0);
            // The one at the end comes before those in between, because they can't go further than that.
            let is_whole = count == 1 && at_start && at_end;
            let first = at_start.then_some(0);
            let last = (at_end && !is_whole).then_some(count - 1);
            let middle = first.map_or(0, |_| 1)..last.unwrap_or(count);
            for number in first.into_iter().chain(last).chain(middle) {
                let piece = Rest::new(f, values, number + 1);
                if let Wildcards::Special { escape } = wildcards {
                    piece.branch_if_special(f, escape, end);
                }
                if first == Some(number) {
                    text.skip_start(f, piece, is_whole, fails);
                } else if last == Some(number) {
                    text.skip_end(f, piece, fails);
                } else {
                    text.skip_to(f, piece, fails);
                }
            }
            let yes = f.mov_x_imm(1);
            f.set(result, yes);
            f.place(fails);
            f.str_w(result, out, 0);
            for (pointer, by) in [(values, (1 + count) * size_of::<super::Text>()), (out, size_of::<i32>())] {
                let after = f.add_p_imm(pointer, by);
                f.set(pointer, after);
            }
            let fewer = f.sub_x_imm(left, 1);
            f.set(left, fewer);
            f.branch_not_zero(left, next);
        }
        f.place(end);
        let left = f.get(left);
        f.ret(left);
        builder.finish()
    }
}

/// The bytes of a text that nothing was compared with so far.
#[derive(Clone, Copy)]
struct Rest {
    start: Var<P>,
    len: Var<X>,
}

impl Rest {
    /// All of one of the texts of a row.
    fn new(f: &mut Builder, values: Var<P>, number: usize) -> Rest {
        let place = f.add_p_imm(values, number * size_of::<super::Text>());
        let (first, rest) = f.ldp_x(place, 0);
        let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: f.variable(place) };
        let (start, len) = (text.start(f), super::length(f, text.first));
        Rest { start: f.variable(start), len: f.variable(len) }
    }

    /// Jumps if one of the bytes can have a meaning of its own in a pattern.
    fn branch_if_special(self, f: &mut Builder, escape: Option<char>, to: Label) {
        let mut buffer = [0; 4];
        // If it has several bytes, others can start with the same one, but that hardly ever happens.
        let escape = escape.map(|escape| escape.encode_utf8(&mut buffer).as_bytes()[0]);
        let special: Vec<u8> = [b'%', b'_'].into_iter().chain(escape).collect();
        let (at, left) = (f.get(self.start), f.get(self.len));
        let (at, left) = (f.variable(at), f.variable(left));
        let find = |f: &mut Builder| -> Val<Q> {
            let bytes = f.ldr_q(at, 0).cast::<B16>();
            let found = special.iter().map(|byte| {
                let byte = f.constant::<B16>([*byte; 16]);
                f.cmeq_16b(bytes, byte)
            });
            let found: Vec<Val<B16>> = found.collect();
            found.into_iter().reduce(|a, b| f.orr(a, b)).expect("there are at least two").cast()
        };
        let (next, last) = (f.label(), f.label());
        f.place(next);
        let found = find(f);
        let found = f.variable(found);
        f.branch_x_imm(left, Cond::BelowEq, 16, last);
        let all = f.get(found);
        branch_if_any(f, all, to);
        let after = f.add_p_imm(at, 16);
        f.set(at, after);
        let fewer = f.sub_x_imm(left, 16);
        f.set(left, fewer);
        f.jump(next);
        f.place(last);
        let [inside] = first_bytes(f, left);
        let found = f.and::<Q>(found, inside);
        branch_if_any(f, found, to);
    }

    /// Goes on after a piece at the start, which has to be all of it if `is_whole`.
    fn skip_start(self, f: &mut Builder, piece: Rest, is_whole: bool, fails: Label) {
        f.branch_x(piece.len, if is_whole { Cond::Ne } else { Cond::Above }, self.len, fails);
        compare_bytes(f, self.start.fixed(), piece.start, piece.len, fails);
        self.skip(f, piece.len.fixed());
    }

    /// The same for one at the end.
    fn skip_end(self, f: &mut Builder, piece: Rest, fails: Label) {
        f.branch_x(piece.len, Cond::Above, self.len, fails);
        let fewer = f.sub_x(self.len, piece.len);
        let fewer = f.variable(fewer);
        let at = f.add_p(self.start, fewer);
        compare_bytes(f, at, piece.start, piece.len, fails);
        let fewer = f.get(fewer);
        f.set(self.len, fewer);
    }

    /// Goes on after the first place where a piece is.
    fn skip_to(self, f: &mut Builder, piece: Rest, fails: Label) {
        let done = f.label();
        // An empty one is everywhere.
        f.branch_zero(piece.len, done);
        each_match(f, &Needle::Text { start: piece.start, len: piece.len }, self.start, self.len, |f, place, _| {
            let after = f.add_x(place, piece.len);
            self.skip(f, after);
            f.jump(done);
        });
        f.jump(fails);
        f.place(done);
    }

    fn skip(self, f: &mut Builder, bytes: Val<X>) {
        let bytes = f.variable(bytes);
        let after = f.add_p(self.start, bytes);
        f.set(self.start, after);
        let fewer = f.sub_x(self.len, bytes);
        f.set(self.len, fewer);
    }
}

/// The same text as a pattern that only it matches, with a backslash before each character that would mean something else.
fn escaped(text: &[u8]) -> Vec<u8> {
    text.iter().flat_map(|byte| b"%_\\".contains(byte).then_some(b'\\').into_iter().chain([*byte])).collect()
}

/// Whether a text matches a pattern that comes once, so that finding out more about it first wouldn't pay off.
///
/// After a `%`, the rest of the pattern is compared at one place after the other. Once it gets to another `%`, nothing before that has to be tried again.
fn matches(text: &[u8], pattern: &[u8], escape: Option<char>) -> bool {
    let mut buffer = [0; 4];
    let escape = escape.map(|escape| &*escape.encode_utf8(&mut buffer)).unwrap_or("").as_bytes();
    // Where the text and the pattern go on, and where they do if that fails.
    let (mut at, mut part) = (0, 0);
    let mut again: Option<(usize, usize)> = None;
    loop {
        // At the end of the pattern, it stands for itself.
        let is_escaped = !escape.is_empty() && pattern[part..].starts_with(escape);
        let next = part + if is_escaped && part + escape.len() < pattern.len() { escape.len() } else { 0 };
        let fits = match pattern.get(next) {
            None if at == text.len() => return true,
            None => false,
            Some(b'%') if !is_escaped => {
                part = next + 1;
                if part == pattern.len() {
                    return true;
                }
                again = Some((at, part));
                continue;
            }
            Some(b'_') if !is_escaped && at < text.len() => {
                at = (at + 1..text.len()).find(|at| !is_continuation(text[*at])).unwrap_or(text.len());
                true
            }
            Some(byte) if text.get(at) == Some(byte) => {
                at += 1;
                true
            }
            Some(_) => false,
        };
        if fits {
            part = next + 1;
            continue;
        }
        let Some((start, after)) = &mut again else { return false };
        if *start >= text.len() {
            return false;
        }
        *start += 1;
        (at, part) = (*start, *after);
    }
}
