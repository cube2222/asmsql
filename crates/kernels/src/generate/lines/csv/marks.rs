//! Kernels that mark where the values and lines of a CSV file end, with a bit for each byte:
//!
//! ```text
//! file         7,"a,b",x⏎8,y⏎
//! separators   ·1·····1·1·1·1      also the line breaks
//! breaks       ·········1···1
//! ```
//!
//! After that, getting from one column to another one is a matter of counting bits, no matter what's in between.
//!
//! The first kernel only compares bytes, and also marks the quotes. If there are any, the second one then finds out what's
//! inside of them, and removes the marks there.

use crate::generate::lines::nibbles;
use backend::{B16, Builder, Cond, D, Function, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// How many bytes a kernel marks in one step.
pub const MARKED_AT_ONCE: usize = 128;

/// Which marks a query needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Marker {
    pub delimiter: u8,
    /// Whether it needs the separators, or only the line breaks. From the first quote on, there are always all marks.
    pub separators: bool,
    /// `None` if there are no quotes. Then nothing can hide a delimiter or a line break.
    pub quote: Option<u8>,
}

/// Some bytes, and where their marks go. All of them have room for whole steps of [`MARKED_AT_ONCE`] bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Marked {
    pub bytes: *const u8,
    pub separators: *mut u64,
    pub breaks: *mut u64,
    pub quotes: *mut u64,
}

/// Marks the bytes, given how many steps there are (at least one). Returns the step with the first quote, or how many steps there
/// are if it hasn't found any. Before that one, it doesn't write marks for quotes.
pub type MarkFn = unsafe extern "C" fn(*const Marked, usize) -> u64;

impl Marker {
    pub fn generate(self) -> Function {
        let mut f = Builder::new();
        let (marked, steps) = (f.parameter::<P>(), f.parameter::<X>());
        let offsets = [offset_of!(Marked, bytes), offset_of!(Marked, separators), offset_of!(Marked, breaks), offset_of!(Marked, quotes)];
        let [bytes, separators, breaks, quotes] = offsets.map(|offset| {
            let pointer = f.ldr_p(marked, offset);
            f.variable(pointer)
        });
        let zero = f.mov_x_imm(0);
        let (step, first) = (f.variable(zero), f.variable(steps.fixed()));
        let with_quotes = self.quote.map(|quote| (quote, f.label(), f.label()));
        let advance = |f: &mut Builder| {
            for (pointer, by) in [(bytes, MARKED_AT_ONCE), (separators, 16), (breaks, 16), (quotes, 16)] {
                let after = f.add_p_imm(pointer, by);
                f.set(pointer, after);
            }
            let after = f.add_x_imm(step, 1);
            f.set(step, after);
        };

        // As long as there are no quotes.
        let next = f.place_here();
        let loaded = load(&mut f, bytes);
        self.store(&mut f, &loaded, breaks, self.separators.then_some(separators));
        if let Some((quote, quoted, _)) = with_quotes {
            let any = compare(&mut f, &loaded, quote).into_iter().reduce(|a, b| f.orr(a, b)).unwrap();
            let any = nibbles(&mut f, any);
            f.branch_not_zero(any, quoted);
        }
        advance(&mut f);
        f.branch_x(step, Cond::Ne, steps, next);
        let Some((quote, quoted, done)) = with_quotes else {
            f.ret(first.fixed());
            return f.finish();
        };
        f.jump(done);

        // The same with quotes, starting with the step that has the first one.
        f.place(quoted);
        f.set(first, step.fixed());
        let next = f.place_here();
        let loaded = load(&mut f, bytes);
        self.store(&mut f, &loaded, breaks, Some(separators));
        let hits = compare(&mut f, &loaded, quote);
        let bits = pack(&mut f, hits);
        f.str_q(bits, quotes, 0);
        advance(&mut f);
        f.branch_x(step, Cond::Ne, steps, next);

        f.place(done);
        f.ret(first.fixed());
        f.finish()
    }

    fn store(self, f: &mut Builder, bytes: &[Val<B16>; 8], breaks: Var<P>, separators: Option<Var<P>>) {
        let hits = compare(f, bytes, b'\n');
        let line_breaks = pack(f, hits);
        f.str_q(line_breaks, breaks, 0);
        if let Some(separators) = separators {
            let hits = compare(f, bytes, self.delimiter);
            let delimiters = pack(f, hits);
            let both = f.orr::<B16>(delimiters, line_breaks);
            f.str_q(both, separators, 0);
        }
    }
}

fn load(f: &mut Builder, from: Var<P>) -> [Val<B16>; 8] {
    let pairs: [_; 4] = from_fn(|i| f.ldp_q(from, i * 32));
    from_fn(|i| if i % 2 == 0 { pairs[i / 2].0 } else { pairs[i / 2].1 }.cast())
}

fn compare(f: &mut Builder, bytes: &[Val<B16>; 8], with: u8) -> [Val<B16>; 8] {
    let with = f.constant::<B16>([with; 16]);
    bytes.map(|bytes| f.cmeq_16b(bytes, with))
}

/// One bit for each byte of a comparison.
fn pack(f: &mut Builder, hits: [Val<B16>; 8]) -> Val<B16> {
    let bits = f.constant::<B16>(from_fn(|i| 1 << (i % 8)));
    let mut parts: Vec<Val<B16>> = hits.into_iter().map(|hits| f.and::<B16>(hits, bits)).collect();
    while parts.len() > 1 {
        parts = parts.as_chunks().0.iter().map(|[a, b]| f.addp_16b(*a, *b)).collect();
    }
    parts[0]
}

/// What comes before the first byte.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Before {
    /// All bits are set if it's in quotes, and otherwise none.
    pub quoted: u64,
    /// The highest bit is set if a quote in the first byte has a meaning, because a value starts there, or because there's another
    /// quote before it. After a kernel, each bit of the last number says that about the byte after it.
    pub ends: u64,
}

/// Where [`UnquoteFn`] finds the marks, and where it writes those that are left, which can be the same places.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Unquoted {
    pub separators: *const u64,
    pub breaks: *const u64,
    pub quotes: *const u64,
    pub separators_left: *mut u64,
    pub breaks_left: *mut u64,
}

/// Removes the marks of everything that's in quotes, given how many numbers with marks there are (at least one). Updates what
/// comes before. Always returns 0.
pub type UnquoteFn = unsafe extern "C" fn(*const Unquoted, usize, *mut Before) -> u64;

/// A quote only means something at the start of a value. After that, only the next quote that isn't followed by another one ends
/// it. All others are just characters.
///
/// Two quotes in a row can be read as the end of one string and the start of another one. Then something is in quotes if there's
/// an odd number of them before it. That's only wrong if there's a quote where no string can start, which is rare in most files.
pub fn unquote() -> Function {
    let mut f = Builder::new();
    let (marks, count, before) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let offsets = [
        offset_of!(Unquoted, separators),
        offset_of!(Unquoted, breaks),
        offset_of!(Unquoted, quotes),
        offset_of!(Unquoted, separators_left),
        offset_of!(Unquoted, breaks_left),
    ];
    let [separators, breaks, quotes, separators_left, breaks_left] = offsets.map(|offset| {
        let pointer = f.ldr_p(marks, offset);
        f.variable(pointer)
    });
    let [quoted, ends] = [offset_of!(Before, quoted), offset_of!(Before, ends)].map(|offset| {
        let value = f.ldr_x(before, offset);
        f.variable(value)
    });
    let zero = f.mov_x_imm(0);
    let (at, here, wrong) = (f.variable(zero), f.uninitialized::<X>(), f.uninitialized::<X>());
    let (again, literal) = (f.label(), f.label());
    let next = f.place_here();
    let all = f.ldr_x_at(quotes, at);
    f.set(here, all);

    f.place(again);
    // From the first quote of a string up to the byte before the second one.
    let ones = f.constant::<D>(u64::MAX);
    let bits = f.fmov_d_x(here);
    let sums = f.pmull_1q(bits, ones);
    let sums = f.fmov_x_d(sums.cast());
    let inside = f.eor_x(sums, quoted);
    let separators_here = f.ldr_x_at(separators, at);
    let separators_here = f.bic_x(separators_here, inside);
    let closing = f.bic_x(here, inside);
    let ends_here = f.orr_x(separators_here, closing);
    let starts = f.lsl_x(ends_here, 1);
    let first_start = f.lsr_x(ends, 63);
    let starts = f.orr_x(starts, first_start);
    let opening = f.and_x(here, inside);
    let unexpected = f.bic_x(opening, starts);
    f.set(wrong, unexpected);
    f.branch_not_zero(unexpected, literal);
    let breaks_here = f.ldr_x_at(breaks, at);
    let breaks_here = f.bic_x(breaks_here, inside);
    f.str_x_at(separators_here, separators_left, at);
    f.str_x_at(breaks_here, breaks_left, at);
    let last = f.asr_x(inside, 63);
    f.set(quoted, last);
    f.set(ends, ends_here);
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::Ne, count, next);
    f.str_x(quoted, before, offset_of!(Before, quoted));
    f.str_x(ends, before, offset_of!(Before, ends));
    let zero = f.mov_x_imm(0);
    f.ret(zero);

    // None of the quotes in this value mean anything. It goes on up to the next separator.
    f.place(literal);
    let from = lowest(&mut f, wrong);
    let earlier = f.sub_x_imm(from, 1);
    let separators_here = f.ldr_x_at(separators, at);
    let later = f.bic_x(separators_here, earlier);
    let later = f.variable(later);
    let to = lowest(&mut f, later);
    let value = f.sub_x(to, from);
    let others = f.bic_x(here, value);
    f.set(here, others);
    f.jump(again);
    f.finish()
}

/// Only the lowest bit, or 0 if there is none.
fn lowest(f: &mut Builder, bits: Var<X>) -> Val<X> {
    let zero = f.constant::<X>(0);
    let negative = f.sub_x(zero, bits);
    f.and_x(bits, negative)
}
