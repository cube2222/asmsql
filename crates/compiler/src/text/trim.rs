//! `trim`, `ltrim` and `rtrim`. As for [`Substring`](super::Substring), nothing is copied.

use super::{TextVars, length, regex::members, search::word, substring::part};
use backend::{B16, BitRange, Builder, Cond, Mask, P, Val, Var, X};
use std::array::from_fn;

/// Leaves out some characters at the start of a string, at its end, or both.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Trim {
    /// The bytes of each one. There's at least one.
    characters: Vec<Vec<u8>>,
    pub start: bool,
    pub end: bool,
}

impl Trim {
    /// `None` if there are no characters.
    pub fn new(characters: &str, start: bool, end: bool) -> Option<Trim> {
        let mut characters: Vec<Vec<u8>> = characters.chars().map(|char| char.to_string().into_bytes()).collect();
        characters.sort();
        characters.dedup();
        (!characters.is_empty()).then_some(Trim { characters, start, end })
    }

    /// A simple version, for tests and constants.
    pub fn apply<'a>(&self, mut text: &'a [u8]) -> &'a [u8] {
        while self.start && let Some(rest) = self.characters.iter().find_map(|character| text.strip_prefix(&character[..])) {
            text = rest;
        }
        while self.end && let Some(rest) = self.characters.iter().find_map(|character| text.strip_suffix(&character[..])) {
            text = rest;
        }
        text
    }

    /// Emits it for a single string. This starts new blocks.
    pub fn emit(&self, f: &mut Builder, text: TextVars) -> [Val<X>; 2] {
        let (start, len) = (text.start(f), length(f, text.first));
        let (start, to) = (f.variable(start), f.variable(len));
        let zero = f.mov_x_imm(0);
        let from = f.variable(zero);
        let is_ascii = self.characters.iter().all(|character| character.len() == 1);
        for (is_needed, is_end) in [(self.start, false), (self.end, true)] {
            match (is_needed, is_end) {
                (false, _) => {}
                (_, false) if is_ascii => self.skip_first(f, start, from, to),
                (_, true) if is_ascii => self.skip_last(f, start, to),
                _ => self.skip_one_by_one(f, start, [from, to], is_end),
            }
        }
        part(f, start, [from, to])
    }

    /// Four bits for each of the next 16 bytes that stays.
    fn others(&self, f: &mut Builder, at: Val<P>) -> Val<X> {
        let wanted: [bool; 256] = from_fn(|byte| !self.characters.contains(&vec![byte as u8]));
        let bytes = f.ldr_q(at, 0);
        let others = members(f, bytes.cast::<B16>(), &wanted);
        let others = f.nibbles_16b(others);
        f.fmov_x_d(others)
    }

    /// Moves `from` to the first byte that stays, or to the end of the string.
    fn skip_first(&self, f: &mut Builder, start: Var<P>, from: Var<X>, to: Var<X>) {
        let done = f.label();
        let next = f.place_here();
        let at = f.add_p(start, from);
        let others = self.others(f, at);
        // If there's none, that's 64.
        let first = f.trailing_zeros_x(others);
        let first = f.lsr_x(first, 2);
        let first = f.variable(first);
        let after = f.add_x(from, first);
        let after = f.select_x(after, Cond::Below, to, after, to);
        f.set(from, after);
        f.branch_x_imm(first, Cond::Below, 16, done);
        f.branch_x(from, Cond::Below, to, next);
        f.place(done);
    }

    /// Moves `to` behind the last byte that stays, or to the start of the string.
    fn skip_last(&self, f: &mut Builder, start: Var<P>, to: Var<X>) {
        let done = f.label();
        let next = f.place_here();
        // The last 16 bytes, or all of them if there are fewer. Then what comes after them doesn't count.
        let sixteen = f.constant::<X>(16);
        let before = f.sub_or_zero_x(to, sixteen);
        let count = f.sub_x(to, before);
        let at = f.add_p(start, before);
        let others = self.others(f, at);
        let bits = f.lsl_x(count, 1);
        let all = f.constant::<X>(u64::MAX);
        // Shifting by 64 at once would do nothing.
        let after = f.lsl_x_by(all, bits);
        let after = f.lsl_x_by(after, bits);
        let others = f.bic_x(others, after);
        let zeros = f.leading_zeros_x(others);
        let zeros = f.lsr_x(zeros, 2);
        let last = f.add_x_imm(before, 16);
        let last = f.sub_x(last, zeros);
        f.set(to, last);
        f.branch_x_imm(zeros, Cond::Below, 16, done);
        f.branch_not_zero(to, next);
        f.place(done);
    }

    /// Compares the first or the last character with each of these, until it's another one.
    fn skip_one_by_one(&self, f: &mut Builder, start: Var<P>, [from, to]: [Var<X>; 2], is_end: bool) {
        let done = f.label();
        let next = f.place_here();
        for character in &self.characters {
            let other = f.label();
            let left = f.sub_x(to, from);
            f.branch_x_imm(left, Cond::Lt, character.len(), other);
            let at = if is_end { f.sub_x_imm(to, character.len()) } else { f.get(from) };
            let at = f.variable(at);
            let place = f.add_p(start, at);
            let bytes = f.ldur_w(place, 0);
            let bytes = f.and_x_imm(bytes, Mask(BitRange { start: 0, len: 8 * character.len() as u32 }));
            let expected = f.constant::<X>(word(character));
            f.branch_x(bytes, Cond::Ne, expected, other);
            let after = if is_end { f.get(at) } else { f.add_x_imm(from, character.len()) };
            f.set(if is_end { to } else { from }, after);
            f.jump(next);
            f.place(other);
        }
        f.jump(done);
        f.place(done);
    }
}

impl std::fmt::Debug for Trim {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let characters: Vec<_> = self.characters.iter().map(|character| String::from_utf8_lossy(character)).collect();
        write!(f, "Trim({:?}{}{})", characters.concat(), if self.start { ", start" } else { "" }, if self.end { ", end" } else { "" })
    }
}
