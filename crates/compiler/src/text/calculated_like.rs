//! `LIKE` with a pattern that is calculated for each row, at least in parts.
//!
//! The constants in it say where each `%` is. So what's between two of them becomes a text of its own, a **piece**, and the kernel is made for how
//! many there are, and where:
//!
//! ```text
//! s LIKE 'a' || x || '%,' || y || ',%'    →    s starts with 'a' || x, and ',' || y || ',' comes somewhere after that
//! ```
//!
//! That's only right if `x` and `y` have no wildcard in them. Numbers never do. For other values, the kernel looks at each piece before it uses it:
//!
//! - **Nothing special:** it goes on as above.
//! - **Another `%`:** the same kernel [splits the pattern](CalculatedLike::split_row) of this row there as well.
//! - **A `_` or a backslash:** plain Rust [does this row](matches).
//!
//! If the constants don't say enough, the whole pattern is a single text, and all rows start with the second step.

use super::{
    Pattern, TextVars,
    find::{Needle, compare_bytes, each_match},
    is_continuation,
};
use crate::generate::{branch_if_any, first_bytes};
use backend::{B16, Builder, Cond, Function, Label, P, Q, Val, Var, X};
use std::iter::repeat_n;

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

/// With more of them, the whole pattern is a single text. That's for patterns that nobody writes by hand, whose kernel would be very long.
pub const MOST_PIECES: usize = 32;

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

    /// The same as a constant.
    pub fn constant(self, pieces: &[&[u8]]) -> Pattern {
        let (escape, ignores_case) = self.options();
        let pieces = pieces.iter().map(|piece| if self.is_exact() { escaped(piece) } else { piece.to_vec() });
        Pattern::new(&String::from_utf8_lossy(&self.joined(b"%".to_vec(), pieces).concat()), escape, ignores_case)
    }

    /// Whether the text of a row matches, if there can be wildcards in the values. `buffer` is for the pattern, so that not every row has to ask for memory.
    pub fn matches<'a>(self, text: &[u8], mut pieces: impl Iterator<Item = &'a [u8]>, buffer: &mut Vec<u8>) -> bool {
        let pattern: &[u8] = match self {
            CalculatedLike::Pieces { count: 1, at_start: true, at_end: true, .. } | CalculatedLike::Whole { .. } => pieces.next().expect("there's one"),
            CalculatedLike::Pieces { at_start, at_end, .. } => {
                buffer.clear();
                for (number, piece) in pieces.enumerate() {
                    buffer.extend((number > 0 || !at_start).then_some(b'%'));
                    buffer.extend_from_slice(piece);
                }
                buffer.extend((!at_end).then_some(b'%'));
                buffer
            }
        };
        match self.options() {
            (escape, false) if escape.is_none_or(|escape| escape.is_ascii()) => matches(text, pattern, escape.map(|escape| escape as u8)),
            (escape, ignores_case) => Pattern::new(&String::from_utf8_lossy(pattern), escape, ignores_case).matches(text),
        }
    }

    /// See [`RowFn`](super::RowFn). It stops at rows that need [`matches`](Self::matches).
    pub fn kernel(self) -> Function {
        let mut builder = Builder::new();
        let f = &mut builder;
        let (values, left, out, _) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
        let end = f.label();
        f.branch_zero(left, end);
        let next = f.place_here();
        let (matches, done) = (f.label(), f.label());
        let no = f.mov_x_imm(0);
        let result = f.variable(no);
        let (escape, ignores_case) = self.options();
        if self.is_exact() {
            self.whole_pieces(f, values, None, done);
        } else if ignores_case || escape == Some('%') {
            // There's nothing to split.
            f.jump(end);
        } else {
            if let CalculatedLike::Pieces { .. } = self {
                let split = f.label();
                self.whole_pieces(f, values, Some(split), done);
                f.jump(matches);
                f.place(split);
            }
            self.split_row(f, values, [matches, done, end]);
        }
        f.place(matches);
        let yes = f.mov_x_imm(1);
        f.set(result, yes);
        f.place(done);
        f.str_w(result, out, 0);
        for (pointer, by) in [(values, (1 + self.pieces()) * size_of::<super::Bytes>()), (out, size_of::<i32>())] {
            let after = f.add_p_imm(pointer, by);
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, next);
        f.place(end);
        let left = f.get(left);
        f.ret(left);
        builder.finish()
    }

    /// Compares a row, where each piece stands for itself. If one doesn't, this goes to `special`. The code goes on here if the row matches.
    fn whole_pieces(self, f: &mut Builder, values: Var<P>, special: Option<Label>, fails: Label) {
        let CalculatedLike::Pieces { count, at_start, at_end, .. } = self else { unreachable!("it has only one piece") };
        let text = Rest::new(f, values, 0);
        let is_whole = count == 1 && at_start && at_end;
        let first = at_start.then_some(0);
        let last = (at_end && !is_whole).then_some(count - 1);
        // The one at the end comes before those in between, because they can't go further than that.
        let middle = first.map_or(0, |_| 1)..last.unwrap_or(count);
        for number in first.into_iter().chain(last).chain(middle) {
            let piece = Rest::new(f, values, number + 1);
            if let Some(special) = special {
                piece.branch_if_any(f, &[b"%_", &escape_byte(self.options().0)[..]].concat(), special);
            }
            if first == Some(number) {
                text.skip_start(f, piece, is_whole, fails);
            } else if last == Some(number) {
                text.skip_end(f, piece, fails);
            } else {
                text.skip_to(f, piece, fails);
            }
        }
    }

    /// Compares a row, where each piece can have more `%` in it. So this is a loop over the parts between these, and only while it runs, it's known how many
    /// there are.
    ///
    /// ```text
    /// next piece → does it have a `_`? → plain Rust
    ///     ↑            ↓ no
    ///     │        next part → is it the first or the last one? → at the start or the end of the text, or somewhere
    ///     └────────────┴───────────────────────────────────────────────┘
    /// ```
    fn split_row(self, f: &mut Builder, values: Var<P>, [matches, fails, others]: [Label; 3]) {
        let (at_start, at_end) = if let CalculatedLike::Pieces { at_start, at_end, .. } = self { (at_start, at_end) } else { (true, true) };
        let text = Rest::new(f, values, 0);
        let (place, pieces, is_first) = (f.add_p_imm(values, size_of::<super::Bytes>()), f.mov_x_imm(self.pieces()), f.mov_x_imm(at_start as usize));
        let (place, pieces, is_first) = (f.variable(place), f.variable(pieces), f.variable(is_first));

        let next_piece = f.place_here();
        let piece = Rest::new(f, place, 0);
        piece.branch_if_any(f, &[b"_", &escape_byte(self.options().0)[..]].concat(), others);

        let next_part = f.place_here();
        let (somewhere, compared) = (f.label(), f.label());
        let size = piece.bytes_before(f, b'%');
        let part = Rest { start: piece.start, len: size };
        let last = at_end.then(|| {
            let (is_other, last) = (f.label(), f.label());
            f.branch_x(size, Cond::Ne, piece.len, is_other);
            f.branch_x_imm(pieces, Cond::Eq, 1, last);
            f.place(is_other);
            last
        });
        if at_start {
            f.branch_zero(is_first, somewhere);
            let no = f.mov_x_imm(0);
            f.set(is_first, no);
            // As in `%text%`.
            f.branch_zero(size, compared);
            text.skip_start(f, part, false, fails);
            f.jump(compared);
        }
        f.place(somewhere);
        text.skip_to(f, part, fails);
        f.place(compared);
        let piece_done = f.label();
        f.branch_x(size, Cond::Eq, piece.len, piece_done);
        let after = f.add_x_imm(size, 1);
        piece.skip(f, after);
        f.jump(next_part);

        f.place(piece_done);
        let after = f.add_p_imm(place, size_of::<super::Bytes>());
        f.set(place, after);
        let fewer = f.sub_x_imm(pieces, 1);
        f.set(pieces, fewer);
        f.branch_not_zero(pieces, next_piece);
        f.jump(matches);

        if let Some(last) = last {
            f.place(last);
            if at_start {
                let is_later = f.label();
                f.branch_zero(is_first, is_later);
                text.skip_start(f, part, true, fails);
                f.jump(matches);
                f.place(is_later);
            }
            f.branch_zero(size, matches);
            text.skip_end(f, part, fails);
        }
    }
}

/// The first byte of the escape character, if there is one. Others can start with the same one, but that hardly ever happens.
fn escape_byte(escape: Option<char>) -> Vec<u8> {
    escape.map(|escape| escape.to_string().as_bytes()[0]).into_iter().collect()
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
        let place = f.add_p_imm(values, number * size_of::<super::Bytes>());
        let (first, rest) = f.ldp_x(place, 0);
        let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: f.variable(place) };
        let (start, len) = (text.start(f), super::length(f, text.first));
        Rest { start: f.variable(start), len: f.variable(len) }
    }

    /// Jumps if it has one of these bytes.
    fn branch_if_any(self, f: &mut Builder, bytes: &[u8], to: Label) {
        let (at, left) = (f.get(self.start), f.get(self.len));
        let (at, left) = (f.variable(at), f.variable(left));
        let next = f.place_here();
        let last = f.label();
        let found = f.ldr_q(at, 0).cast::<B16>();
        let found: Vec<Val<B16>> = bytes.iter().map(|byte| {
            let byte = f.constant::<B16>([*byte; 16]);
            f.cmeq_16b(found, byte)
        }).collect();
        let found = found.into_iter().reduce(|a, b| f.orr(a, b)).expect("there's at least one");
        let found = f.variable(found);
        f.branch_x_imm(left, Cond::BelowEq, 16, last);
        let all = f.get(found);
        branch_if_any(f, all.cast::<Q>(), to);
        let after = f.add_p_imm(at, 16);
        f.set(at, after);
        let fewer = f.sub_x_imm(left, 16);
        f.set(left, fewer);
        f.jump(next);
        f.place(last);
        let [inside] = first_bytes(f, left);
        let found = f.and::<Q>(found.fixed().cast::<Q>(), inside);
        branch_if_any(f, found, to);
    }

    /// How many bytes there are before the first one of these, or all of them.
    fn bytes_before(self, f: &mut Builder, byte: u8) -> Var<X> {
        let zero = f.mov_x_imm(0);
        let at = f.variable(zero);
        let next = f.place_here();
        let (found, done) = (f.label(), f.label());
        let from = f.add_p(self.start, at);
        let (bytes, byte) = (f.ldr_q(from, 0), f.constant::<B16>([byte; 16]));
        let hits = f.cmeq_16b(bytes.cast(), byte);
        // Four bits for each of them.
        let hits = f.nibbles_16b(hits);
        let hits = f.fmov_x_d(hits);
        let hits = f.variable(hits);
        f.branch_not_zero(hits, found);
        let after = f.add_x_imm(at, 16);
        f.set(at, after);
        f.branch_x(at, Cond::Below, self.len, next);
        f.jump(done);
        f.place(found);
        let number = f.trailing_zeros_x(hits);
        let number = f.lsr_x(number, 2);
        let place = f.add_x(at, number);
        f.set(at, place);
        f.place(done);
        let place = f.select_x(at, Cond::Below, self.len, at, self.len);
        f.variable(place)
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
fn matches(text: &[u8], pattern: &[u8], escape: Option<u8>) -> bool {
    let is_escape = |byte: u8| Some(byte) == escape;
    // Where the text and the pattern go on.
    let (mut at, mut part) = (0, 0);
    // The last place that was tried after a `%`, what comes after that in the pattern, and with which byte it has to start, if that's certain.
    let (mut start, mut after, mut first) = (0, 0, None);
    loop {
        match pattern.get(part) {
            None if at == text.len() => return true,
            None => {}
            // At the end of the pattern, it stands for itself.
            Some(&byte) if is_escape(byte) && part + 1 < pattern.len() => {
                if text.get(at) == Some(&pattern[part + 1]) {
                    (at, part) = (at + 1, part + 2);
                    continue;
                }
            }
            Some(b'%') if !is_escape(b'%') => {
                // A character for each `_` right after it can just as well come before it.
                while let Some(&byte @ (b'%' | b'_')) = pattern.get(part) && !is_escape(byte) {
                    if byte == b'_' {
                        if at == text.len() {
                            return false;
                        }
                        at = next_character(text, at);
                    }
                    part += 1;
                }
                let Some(&next) = pattern.get(part) else { return true };
                first = (!is_escape(next)).then_some(next);
                (start, after) = (skipped(text, at, first), part);
                at = start;
                continue;
            }
            Some(b'_') if !is_escape(b'_') => {
                if at < text.len() {
                    (at, part) = (next_character(text, at), part + 1);
                    continue;
                }
            }
            Some(byte) => {
                if text.get(at) == Some(byte) {
                    (at, part) = (at + 1, part + 1);
                    continue;
                }
            }
        }
        if after == 0 || start >= text.len() {
            return false;
        }
        start = skipped(text, start + 1, first);
        (at, part) = (start, after);
    }
}

fn next_character(text: &[u8], at: usize) -> usize {
    (at + 1..text.len()).find(|at| !is_continuation(text[*at])).unwrap_or(text.len())
}

/// The first place from this one on that has the right byte.
fn skipped(text: &[u8], from: usize, byte: Option<u8>) -> usize {
    let Some(byte) = byte else { return from };
    text[from..].iter().position(|other| *other == byte).map_or(text.len(), |place| from + place)
}
