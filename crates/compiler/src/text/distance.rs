//! `levenshtein`: how many characters have to be added, left out or replaced to get from one text to another.
//!
//! Usually, that's a table with a row for each character of one text and a column for each one of the other. But neighbors in it differ by at most 1, so two bits for each are enough:
//! whether the number goes up, or down. Then a whole column of 64 numbers is calculated at once, with about 15 instructions ([Myers 1999](https://doi.org/10.1145/316542.316550)).
//!
//! It also needs to know where the shorter text has the next character of the longer one. Others look that up in a table, which first has to be filled for each row. Here, SIMD compares
//! up to 64 characters with it at once.
//!
//! ```text
//! kitten, sitting:  s → ......, i → .1...., t → ..11.., t → ..11.., i → .1...., n → .....1, g → ......
//! ```
//!
//! The kernel takes texts with only ASCII, of which the shorter one has at most 64 characters. All others go to the same in plain Rust, with as many times 64 characters as needed.

use super::{Bytes, TextVars, length, substring::branch_if_not_ascii};
use backend::{B16, BitRange, Builder, Cond, Function, Mask, P, Val, X};

/// How many characters fit in the bits of a number.
const EACH: usize = 64;

/// See [`RowFn`](super::RowFn). It stops at rows that need [`simple`].
pub fn kernel() -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let one = Mask(BitRange { start: 0, len: 1 });
    let (values, left, out, _) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let end = f.label();
    f.branch_zero(left, end);
    let next = f.place_here();
    let texts = [0, 1].map(|text| {
        let place = f.add_p_imm(values, text * size_of::<Bytes>());
        let (first, rest) = f.ldp_x(place, 0);
        TextVars { first: f.variable(first), rest: f.variable(rest), place: f.variable(place) }
    });
    let starts = texts.map(|text| text.start(f));
    let lens = texts.map(|text| length(f, text.first));
    let order = |f: &mut Builder, cond| (f.select_p(lens[0], cond, lens[1], starts[0], starts[1]), f.select_x(lens[0], cond, lens[1], lens[0], lens[1]));
    let ((short, short_len), (long, long_len)) = (order(f, Cond::Below), order(f, Cond::AboveEq));
    let [(short, short_len), (long, long_len)] = [(short, short_len), (long, long_len)].map(|(start, len)| (f.variable(start), f.variable(len)));
    let most = f.constant::<X>(EACH as u64);
    f.branch_x(short_len, Cond::Above, most, end);
    let (small, done) = (f.label(), f.label());
    for (start, len) in [(short, short_len), (long, long_len)] {
        branch_if_not_ascii(f, start.fixed(), len, u64::MAX, end);
    }
    // Without any characters, all of the others have to be added.
    let result = f.get(long_len);
    let result = f.variable(result);
    f.branch_zero(short_len, done);
    let len = f.get(short_len);
    f.set(result, len);
    let few = f.constant::<X>(16);
    f.branch_x(short_len, Cond::BelowEq, few, small);
    for parts in [4, 1] {
        if parts == 1 {
            f.place(small);
        }
        // What comes after the text can be anything, because it only changes higher bits.
        let characters: Vec<_> = (0..parts).map(|part| {
            let some = f.ldr_q(short, part * 16);
            f.variable(some)
        }).collect();
        let (all, none) = (f.constant::<X>(u64::MAX), f.constant::<X>(0));
        let (up, down) = (f.variable(all), f.variable(none));
        let at = f.variable(none);
        let last = f.sub_x_imm(short_len, 1);
        let last = f.variable(last);
        let next = f.place_here();
        let character = f.ldrb_at(long, at);
        let character = f.dup_16b(character);
        let same: Vec<Val<B16>> = characters.iter().map(|some| {
            let some = some.fixed().cast();
            f.cmeq_16b(some, character)
        }).collect();
        let same = bits(f, &same);

        let ups = f.and_x(same, up);
        let sum = f.add_x(ups, up);
        let changed = f.eor_x(sum, up);
        let diagonal = f.orr_x(changed, same);
        let diagonal = f.orr_x(diagonal, down);
        let either = f.orr_x(diagonal, up);
        let right_up = f.orn_x(down, either);
        let right_down = f.and_x(diagonal, up);
        for (bits, op) in [(right_up, true), (right_down, false)] {
            let bit = f.lsr_x_by(bits, last);
            let bit = f.and_x_imm(bit, one);
            let number = if op { f.add_x(result, bit) } else { f.sub_x(result, bit) };
            f.set(result, number);
        }
        // The first row of the table goes up by 1 for each character.
        let right_up = f.lsl_x(right_up, 1);
        let right_up = f.orr_x_imm(right_up, one);
        let right_down = f.lsl_x(right_down, 1);
        let either = f.orr_x(diagonal, right_up);
        let new_up = f.orn_x(right_down, either);
        let new_down = f.and_x(right_up, diagonal);
        f.set(up, new_up);
        f.set(down, new_down);
        let after = f.add_x_imm(at, 1);
        f.set(at, after);
        f.branch_x(after, Cond::Below, long_len, next);
        if parts != 1 {
            f.jump(done);
        }
    }
    f.place(done);
    f.str_x(result, out, 0);
    for (pointer, by) in [(values, 2 * size_of::<Bytes>()), (out, size_of::<i64>())] {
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

/// A bit for each byte of 1 or 4 vectors, in which each byte has all of its bits set or none. The others are 0.
fn bits(f: &mut Builder, masks: &[Val<B16>]) -> Val<X> {
    let each = f.constant::<B16>(std::array::from_fn(|i| 1 << (i % 8)));
    let some: Vec<Val<B16>> = masks.iter().map(|mask| f.and(*mask, each)).collect();
    let mut sums = some;
    while sums.len() > 1 {
        sums = sums.chunks(2).map(|pair| f.addp_16b(pair[0], pair[1])).collect();
    }
    let mut sum = sums[0];
    for _ in 0..if masks.len() == 1 { 3 } else { 1 } {
        sum = f.addp_16b(sum, sum);
    }
    let bits: Val<X> = f.fmov_x_d(sum.cast());
    if masks.len() == 1 { f.and_x_imm(bits, Mask(BitRange { start: 0, len: 16 })) } else { bits }
}

/// The same for any texts.
pub fn simple(a: &[u8], b: &[u8]) -> i64 {
    let characters = |text: &[u8]| -> Vec<char> { String::from_utf8_lossy(text).chars().collect() };
    let (mut short, mut long) = (characters(a), characters(b));
    if short.len() > long.len() {
        (short, long) = (long, short);
    }
    if short.is_empty() {
        return long.len() as i64;
    }
    let mut columns = vec![(u64::MAX, 0u64); short.len().div_ceil(EACH)];
    let mut result = short.len() as i64;
    for character in long {
        // What the row above goes up or down by, which the bits of the last 64 rows say. The very first row goes up.
        let (mut above_up, mut above_down) = (1, 0);
        for (some, (up, down)) in short.chunks(EACH).zip(&mut columns) {
            let same = some.iter().rev().fold(0u64, |bits, other| bits << 1 | (*other == character) as u64);
            let vertical = same | *down;
            let same = same | above_down;
            let diagonal = (((same & *up).wrapping_add(*up)) ^ *up) | same;
            let (right_up, right_down) = (*down | !(diagonal | *up), diagonal & *up);
            let last = some.len() - 1;
            let changes = [right_up, right_down].map(|bits| bits >> last & 1);
            let (shifted_up, shifted_down) = (right_up << 1 | above_up, right_down << 1 | above_down);
            (*up, *down) = (shifted_down | !(vertical | shifted_up), shifted_up & vertical);
            [above_up, above_down] = changes;
        }
        result += above_up as i64 - above_down as i64;
    }
    result
}
