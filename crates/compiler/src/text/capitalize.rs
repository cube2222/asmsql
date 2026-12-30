//! `initcap`: the first letter of each word in uppercase, and all others in lowercase. As in PostgreSQL, words are letters and digits next to each other.
//!
//! In ASCII, both cases of a letter only differ in one bit, and that bit is the same as whether another letter or digit comes before it. So
//! that also works for 16 bytes at once. Strings with other characters go one by one.

use super::{
    Case, SHORT_TEXT, TextVars, address,
    case::{Character, LAST},
    length,
    regex::parse::{Set, unicode},
    text_at,
};
use crate::generate::first_bytes;
use backend::{B16, BitRange, Builder, Cond, D2, Mask, P, Q, Val, Var, X};
use std::{array::from_fn, ops::Range, sync::LazyLock};

/// The bit that lowercase letters have.
const LOWER: u8 = 0x20;

/// Letters and digits, as in regular expressions. Rust's own list can be from another version of Unicode, and asking it for each character takes longer than most queries.
static LETTERS_AND_DIGITS: LazyLock<Set> = LazyLock::new(|| unicode(r"[\p{Alphabetic}\p{N}]").expect("it exists"));

/// All characters after the last one with a case are letters.
fn is_in_word(char: char) -> bool {
    char as u32 > LAST || LETTERS_AND_DIGITS.contains(char as u32)
}

/// The same with a bit for each character. The last word is for all after them.
static IN_WORD: LazyLock<Vec<u64>> = LazyLock::new(|| {
    let mut words = vec![0; (LAST as usize >> 6) + 1];
    for (from, to) in LETTERS_AND_DIGITS.0.iter().filter(|(from, _)| *from <= LAST) {
        (*from..=(*to).min(LAST)).for_each(|char| words[char as usize >> 6] |= 1 << (char & 63));
    }
    words.into_iter().chain([u64::MAX]).collect()
});

pub fn memory() -> Vec<Range<usize>> {
    let range = IN_WORD.as_ptr_range();
    [vec![range.start as usize..range.end as usize], Case::Upper.memory(), Case::Lower.memory()].concat()
}

/// A simple version, for tests and constants.
pub fn simple(text: &[u8]) -> Vec<u8> {
    let (mut result, mut has_word) = (vec![], false);
    for chunk in text.utf8_chunks() {
        for char in chunk.valid().chars() {
            let changed = if has_word { Case::Lower } else { Case::Upper }.change(char);
            result.extend(changed.to_string().bytes());
            has_word = is_in_word(char);
        }
        result.extend(chunk.invalid());
    }
    result
}

/// Emits it for a single string. This starts new blocks. New strings go to `strings`, which moves on.
pub fn emit(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let (long, others, done) = (f.label(), f.label(), f.label());
    let len = length(f, text.first);
    let len = f.variable(len);
    let from = f.add_p_imm(text.place, 4);
    let from = f.variable(from);
    let result: [Var<X>; 2] = from_fn(|_| f.uninitialized());
    let none = f.constant::<B16>([0; 16]);
    let last_ascii = f.constant::<B16>([0x7f; 16]);
    let is_any_other = |f: &mut Builder, bytes: Val<B16>| {
        let bits = f.cmhi_16b(bytes, last_ascii);
        // The sum of both halves is only 0 if they are, as all bits of a byte are the same.
        let any = f.addp_d(bits.cast::<D2>());
        f.fmov_x_d(any)
    };
    f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);

    // The bytes come after the length, which isn't part of any word.
    let bytes = f.fmov_d_x(text.first);
    let bytes: Val<B16> = f.ins_high(bytes.cast(), text.rest).cast();
    let inside = f.constant::<B16>(from_fn(|i| if i < 4 { 0 } else { 0xff }));
    let bytes = f.and::<B16>(bytes, inside);
    let (changed, _) = capitalized(f, bytes, none);
    let (first, rest) = (f.fmov_x_d(changed.cast()), f.umov_x_high(changed.cast::<D2>()));
    let first = f.orr_x(first, len);
    result.iter().zip([first, rest]).for_each(|(result, number)| f.set(*result, number));
    let any = is_any_other(f, bytes);
    f.branch_not_zero(any, others);
    f.jump(done);

    f.place(long);
    let start = address(f, text.rest);
    f.set(from, start);
    let (at, to, left) = (f.variable(start), f.get(strings), f.get(len));
    let (to, left) = (f.variable(to), f.variable(left));
    let (seen, before) = (f.variable(none), f.variable(none));
    let next = f.place_here();
    let bytes = f.ldr_q(at, 0);
    // There can be more than 255 left.
    let most = f.constant::<X>(16);
    let count = f.select_x(left, Cond::Below, most, left, most);
    let count = f.variable(count);
    let [inside] = first_bytes(f, count);
    let bytes = f.and::<B16>(bytes.cast::<B16>(), inside.cast::<B16>());
    let more = f.orr::<B16>(seen.fixed(), bytes);
    f.set(seen, more);
    let (changed, in_word) = capitalized(f, bytes, before.fixed());
    f.set(before, in_word);
    f.str_q(changed.cast::<Q>(), to, 0);
    for pointer in [at, to] {
        let after = f.add_p_imm(pointer, 16);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
    let any = is_any_other(f, seen.fixed());
    f.branch_not_zero(any, others);
    let start = f.ldr_w(strings, 0);
    let first = f.add_x_lsl(len, start, 32);
    let zero = f.constant::<P>(0);
    let rest = f.distance(strings, zero);
    result.iter().zip([first, rest]).for_each(|(result, number)| f.set(*result, number));
    let after = f.add_p(strings, len);
    f.set(strings, after);
    f.jump(done);

    f.place(others);
    let end = one_by_one(f, from, len, strings);
    let len = f.distance(end, strings);
    let numbers = text_at(f, len, strings.fixed());
    result.iter().zip(numbers).for_each(|(result, number)| f.set(*result, number));
    let end = f.get(end);
    f.set(strings, end);
    f.place(done);
    result.map(|number| f.get(number))
}

/// Changes 16 bytes, and tells which of them are letters or digits. `before` is the same about the 16 bytes before.
fn capitalized(f: &mut Builder, bytes: Val<B16>, before: Val<B16>) -> (Val<B16>, Val<B16>) {
    let lower = f.constant::<B16>([LOWER; 16]);
    let folded = f.orr::<B16>(bytes, lower);
    let is_between = |f: &mut Builder, bytes: Val<B16>, first: u8, last: u8| {
        let (first_one, count) = (f.constant::<B16>([first; 16]), f.constant::<B16>([last - first + 1; 16]));
        let distance = f.sub_16b(bytes, first_one);
        f.cmhi_16b(count, distance)
    };
    let (is_letter, is_digit) = (is_between(f, folded, b'a', b'z'), is_between(f, bytes, b'0', b'9'));
    let in_word = f.orr::<B16>(is_letter, is_digit);
    let has_word = f.ext_16b(before, in_word, 15);
    let wrong = f.eor::<B16>(bytes, has_word);
    let bits = f.and::<B16>(is_letter, lower);
    let bits = f.and::<B16>(wrong, bits);
    (f.eor(bytes, bits), in_word)
}

/// Changes any string, and returns where the new one ends.
fn one_by_one(f: &mut Builder, from: Var<P>, len: Var<X>, strings: Var<P>) -> Var<P> {
    let [upper, lower] = [Case::Upper, Case::Lower].map(Case::table);
    let zero = f.constant::<X>(0);
    let (to, left) = (f.get(strings), f.get(len));
    let (to, left, has_word) = (f.variable(to), f.variable(left), f.variable(zero));
    let (other, done) = (f.label(), f.label());
    let next = f.place_here();
    f.branch_x_imm(left, Cond::Le, 0, done);
    let byte = f.ldrb(from, 0);
    f.branch_x_imm(byte, Cond::AboveEq, 0x80, other);
    let folded = f.orr_x_imm(byte, Mask(BitRange { start: LOWER.ilog2(), len: 1 }));
    let is_between = |f: &mut Builder, byte: Val<X>, first: u8, last: u8| {
        let (first_one, count) = (f.constant::<X>(first as u64), f.constant::<X>((last - first + 1) as u64));
        let distance = f.sub_x(byte, first_one);
        f.compare_x(distance, Cond::Below, count)
    };
    let (is_letter, is_digit) = (is_between(f, folded, b'a', b'z'), is_between(f, byte, b'0', b'9'));
    let one = f.constant::<X>(1);
    let is_first = f.sub_x(one, has_word);
    let bit = f.lsl_x(is_first, LOWER.ilog2() as usize);
    let changed = f.bic_x(folded, bit);
    let changed = f.select_x(is_letter, Cond::Ne, zero, changed, byte);
    f.strb(changed, to, 0);
    let in_word = f.orr_x(is_letter, is_digit);
    f.set(has_word, in_word);
    for pointer in [from, to] {
        let after = f.add_p_imm(pointer, 1);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.jump(next);

    f.place(other);
    let Character { size, bytes, page, last } = Character::read(f, from);
    let most = f.constant::<X>(IN_WORD.len() as u64 - 1);
    let place = f.select_x(page, Cond::Above, most, most, page);
    let words = f.constant::<P>(IN_WORD.as_ptr() as u64);
    let bits = f.ldr_x_at(words, place);
    let bit = f.lsr_x_by(bits, last);
    let in_word = f.and_x_imm(bit, Mask(BitRange { start: 0, len: 1 }));
    let most = f.constant::<X>(upper.pages.len() as u64 - 1);
    let page = f.select_x(page, Cond::Above, most, most, page);
    let mut pointers = |of: fn(&super::case::Table) -> u64| {
        let [upper, lower] = [upper, lower].map(|table| f.constant::<P>(of(table)));
        f.select_p(has_word, Cond::Ne, zero, lower, upper)
    };
    let pages = pointers(|table| table.pages.as_ptr() as u64);
    let entries = pointers(|table| table.entries.as_ptr() as u64);
    let page = f.ldrh_at(pages, page);
    let entry = f.add_x_lsl(last, page, 6);
    let entry = f.ldr_w_at(entries, entry);
    let changed = f.eor_x(bytes, entry);
    f.str_w(changed, to, 0);
    let unused = f.leading_zeros_x(changed);
    let unused = f.lsr_x(unused, 3);
    let eight = f.constant::<X>(8);
    let new_size = f.sub_x(eight, unused);
    let after = f.add_p(to, new_size);
    f.set(to, after);
    let after = f.add_p(from, size);
    f.set(from, after);
    f.set(has_word, in_word);
    let fewer = f.sub_x(left, size);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
    to
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_has_all_letters_and_digits() {
        let different = ('\0'..=char::from_u32(LAST).unwrap()).find(|char| (IN_WORD[*char as usize >> 6] >> (*char as usize & 63) & 1 == 1) != is_in_word(*char));
        assert_eq!(different, None);
    }
}
