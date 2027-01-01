//! `lpad`, `rpad` and `repeat`.

use super::{
    ConstantText, Substring, TextVars, WorkSize, characters, length,
    NEW_TEXT_SLACK, NewString,
    substring::walk,
};
use crate::generate::{TextWriter, constants};
use backend::{B16, Builder, Cond, P, Q, Val, Var, X};
use kernels::generate::copy::copy;
use std::{array::from_fn, fmt, ops::Range};

/// Makes a string as long as it says, in characters: repeats another one before or after it, or cuts off its end.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Pad {
    len: usize,
    at_start: bool,
    /// Enough of it for an empty string, so it has this many characters as well, unless there's nothing to add.
    fill: ConstantText,
}

/// With more characters, the code gets by without what's repeated.
pub const MOST_PADDED: usize = 1 << 12;

/// Up to here, there's no loop, and the start of the new string never leaves the registers.
const FEW: usize = 64;

impl Pad {
    /// `len` is at most [`MOST_PADDED`].
    pub fn new(len: usize, fill: &str, at_start: bool) -> Pad {
        let fill = if fill.is_empty() { String::new() } else { fill.chars().cycle().take(len).collect() };
        Pad { len, at_start, fill: ConstantText::new(fill.as_bytes()) }
    }

    /// What it adds comes from this.
    pub fn fill(&self) -> &[u8] {
        self.fill.bytes()
    }

    fn cut(&self) -> Substring {
        Substring::new(1, Some(self.len as u64))
    }

    /// A simple version, for tests and constants.
    pub fn apply(&self, text: &[u8]) -> Vec<u8> {
        let count = text.iter().filter(|byte| !super::is_continuation(**byte)).count();
        let missing = self.len.saturating_sub(count) as u64;
        let (text, fill) = (self.cut().apply(text), Substring::new(1, Some(missing)).apply(self.fill.bytes()).to_vec());
        if self.at_start { [&fill, text].concat() } else { [text, &fill].concat() }
    }

    pub fn work_size(&self, lens: impl Iterator<Item = usize>) -> WorkSize {
        WorkSize { strings: lens.map(|len| len + self.fill.bytes().len()).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() }
    }

    pub fn memory(&self) -> Vec<Range<usize>> {
        [vec![self.fill.memory()], constants()].concat()
    }

    /// Emits it for a single string. This starts new blocks. New strings go to `strings`, which moves on.
    pub fn emit(&self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        if self.fill.bytes().is_empty() {
            return self.cut().emit(f, text);
        }
        let (is_long, done) = (f.label(), f.label());
        let result: [Var<X>; 2] = from_fn(|_| f.uninitialized());
        let count = characters(f, text.first, text.rest);
        let len = f.constant::<X>(self.len as u64);
        let missing = f.sub_x(len, count);
        let missing = f.variable(missing);
        f.branch_x_imm(missing, Cond::Le, 0, is_long);
        let bytes = self.fill.bytes();
        let numbers = if bytes.is_ascii() && bytes.len() <= FEW {
            let mut writer = TextWriter::new(f, strings);
            if !self.at_start {
                writer.text([text.first, text.rest]);
            }
            for (number, chunk) in bytes.chunks(16).enumerate() {
                let f = &mut *writer.f;
                let (before, most) = (f.constant::<X>(number as u64 * 16), f.constant::<X>(16));
                let left = f.sub_or_zero_x(missing, before);
                let size = f.select_x(left, Cond::Below, most, left, most);
                let chunk = f.constant::<B16>(from_fn(|i| chunk.get(i).copied().unwrap_or(0)));
                writer.write(chunk, size);
            }
            if self.at_start {
                writer.text([text.first, text.rest]);
            }
            writer.finish(None)
        } else {
            let fill = f.constant::<P>(bytes.as_ptr() as u64);
            let size = if bytes.is_ascii() { missing } else {
                // The bytes of as many characters.
                let (fill, len) = (f.variable(fill), f.constant::<X>(bytes.len() as u64));
                let (len, zero) = (f.variable(len), f.mov_x_imm(0));
                let at = f.variable(zero);
                walk(f, fill, len, at, missing);
                at
            };
            let new = NewString::new(f, strings);
            if !self.at_start {
                new.append_text(f, text);
            }
            new.append(f, fill, size.fixed());
            if self.at_start {
                new.append_text(f, text);
            }
            new.finish(f)
        };
        result.iter().zip(numbers).for_each(|(result, number)| f.set(*result, number));
        f.jump(done);

        f.place(is_long);
        let numbers = self.cut().emit(f, text);
        result.iter().zip(numbers).for_each(|(result, number)| f.set(*result, number));
        f.place(done);
        result.map(|number| f.get(number))
    }
}

impl fmt::Debug for Pad {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Pad({}, {:?}, {})", self.len, self.fill, if self.at_start { "before" } else { "after" })
    }
}

/// The most bytes that a repeated string can have, as in PostgreSQL.
pub const LONGEST_REPEATED: u64 = 1 << 30;

/// `repeat`: a string this many times, or an empty one if the number is negative, or if it would be too long. This starts new blocks. The new string goes to
/// `strings`, which moves on.
pub fn repeat(f: &mut Builder, text: TextVars, count: Val<X>, strings: Var<P>) -> [Val<X>; 2] {
    let (zero, longest) = (f.constant::<X>(0), f.constant::<X>(LONGEST_REPEATED));
    let len = length(f, text.first);
    let len = f.variable(len);
    // Negative numbers are very large ones without a sign. For all others, the product fits.
    let count = f.select_x(count, Cond::BelowEq, longest, count, zero);
    let all = f.mul_x(len, count);
    let all = f.select_x(all, Cond::BelowEq, longest, all, zero);
    let (all, done) = (f.variable(all), f.label());
    let new = NewString::new(f, strings);
    f.branch_zero(all, done);
    let (several, more) = (f.label(), f.label());
    f.branch_x_imm(len, Cond::Ne, 1, several);

    // A single byte fills whole vectors.
    let byte = f.lsr_x(text.first, 32);
    let bytes = f.dup_16b(byte);
    let (bytes, to, left) = (f.variable(bytes), f.get(strings), f.get(all));
    let (to, left) = (f.variable(to), f.variable(left));
    let next = f.place_here();
    f.str_q(bytes.fixed().cast::<Q>(), to, 0);
    let after = f.add_p_imm(to, 16);
    f.set(to, after);
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
    new.skip(f, all.fixed());
    f.jump(done);

    // Everything that's there is copied again, so it's twice as much each time.
    f.place(several);
    new.append_text(f, text);
    f.place(more);
    let there = f.distance(new.end, strings);
    let left = f.sub_x(all, there);
    let left = f.variable(left);
    f.branch_zero(left, done);
    let size = f.select_x(left, Cond::Below, there, left, there);
    let size = f.variable(size);
    let (from, to) = (f.get(strings), f.get(new.end));
    copy(f, from, to, size.fixed());
    new.skip(f, size.fixed());
    f.jump(more);
    f.place(done);
    new.finish(f)
}

/// How many bytes that takes.
pub fn repeated(len: usize, count: i64) -> usize {
    let is_possible = |size: &usize| *size as u64 <= LONGEST_REPEATED;
    usize::try_from(count).ok().filter(is_possible).map(|count| len * count).filter(is_possible).unwrap_or(0)
}

/// A simple version.
pub fn simple_repeat(text: &[u8], count: i64) -> Vec<u8> {
    text.repeat(if text.is_empty() { 0 } else { repeated(text.len(), count) / text.len() })
}
