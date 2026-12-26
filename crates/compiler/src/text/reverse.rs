//! `reverse`, character by character.
//!
//! Turning around all bytes only takes one step for 16 of them. That's right for ASCII. In all other characters, the bytes come out in
//! the wrong order, so these are turned around once more:
//!
//! ```text
//! aé€b → a C3 A9 E2 82 AC b → b AC 82 E2 A9 C3 a → b E2 82 AC C3 A9 a → b€éa
//! ```

use super::{SHORT_TEXT, TextVars, WorkSize, address, length, new::NEW_TEXT_SLACK, text_at};
use crate::generate::first_bytes;
use backend::{B16, Builder, Cond, D2, P, Q, Val, Var, X};
use std::array::from_fn;

/// A simple version, for tests and constants. Bytes that aren't valid can be anywhere.
pub fn simple(text: &[u8]) -> Vec<u8> {
    match str::from_utf8(text) {
        Ok(text) => text.chars().rev().collect::<String>().into_bytes(),
        Err(_) => text.iter().rev().copied().collect(),
    }
}

pub fn work_size(lens: impl Iterator<Item = usize>) -> WorkSize {
    // Some short strings start a bit later than where the one before ends.
    WorkSize { strings: lens.map(|len| len + 4).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() }
}

/// Emits it for a single string. This starts new blocks. New strings go to `strings`, which moves on.
pub fn emit(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let (long, others, done) = (f.label(), f.label(), f.label());
    let len = length(f, text.first);
    let len = f.variable(len);
    let start = f.uninitialized::<P>();
    let result: [Var<X>; 2] = from_fn(|_| f.uninitialized());
    let (last_ascii, iota) = (f.constant::<B16>([0x7f; 16]), f.constant::<B16>(from_fn(|i| i as u8)));
    let is_any_other = |f: &mut Builder, bytes: Val<B16>| {
        let bits = f.cmhi_16b(bytes, last_ascii);
        // The sum of both halves is only 0 if they are, as all bits of a byte are the same.
        let any = f.addp_d(bits.cast::<D2>());
        f.fmov_x_d(any)
    };
    f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);

    // The bytes come after the length, which is left out.
    let bytes = f.fmov_d_x(text.first);
    let bytes: Val<B16> = f.ins_high(bytes.cast(), text.rest).cast();
    let inside = f.constant::<B16>(from_fn(|i| if i < 4 { 0 } else { 0xff }));
    let bytes = f.and::<B16>(bytes, inside);
    // The last one goes to place 4, and so on. After the first one come zeros.
    let last = f.add_x_imm(len, 7);
    let last = f.dup_16b(last);
    let places = f.sub_16b(last, iota);
    let turned = f.tbl_16b(bytes, places);
    let turned = f.and::<B16>(turned, inside);
    let (first, rest) = (f.fmov_x_d(turned.cast()), f.umov_x_high(turned.cast::<D2>()));
    let first = f.orr_x(first, len);
    let any = is_any_other(f, bytes);
    f.stp_x(first, rest, strings, 0);
    result.iter().zip([first, rest]).for_each(|(result, number)| f.set(*result, number));
    f.branch_zero(any, done);
    let from = f.add_p_imm(strings, 4);
    f.set(start, from);
    f.jump(others);

    // The last bytes go first. They are fewer than 16, and what's written after them is replaced by the next ones.
    f.place(long);
    let from = f.get(strings);
    f.set(start, from);
    let from = address(f, text.rest);
    let count = f.and_x_imm(len, backend::Mask(backend::BitRange { start: 0, len: 4 }));
    let count = f.variable(count);
    let whole = f.sub_x(len, count);
    let from = f.add_p(from, whole);
    let (from, left) = (f.variable(from), f.variable(whole));
    let bytes = f.ldr_q(from, 0);
    let [inside] = first_bytes(f, count);
    let bytes = f.and::<B16>(bytes.cast::<B16>(), inside.cast::<B16>());
    let seen = f.variable(bytes);
    let last = f.sub_x_imm(count, 1);
    let last = f.dup_16b(last);
    let places = f.sub_16b(last, iota);
    let turned = f.tbl_16b(bytes, places);
    f.str_q(turned.cast::<Q>(), strings, 0);
    let to = f.add_p(strings, count);
    let to = f.variable(to);
    // There are at least 13 bytes, but not always 16.
    let (next, end) = (f.label(), f.label());
    f.place(next);
    f.branch_zero(left, end);
    let before = f.sub_p_imm(from, 16);
    f.set(from, before);
    let bytes = f.ldr_q(from, 0).cast::<B16>();
    let more = f.orr::<B16>(seen.fixed(), bytes);
    f.set(seen, more);
    let backwards = f.constant::<B16>(from_fn(|i| 15 - i as u8));
    let turned = f.tbl_16b(bytes, backwards);
    f.str_q(turned.cast::<Q>(), to, 0);
    let after = f.add_p_imm(to, 16);
    f.set(to, after);
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.jump(next);
    f.place(end);
    let any = is_any_other(f, seen.fixed());
    f.branch_not_zero(any, others);
    finish(f, start, len, strings, result);
    f.jump(done);

    f.place(others);
    turn_characters(f, start, len);
    finish(f, start, len, strings, result);
    f.place(done);
    result.map(|number| f.get(number))
}

fn finish(f: &mut Builder, start: Var<P>, len: Var<X>, strings: Var<P>, result: [Var<X>; 2]) {
    let numbers = text_at(f, len.fixed(), start.fixed());
    result.iter().zip(numbers).for_each(|(result, number)| f.set(*result, number));
    let after = f.add_p(start, len);
    f.set(strings, after);
}

/// Turns around the bytes of all characters that have several, 4 bytes at a time.
fn turn_characters(f: &mut Builder, start: Var<P>, len: Var<X>) {
    let zero = f.mov_x_imm(0);
    let at = f.variable(zero);
    let (is_ascii, done) = (f.label(), f.label());
    let next = f.place_here();
    f.branch_x(at, Cond::AboveEq, len, done);
    let place = f.add_p(start, at);
    let bytes = f.ldur_w(place, 0);
    let bits = f.constant::<X>(0x8080_8080);
    let others = f.and_x(bytes, bits);
    // Up to the first byte that isn't ASCII.
    let skipped = f.trailing_zeros_x(others);
    let skipped = f.lsr_x(skipped, 3);
    let skipped = f.variable(skipped);
    f.branch_not_zero(skipped, is_ascii);

    // The first byte of the character comes last here. It's the only one that starts with two ones.
    let shifted = f.lsl_x(bytes, 1);
    let firsts = f.and_x(bytes, shifted);
    let firsts = f.and_x(firsts, bits);
    let before = f.trailing_zeros_x(firsts);
    let before = f.lsr_x(before, 3);
    let size = f.add_x_imm(before, 1);
    // If there's none, the text isn't valid.
    let (one, most) = (f.constant::<X>(1), f.constant::<X>(4));
    let size = f.select_x(size, Cond::Above, most, one, size);
    let bits = f.lsl_x(size, 3);
    let all = f.constant::<X>(64);
    let missing = f.sub_x(all, bits);
    let turned = f.rev_x(bytes);
    let turned = f.lsr_x_by(turned, missing);
    let whole = f.constant::<X>(u64::MAX);
    let after = f.lsl_x_by(whole, bits);
    let after = f.and_x(bytes, after);
    let new = f.orr_x(turned, after);
    f.str_w(new, place, 0);
    let after = f.add_x(at, size);
    f.set(at, after);
    f.jump(next);

    f.place(is_ascii);
    let most = f.constant::<X>(4);
    let step = f.select_x(skipped, Cond::Below, most, skipped, most);
    let after = f.add_x(at, step);
    f.set(at, after);
    f.jump(next);
    f.place(done);
}
