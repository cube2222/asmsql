//! Texts within a printed list, as in DuckDB: with quotes, but only if they could be mistaken for something else without them.
//!
//! ```text
//! a b → a b    a,b → 'a,b'    it's → 'it\'s'    null → 'null'    (nothing) → ''
//! ```

use super::{TextVars, length, new::NewString};
use backend::{B16, Builder, Cond, D2, P, Q, Val, Var, X};
use std::array::from_fn;

/// Anywhere in the text.
const SPECIAL: &[u8] = b"\"'(),:=[\\]{}";

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | 9..=13)
}

/// A simple version.
pub fn simple(text: &[u8]) -> Vec<u8> {
    let is_plain = matches!((text.first(), text.last()), (Some(first), Some(last)) if !is_space(*first) && !is_space(*last))
        && !text.eq_ignore_ascii_case(b"null")
        && !text.iter().any(|byte| SPECIAL.contains(byte));
    if is_plain {
        return text.to_vec();
    }
    let escaped = text.iter().flat_map(|byte| matches!(byte, b'\'' | b'\\').then_some(b'\\').into_iter().chain([*byte]));
    [b'\''].into_iter().chain(escaped).chain([b'\'']).collect()
}

/// The most bytes, from how many the text has.
pub fn longest(len: usize) -> usize {
    2 * len + 2
}

/// Which bytes are special, by both halves of a byte: it is if the rows of both have a bit in common.
fn tables() -> [[u8; 16]; 2] {
    let halves = [2, 3, 5, 7];
    let of_high = from_fn(|high| halves.iter().position(|half| *half == high).map_or(0, |bit| 1 << bit));
    let of_low = from_fn(|low| halves.iter().enumerate().filter(|(_, high)| SPECIAL.contains(&((**high << 4 | low) as u8))).map(|(bit, _)| 1 << bit).sum());
    [of_low, of_high]
}

/// Emits it for a single text, which stays where it is if it doesn't need quotes. This starts new blocks. New ones go to `strings`, which moves on.
pub fn emit(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let result = [text.first, text.rest].map(|number| {
        let number = f.get(number);
        f.variable(number)
    });
    let (quoted, done) = (f.label(), f.label());
    let (start, len) = (text.start(f), length(f, text.first));
    let (start, len) = (f.variable(start), f.variable(len));
    f.branch_zero(len, quoted);
    let last = f.add_p(start, len);
    let last = f.sub_p_imm(last, 1);
    for place in [start.fixed(), last] {
        let byte = f.ldrb(place, 0);
        f.branch_x_imm(byte, Cond::Eq, b' ' as usize, quoted);
        let from_tab = f.sub_x_imm(byte, 9);
        f.branch_x_imm(from_tab, Cond::BelowEq, 13 - 9, quoted);
    }
    // The first 4 bytes, in lowercase if they are letters.
    let bytes = f.lsr_x(text.first, 32);
    let lower = f.constant::<X>(0x2020_2020);
    let bytes = f.orr_x(bytes, lower);
    let null = f.constant::<X>(u32::from_le_bytes(*b"null") as u64);
    let (is_word, has_four) = (f.compare_x(bytes, Cond::Eq, null), f.compare_x_imm(len, Cond::Eq, 4));
    let is_null = f.and_x(is_word, has_four);
    f.branch_not_zero(is_null, quoted);

    let [of_low, of_high] = tables().map(|table| f.constant::<B16>(table));
    let low_half = f.constant::<B16>([0xf; 16]);
    let (at, left) = (f.get(start), f.get(len));
    let (at, left) = (f.variable(at), f.variable(left));
    let next = f.place_here();
    let bytes: Val<B16> = f.ldr_q(at, 0).cast();
    let (low, high) = (f.and(bytes, low_half), f.ushr_16b(bytes, 4));
    let (low, high) = (f.tbl_16b(of_low, low), f.tbl_16b(of_high, high));
    let special = f.cmtst_16b(low, high);
    // With more than 16, all of them count.
    let (most, sixteen) = (f.get(left), f.constant::<X>(16));
    let count = f.select_x(most, Cond::Below, sixteen, most, sixteen);
    let count = f.dup_16b(count);
    let numbers = f.constant::<B16>(from_fn(|i| i as u8));
    let inside: Val<Q> = f.cmhi_16b(count, numbers).cast();
    let special: Val<B16> = f.and(special, inside.cast());
    let any = f.addp_d(special.cast::<D2>());
    let any = f.fmov_x_d(any);
    f.branch_not_zero(any, quoted);
    let after = f.add_p_imm(at, 16);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
    f.jump(done);

    f.place(quoted);
    let new = NewString::new(f, strings);
    let quote = f.constant::<X>(b'\'' as u64);
    f.strb(quote, new.end, 0);
    let after = f.add_p_imm(new.end, 1);
    f.set(new.end, after);
    let (at, left) = (f.get(start), f.get(len));
    let (at, left, end) = (f.variable(at), f.variable(left), f.label());
    f.branch_zero(left, end);
    let next = f.place_here();
    let byte = f.ldrb(at, 0);
    let is_quote = f.compare_x_imm(byte, Cond::Eq, b'\'' as usize);
    let is_backslash = f.compare_x_imm(byte, Cond::Eq, b'\\' as usize);
    let is_escaped = f.orr_x(is_quote, is_backslash);
    // Only stays there if it's needed.
    let backslash = f.constant::<X>(b'\\' as u64);
    f.strb(backslash, new.end, 0);
    let to = f.add_p(new.end, is_escaped);
    f.strb(byte, to, 0);
    let after = f.add_p_imm(to, 1);
    f.set(new.end, after);
    let after = f.add_p_imm(at, 1);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(end);
    let quote = f.constant::<X>(b'\'' as u64);
    f.strb(quote, new.end, 0);
    let after = f.add_p_imm(new.end, 1);
    f.set(new.end, after);
    let numbers = new.finish(f);
    result.iter().zip(numbers).for_each(|(result, number)| f.set(*result, number));
    f.place(done);
    result.map(|number| f.get(number))
}
