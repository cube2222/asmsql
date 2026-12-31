//! Decodes texts whose codes stand for several bytes each, and finds the texts among them.

use super::generate::advance;
use backend::{BitRange, Builder, Cond, Function, P, Val, Var, X};
use extension::{Bytes, SHORT_TEXT};

/// The most bytes that a code of OnPair stands for. So many are always written, and what's too much is overwritten by the next code.
pub const LONGEST_TOKEN: usize = 16;

/// The most bytes that a code of FSST stands for.
pub const LONGEST_SYMBOL: usize = 8;

/// Says that the next byte isn't a code, but only stands for itself.
pub const ESCAPE: usize = 255;

/// How many codes are looked up in each round.
const PAIRS_AT_ONCE: usize = 4;
const CODES_AT_ONCE: usize = 8;

/// How many bytes [`codes`] can write after its limit.
pub const AFTER_LIMIT: usize = (CODES_AT_ONCE + 1) * LONGEST_SYMBOL;

/// For OnPair: takes codes with 32 bits, how many there are, a token for each code that has this number of bits, how long these are with one byte each, and where the texts go. Returns where they end.
///
/// All other bits of a code are left out, so nobody has to check whether there's a token for it. Each of them has [`LONGEST_TOKEN`] bytes, although most are shorter. In the file, they come right after
/// each other, but looking up where they start takes 20 to 45% longer.
pub fn pairs(bits: usize) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (codes, left, tokens, lengths, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>(), f.parameter::<P>());
    let write = |f: &mut Builder, two: Val<X>, first: usize| {
        let code = f.ubfx_x(two, BitRange { start: first as u32, len: bits as u32 });
        let (token, len) = (f.ldr_q_at(tokens, code), f.ldrb_at(lengths, code));
        f.str_q(token, out, 0);
        let end = f.add_p(out, len);
        f.set(out, end);
    };
    let (rest, one, end) = (f.label(), f.label(), f.label());
    f.branch_x_imm(left, Cond::Below, PAIRS_AT_ONCE, rest);
    let next = f.place_here();
    let (first, second) = f.ldp_x(codes, 0);
    for two in [first, second] {
        write(f, two, 0);
        write(f, two, 32);
    }
    advance(f, codes, 4 * PAIRS_AT_ONCE);
    let fewer = f.sub_x_imm(left, PAIRS_AT_ONCE);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::AboveEq, PAIRS_AT_ONCE, next);
    f.place(rest);
    f.branch_zero(left, end);
    f.place(one);
    let code = f.ldr_w(codes, 0);
    write(f, code, 0);
    advance(f, codes, 4);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, one);
    f.place(end);
    return_place(f, out);
    builder.finish()
}

/// For FSST: takes the codes, where they end, 256 symbols with 8 bytes each, their lengths with one byte each, where the texts go, and from where on no more can begin. Returns where they end, or 0 if
/// they need more room than that, or if the codes end after an [`ESCAPE`].
pub fn codes() -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let [next, end, symbols, lengths, out, limit] = [0; 6].map(|_| f.parameter::<P>());
    let write = |f: &mut Builder, code: Val<X>| {
        let (symbol, len) = (f.ldr_x_at(symbols, code), f.ldrb_at(lengths, code));
        f.str_x(symbol, out, 0);
        let end = f.add_p(out, len);
        f.set(out, end);
    };
    // Where there's certainly another round.
    let last = f.sub_p_imm(end, CODES_AT_ONCE - 1);
    let last = f.variable(last);
    // If one of the codes is an escape, it's one code after the other until this one.
    let (until, code) = (f.uninitialized::<P>(), f.uninitialized::<X>());
    let (rest, one, single, failed, done) = (f.label(), f.label(), f.label(), f.label(), f.label());
    let start = f.place_here();
    f.branch_p(next, Cond::AboveEq, last, rest);
    f.branch_p(out, Cond::Above, limit, failed);
    let all = f.ldr_x(next, 0);
    // The highest bit of the first byte that's 255. Later ones can also be wrong.
    let (ones, highest) = (f.constant::<X>(0x0101_0101_0101_0101), f.constant::<X>(0x8080_8080_8080_8080));
    let plus_one = f.add_x(all, ones);
    let has_escape = f.bic_x(all, plus_one);
    let has_escape = f.and_x(has_escape, highest);
    let after = f.add_p_imm(next, CODES_AT_ONCE);
    f.set(until, after);
    f.branch_not_zero(has_escape, one);
    for number in 0..CODES_AT_ONCE {
        let code = f.ubfx_x(all, BitRange { start: 8 * number as u32, len: 8 });
        write(f, code);
    }
    let after = f.get(until);
    f.set(next, after);
    f.jump(start);

    f.place(rest);
    let after = f.get(end);
    f.set(until, after);
    f.branch_p(next, Cond::AboveEq, end, done);
    f.place(one);
    f.branch_p(out, Cond::Above, limit, failed);
    let first = f.ldrb(next, 0);
    f.set(code, first);
    advance(f, next, 1);
    f.branch_x_imm(code, Cond::Ne, ESCAPE, single);
    f.branch_p(next, Cond::AboveEq, end, failed);
    let byte = f.ldrb(next, 0);
    f.strb(byte, out, 0);
    advance(f, next, 1);
    advance(f, out, 1);
    let more = f.label();
    f.jump(more);
    f.place(single);
    let same = f.get(code);
    write(f, same);
    f.place(more);
    f.branch_p(next, Cond::Below, until, one);
    f.jump(start);

    f.place(done);
    return_place(f, out);
    f.place(failed);
    let nothing = f.mov_x_imm(0);
    f.ret(nothing);
    builder.finish()
}

/// Takes the lengths of texts that come right after each other, with 32 bits each, how many there are (at least one), where the first one starts, and where the [`Bytes`] go. Reads 16 bytes from the start
/// of each.
pub fn find() -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (lengths, left, start, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let (kept, longest) = (f.constant::<P>(KEPT.as_ptr() as u64), f.constant::<X>(SHORT_TEXT as u64));
    let zero = f.constant::<P>(0);
    let next = f.place_here();
    let len = f.ldr_w(lengths, 0);
    let (first, rest) = (f.ldr_x(start, 0), f.ldur_x(start, 4));
    let row = f.select_x(len, Cond::Above, longest, longest, len);
    let kept = f.add_p_scaled(kept, row, 4);
    let (first_kept, rest_kept) = f.ldp_x(kept, 0);
    let first = f.add_x_lsl(len, first, 32);
    let (first, rest) = (f.and_x(first, first_kept), f.and_x(rest, rest_kept));
    let address = f.distance(start, zero);
    let rest = f.select_x(len, Cond::Above, longest, address, rest);
    f.stp_x(first, rest, out, 0);
    let after = f.add_p(start, len);
    f.set(start, after);
    advance(f, lengths, 4);
    advance(f, out, size_of::<Bytes>());
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    let nothing = f.mov_x_imm(0);
    f.ret(nothing);
    builder.finish()
}

/// Which bits of [`Bytes`] belong to a text, given its length. Those of long ones don't matter for the second half.
static KEPT: [[u64; 2]; SHORT_TEXT + 1] = {
    let mut table = [[0; 2]; SHORT_TEXT + 1];
    let mut len = 0;
    while len <= SHORT_TEXT {
        let bits = if len == SHORT_TEXT { u128::MAX } else { (1 << (32 + 8 * len)) - 1 };
        table[len] = [bits as u64, (bits >> 64) as u64];
        len += 1;
    }
    table
};

fn return_place(f: &mut Builder, place: Var<P>) {
    let zero = f.constant::<P>(0);
    let place = f.distance(place, zero);
    f.ret(place);
}
