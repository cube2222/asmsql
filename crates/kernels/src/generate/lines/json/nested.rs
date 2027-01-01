//! Finds the end of nested objects and lists, and checks them on the way. Also of strings with escaped characters.
//!
//! ```text
//! {"a": ["}\"", 1]}
//! 1     2        10     how many brackets are open
//! ```
//!
//! Brackets of both kinds are the same here, so `[1}` isn't noticed, and neither is a colon in a list, or a comma in place of a colon.
//! That would take a list of all brackets that are open.

use super::tokens::{BLOCK, Reader, Tokens, bits, is, load, without_escaped};
use backend::{Builder, Cond, Label, P, Val, Var, X};
use std::array::from_fn;

/// The bits before the given one.
fn before(f: &mut Builder, bits: Val<X>, place: Val<X>) -> Val<X> {
    let one = f.constant::<X>(1);
    let bit = f.lsl_x_by(one, place);
    let mask = f.sub_x_imm(bit, 1);
    f.and_x(bits, mask)
}

/// How many bits are set.
pub fn count(f: &mut Builder, bits: Val<X>) -> Val<X> {
    let bits = f.fmov_d_x(bits);
    let counts = f.cnt_8b(bits);
    let count = f.uaddlv_16b(counts.cast());
    f.fmov_x_d(count)
}

/// Moves a pointer back to the last character that isn't a space. There has to be one.
pub fn skip_spaces_back(f: &mut Builder, before: Var<P>) {
    let (next, visible) = (f.place_here(), f.label());
    let byte = f.ldrb(before, 0);
    f.branch_x_imm(byte, Cond::Above, b' ' as usize, visible);
    let next_before = f.sub_p_imm(before, 1);
    f.set(before, next_before);
    f.jump(next);
    f.place(visible);
}

/// Goes on if spaces explain what looks wrong at a place: a colon that comes after a string, or a bracket that closes one without
/// anything in it. Otherwise, it jumps. This starts new blocks.
pub fn look_back(f: &mut Builder, place: Var<P>, broken: Label) {
    let was_rare = f.set_rare(true);
    let before = f.sub_p_imm(place, 1);
    let before = f.variable(before);
    skip_spaces_back(f, before);
    let (is_colon, fine) = (f.label(), f.label());
    let (byte, last) = (f.ldrb(place, 0), f.ldrb(before, 0));
    f.branch_x_imm(byte, Cond::Eq, b':' as usize, is_colon);
    // The brackets of both kinds only differ in this bit.
    let bit = f.constant::<X>((b'[' ^ b'{') as u64);
    let (byte, last) = (f.orr_x(byte, bit), f.orr_x(last, bit));
    f.branch_x_imm(byte, Cond::Ne, b'}' as usize, broken);
    f.branch_x_imm(last, Cond::Ne, b'{' as usize, broken);
    f.jump(fine);
    f.place(is_colon);
    let last = f.ldrb(before, 0);
    f.branch_x_imm(last, Cond::Ne, b'"' as usize, broken);
    f.set_rare(was_rare);
    f.place(fine);
}

/// Reads the blocks of a nested value, and also finds out what's wrong with brackets and colons.
#[derive(Clone, Copy)]
pub struct Checker {
    reader: Reader,
    /// 1 if the last byte was a bracket that opens something, or the end of a string.
    after_opening: Var<X>,
    after_string: Var<X>,
}

impl Checker {
    pub fn new(f: &mut Builder, reader: Reader) -> Self {
        Checker { reader, after_opening: f.uninitialized(), after_string: f.uninitialized() }
    }

    /// Starts behind the first bracket.
    pub fn start(&self, f: &mut Builder) {
        self.reader.start(f, true);
        let (one, zero) = (f.mov_x_imm(1), f.mov_x_imm(0));
        f.set(self.after_opening, one);
        f.set(self.after_string, zero);
    }

    /// See [`Reader::tokens`]. Whatever is wrong may only look like that, see [`look_back_all`].
    pub fn tokens(&self, f: &mut Builder, at: Var<P>, escapes: bool) -> Tokens {
        let tokens = self.reader.tokens(f, at, escapes);
        // A bracket can close one without anything in it.
        let after_openings = f.add_x_lsl(self.after_opening, tokens.opening, 1);
        let next = f.lsr_x(tokens.opening, 63);
        f.set(self.after_opening, next);
        let empty = f.and_x(tokens.closing, after_openings);
        let wrong = f.bic_x(tokens.wrong, empty);
        // A colon has to come right after a string. If there are spaces in between, it only looks wrong.
        let ends = f.bic_x(tokens.quotes, tokens.in_strings);
        let after_strings = f.add_x_lsl(self.after_string, ends, 1);
        let next = f.lsr_x(ends, 63);
        f.set(self.after_string, next);
        let apart = f.bic_x(tokens.colons, after_strings);
        let wrong = f.orr_x(wrong, apart);
        let wrong = f.orr_x(wrong, tokens.breaks);
        Tokens { wrong, ..tokens }
    }

    /// See [`Reader::skip_text`].
    pub fn skip_text(&self, f: &mut Builder, at: Var<P>, again: Label) {
        self.reader.skip_text(f, at, again);
    }
}

/// Moves a pointer from behind the first bracket of a nested value to behind the last one. If the line ends before that, or
/// something is wrong with the value, it jumps to `broken`. The reader has to start again after this. This starts new blocks.
pub fn skip_nested(f: &mut Builder, reader: Reader, at: Var<P>, broken: Label) {
    let checker = Checker::new(f, reader);
    checker.start(f);
    let one = f.mov_x_imm(1);
    let depth = f.variable(one);
    let [opening, closing, wrong]: [Var<X>; 3] = from_fn(|_| f.uninitialized());
    let [block, go_on, looks_wrong, is_fine, last, close, found, done] = from_fn(|_| f.label());

    f.place(block);
    for escapes in [false, true] {
        f.set_rare(escapes);
        let tokens = checker.tokens(f, at, escapes);
        f.set(opening, tokens.opening);
        f.set(closing, tokens.closing);
        f.set(wrong, tokens.wrong);
        let closed = count(f, tokens.closing);
        f.branch_x(closed, Cond::AboveEq, depth, last);
        f.jump(go_on);
    }
    f.set_rare(false);

    f.place(go_on);
    f.branch_not_zero(wrong, looks_wrong);
    f.place(is_fine);
    let (opened, closed) = (count(f, opening.fixed()), count(f, closing.fixed()));
    let next = f.add_x(depth, opened);
    let next = f.sub_x(next, closed);
    f.set(depth, next);
    let next = f.add_p_imm(at, BLOCK);
    f.set(at, next);
    f.jump(block);

    // This could be the last block. The end is the first bracket that closes as many as were opened.
    f.place(last);
    let left = f.get(closing);
    let zero = f.mov_x_imm(0);
    let (left, closed, place) = (f.variable(left), f.variable(zero), f.variable(zero));
    f.place(close);
    f.branch_zero(left, go_on);
    let next = f.trailing_zeros_x(left);
    f.set(place, next);
    let others = f.sub_x_imm(left, 1);
    let others = f.and_x(left, others);
    f.set(left, others);
    let more = f.add_x_imm(closed, 1);
    f.set(closed, more);
    let opened = before(f, opening.fixed(), place.fixed());
    let opened = count(f, opened);
    let opened = f.add_x(depth, opened);
    f.branch_x(opened, Cond::Ne, closed, close);
    // What comes after the last bracket doesn't matter.
    let ones = f.constant::<X>(u64::MAX);
    let after = f.eor_x(place, ones);
    let until_end = f.lsl_x_by(wrong, after);
    f.branch_zero(until_end, found);
    let until_end = f.lsr_x_by(until_end, after);
    f.set(wrong, until_end);
    look_back_all(f, at, wrong, broken);
    f.place(found);
    let end = f.add_p(at, place);
    let end = f.add_p_imm(end, 1);
    f.set(at, end);
    f.jump(done);

    f.place(looks_wrong);
    look_back_all(f, at, wrong, broken);
    f.jump(is_fine);
    checker.skip_text(f, at, block);
    f.place(done);
}

/// Does that for all of these places in the block at `at`. There has to be at least one.
pub fn look_back_all(f: &mut Builder, at: Var<P>, places: Var<X>, broken: Label) {
    let next = f.place_here();
    let first = f.trailing_zeros_x(places);
    let place = f.add_p(at, first);
    let place = f.variable(place);
    let others = f.sub_x_imm(places, 1);
    let others = f.and_x(places, others);
    f.set(places, others);
    look_back(f, place, broken);
    f.branch_not_zero(places, next);
}

/// Moves a pointer from behind the first quote of a string to behind the last one, or jumps to `broken`. This starts new blocks.
pub fn skip_string(f: &mut Builder, at: Var<P>, broken: Label) {
    let zero = f.mov_x_imm(0);
    let (carry, ends, found) = (f.variable(zero), f.uninitialized::<X>(), f.label());
    let block = f.place_here();
    let bytes = load(f, at.fixed());
    let [quotes, breaks, slashes] = [b'"', b'\n', b'\\'].map(|byte| {
        let hits = is(f, bytes, byte);
        bits(f, hits)
    });
    let quotes = without_escaped(f, quotes, slashes, carry);
    let next = f.orr_x(quotes, breaks);
    f.set(ends, next);
    f.branch_not_zero(next, found);
    let next = f.add_p_imm(at, BLOCK);
    f.set(at, next);
    f.jump(block);

    f.place(found);
    let place = f.trailing_zeros_x(ends);
    let place = f.add_p(at, place);
    let byte = f.ldrb(place, 0);
    let after = f.add_p_imm(place, 1);
    f.set(at, after);
    f.branch_x_imm(byte, Cond::Ne, b'"' as usize, broken);
}
