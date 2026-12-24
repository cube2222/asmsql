//! Finds the end of nested objects and lists, and of strings with escaped characters.
//!
//! Brackets only count outside of strings, so this has to know which bytes are in one. That takes the same few instructions for
//! any 64 bytes, whatever is in them:
//!
//! ```text
//! {"a": ["}\"", 1]}
//!  1 1   1    1        quotes that aren't escaped
//!  11    1111          in a string: an odd number of them up to here
//!       1         1    brackets that open something, or close it
//! ```

use super::super::nibbles;
use backend::{B16, Builder, Cond, Label, P, Val, Var, X};
use std::array::from_fn;

/// How many bytes are looked at together.
pub const BLOCK: usize = 64;

pub type Block = [Val<B16>; BLOCK / 16];

pub fn load(f: &mut Builder, at: Val<P>) -> Block {
    let [(a, b), (c, d)] = [0, 32].map(|from| f.ldp_q(at, from));
    [a, b, c, d].map(|bytes| bytes.cast())
}

/// Where these bytes are the same as this one.
pub fn is(f: &mut Builder, block: Block, byte: u8) -> Block {
    let byte = f.constant::<B16>([byte; 16]);
    block.map(|bytes| f.cmeq_16b(bytes, byte))
}

/// Makes brackets of both kinds the same: `[` becomes `{`, and `]` becomes `}`. Nothing else does.
pub fn fold_brackets(f: &mut Builder, block: Block) -> Block {
    let bit = f.constant::<B16>([b'[' ^ b'{'; 16]);
    block.map(|bytes| f.orr(bytes, bit))
}

/// Something other than 0 if any byte of a comparison is a hit.
pub fn any(f: &mut Builder, hits: Block) -> Val<X> {
    let any = hits.into_iter().reduce(|a, b| f.orr(a, b)).unwrap();
    // The sum of both halves is only 0 if they are.
    let any = f.addp_d(any.cast());
    f.fmov_x_d(any)
}

/// A bit for each byte of a comparison.
pub fn bits(f: &mut Builder, hits: Block) -> Val<X> {
    let bits = f.constant::<B16>(from_fn(|i| 1 << (i % 8)));
    let [a, b, c, d] = hits.map(|hits| f.and(hits, bits));
    let (low, high) = (f.addp_16b(a, b), f.addp_16b(c, d));
    let all = f.addp_16b(low, high);
    let all = f.addp_16b(all, all);
    f.fmov_x_d(all.cast())
}

/// The bits before the given one.
fn before(f: &mut Builder, bits: Val<X>, place: Val<X>) -> Val<X> {
    let one = f.constant::<X>(1);
    let bit = f.lsl_x_by(one, place);
    let mask = f.sub_x_imm(bit, 1);
    f.and_x(bits, mask)
}

fn count(f: &mut Builder, bits: Val<X>) -> Val<X> {
    let bits = f.fmov_d_x(bits);
    let counts = f.cnt_8b(bits);
    let count = f.uaddlv_16b(counts.cast());
    f.fmov_x_d(count)
}

/// The characters that come after a backslash which isn't escaped itself, given the backslashes. `carry` is 1 if the block before
/// ended with such a backslash.
fn escaped(f: &mut Builder, slashes: Val<X>, carry: Var<X>) -> Val<X> {
    let even = f.constant::<X>(0x5555_5555_5555_5555);
    let slashes = f.bic_x(slashes, carry);
    // In several in a row, every second one is escaped. So it matters whether the first one has an even place.
    let after = f.lsl_x(slashes, 1);
    let starts = f.bic_x(slashes, after);
    let even_starts = f.and_x(starts, even);
    // Adding 1 to the first one clears all of them, and sets the bit after them.
    let sum = f.add_x(slashes, even_starts);
    let from_even = f.bic_x(slashes, sum);
    let from_odd = f.eor_x(slashes, from_even);
    let (escapes, others) = (f.and_x(from_even, even), f.bic_x(from_odd, even));
    let escapes = f.orr_x(escapes, others);
    let escaped = f.lsl_x(escapes, 1);
    let escaped = f.orr_x(escaped, carry);
    let next = f.lsr_x(escapes, 63);
    f.set(carry, next);
    escaped
}

/// Moves a pointer from behind the first bracket of a nested value to behind the last one. If the line ends before that, it jumps
/// to `broken`. This starts new blocks.
pub fn skip_nested(f: &mut Builder, at: Var<P>, broken: Label) {
    let (one, zero) = (f.mov_x_imm(1), f.mov_x_imm(0));
    // All bits of `in_string` are set if the last block ended in a string.
    let (depth, in_string, carry) = (f.variable(one), f.variable(zero), f.variable(zero));
    let [quotes, opening, closing, breaks]: [Var<X>; 4] = from_fn(|_| f.uninitialized());
    let (plain, go_on, last, close, found) = (f.label(), f.label(), f.label(), f.label(), f.label());

    let block = f.place_here();
    let bytes = load(f, at.fixed());
    let folded = fold_brackets(f, bytes);
    for (variable, bytes, byte) in [(quotes, bytes, b'"'), (opening, folded, b'{'), (closing, folded, b'}')] {
        let hits = is(f, bytes, byte);
        let places = bits(f, hits);
        f.set(variable, places);
    }
    let hits = is(f, bytes, b'\n');
    let any_break = any(f, hits);
    f.set(breaks, any_break);
    let slashes = is(f, bytes, b'\\');
    let any_slash = any(f, slashes);
    let any_slash = f.orr_x(any_slash, carry);
    f.branch_zero(any_slash, plain);
    let slashes = bits(f, slashes);
    let escaped = escaped(f, slashes, carry);
    let real = f.bic_x(quotes, escaped);
    f.set(quotes, real);

    f.place(plain);
    let ones = f.constant::<X>(u64::MAX);
    let (low, ones) = (f.fmov_d_x(quotes.fixed()), f.fmov_d_x(ones));
    let strings = f.pmull_1q(low, ones);
    let strings = f.fmov_x_d(strings.cast());
    let strings = f.eor_x(strings, in_string);
    let end = f.asr_x(strings, 63);
    f.set(in_string, end);
    let (opened, closed) = (f.bic_x(opening, strings), f.bic_x(closing, strings));
    f.set(opening, opened);
    f.set(closing, closed);
    let closed = count(f, closed);
    f.branch_x(closed, Cond::AboveEq, depth, last);

    f.place(go_on);
    let (opened, closed) = (count(f, opening.fixed()), count(f, closing.fixed()));
    let next = f.add_x(depth, opened);
    let next = f.sub_x(next, closed);
    f.set(depth, next);
    let next = f.add_p_imm(at, BLOCK);
    f.set(at, next);
    f.branch_zero(breaks, block);
    f.jump(broken);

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

    f.branch_zero(breaks, found);
    let bytes = load(f, at.fixed());
    let hits = is(f, bytes, b'\n');
    let hits = bits(f, hits);
    let hits = before(f, hits, place.fixed());
    f.branch_not_zero(hits, broken);
    f.place(found);
    let end = f.add_p(at, place);
    let end = f.add_p_imm(end, 1);
    f.set(at, end);
}

/// Moves a pointer from behind the first quote of a string to behind the last one, or jumps to `broken`. This starts new blocks.
pub fn skip_string(f: &mut Builder, at: Var<P>, broken: Label) {
    let (found, done) = (f.label(), f.label());
    let places: Var<X> = f.uninitialized();
    let next = f.place_here();
    let bytes: Val<B16> = f.ldr_q(at, 0).cast();
    let hits = [b'"', b'\\', b'\n'].map(|byte| {
        let byte = f.constant::<B16>([byte; 16]);
        f.cmeq_16b(bytes, byte)
    });
    let hits = hits.into_iter().reduce(|a, b| f.orr(a, b)).unwrap();
    let hits = nibbles(f, hits);
    f.set(places, hits);
    f.branch_not_zero(places, found);
    let after = f.add_p_imm(at, 16);
    f.set(at, after);
    f.jump(next);

    f.place(found);
    let place = f.trailing_zeros_x(places);
    let place = f.lsr_x(place, 2);
    let place = f.add_p(at, place);
    let (byte, escaped) = (f.ldrb(place, 0), f.ldrb(place, 1));
    let after = f.add_p_imm(place, 1);
    f.set(at, after);
    f.branch_x_imm(byte, Cond::Eq, b'"' as usize, done);
    f.branch_x_imm(byte, Cond::Eq, b'\n' as usize, broken);
    // The one after it can also be a quote.
    f.branch_x_imm(escaped, Cond::Eq, b'\n' as usize, broken);
    let after = f.add_p_imm(place, 2);
    f.set(at, after);
    f.jump(next);
    f.place(done);
}
