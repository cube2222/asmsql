//! `md5`, as text: 32 hexadecimal digits.
//!
//! A text is hashed in blocks of 64 bytes, one after the other, and each of the 64 steps of a block needs the one before. So it's about how long a single step takes, and
//! most of these are 4 cycles here. The last block is a copy that's filled up: with a 1, zeros, and how many bits the text has.
//!
//! [RFC 1321](https://www.rfc-editor.org/rfc/rfc1321)

use super::{TextVars, WorkSize, length, text_at};
use backend::{B16, BitRange, Builder, Cond, D2, Mask, P, Q, Val, Var, X};
use std::array::from_fn;

const BLOCK: usize = 64;
/// What the last one says about the text's length.
const LENGTH: usize = 8;
const DIGITS: usize = 32;

const START: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];

/// How far the steps turn the bits. It's the same four numbers over and over in each of the rounds.
const TURNS: [[usize; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];

/// The number that a step adds.
fn constant(step: usize) -> u32 {
    ((step as f64 + 1.0).sin().abs() * (1_u64 << 32) as f64) as u32
}

/// Which 4 bytes of the block a step adds.
fn word(step: usize) -> usize {
    match step / 16 {
        0 => step,
        1 => 5 * step + 1,
        2 => 3 * step + 5,
        _ => 7 * step,
    }
    .rem_euclid(16)
}

/// A simple version, for tests and constants.
pub fn simple(text: &[u8]) -> Vec<u8> {
    let mut bytes = [text, &[0x80]].concat();
    bytes.resize((bytes.len() + LENGTH).next_multiple_of(BLOCK) - LENGTH, 0);
    bytes.extend((8 * text.len() as u64).to_le_bytes());
    let mut state = START;
    for block in bytes.chunks(BLOCK) {
        let [mut a, mut b, mut c, mut d] = state;
        for step in 0..BLOCK {
            let mixed = match step / 16 {
                0 => b & c | !b & d,
                1 => d & b | !d & c,
                2 => b ^ c ^ d,
                _ => c ^ (b | !d),
            };
            let bytes = u32::from_le_bytes(block[4 * word(step)..][..4].try_into().expect("it has 4"));
            let sum = a.wrapping_add(mixed).wrapping_add(constant(step)).wrapping_add(bytes);
            (a, d, c, b) = (d, c, b, b.wrapping_add(sum.rotate_left(TURNS[step / 16][step % 4] as u32)));
        }
        state = from_fn(|i| state[i].wrapping_add([a, b, c, d][i]));
    }
    state.iter().flat_map(|number| number.to_le_bytes()).flat_map(|byte| format!("{byte:02x}").into_bytes()).collect()
}

pub fn work_size(lens: impl Iterator<Item = usize>) -> WorkSize {
    // After the last one, there's room for two blocks, which are only needed until its digits take their place.
    WorkSize { strings: lens.map(|_| DIGITS).sum::<usize>() + 2 * BLOCK, ..WorkSize::default() }
}

/// Emits it for a single string. This starts new blocks. New strings go to `strings`, which moves on.
pub fn emit(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let (at, len) = (f.variable(start), f.variable(len));
    let state: [Var<X>; 4] = START.map(|number| {
        let number = f.constant::<X>(number as u64);
        f.variable(number)
    });
    let blocks = f.lsr_x(len, BLOCK.ilog2() as usize);
    let blocks = f.variable(blocks);
    let no = f.mov_x_imm(0);
    let has_last = f.variable(no);
    let (after, finish) = (f.label(), f.label());

    let next = f.place_here();
    f.branch_zero(blocks, after);
    add_block(f, state, at);
    let more = f.add_p_imm(at, BLOCK);
    f.set(at, more);
    let fewer = f.sub_x_imm(blocks, 1);
    f.set(blocks, fewer);
    f.jump(next);

    f.place(after);
    f.branch_not_zero(has_last, finish);
    // What's left goes to where the digits will be. If there's no room for the length, it takes two blocks.
    let left = f.and_x_imm(len, Mask(BitRange { start: 0, len: BLOCK.ilog2() }));
    let zero = f.constant::<B16>([0; 16]);
    let bytes: [Val<Q>; 4] = from_fn(|i| f.ldr_q(at, 16 * i));
    (0..4).for_each(|i| f.str_q(bytes[i], strings, 16 * i));
    let end = f.add_p(strings, left);
    (0..4).for_each(|i| f.str_q(zero.cast::<Q>(), end, 16 * i));
    let first = f.mov_x_imm(0x80);
    f.strb(first, end, 0);
    let bits = f.lsl_x(len, 3);
    let (one, two) = (f.constant::<X>(1), f.constant::<X>(2));
    let room = f.constant::<X>((BLOCK - LENGTH) as u64);
    let count = f.select_x(left, Cond::Below, room, one, two);
    let end = f.lsl_x(count, BLOCK.ilog2() as usize);
    let end = f.add_p(strings, end);
    let end = f.sub_p_imm(end, LENGTH);
    f.str_x(bits, end, 0);
    let from = f.get(strings);
    f.set(at, from);
    f.set(blocks, count);
    let yes = f.mov_x_imm(1);
    f.set(has_last, yes);
    f.jump(next);

    f.place(finish);
    write_digits(f, state, strings);
    let digits = f.constant::<X>(DIGITS as u64);
    let result = text_at(f, digits, strings.fixed());
    let after = f.add_p_imm(strings, DIGITS);
    f.set(strings, after);
    result
}

/// The 64 steps of a block. Only the low 32 bits of the numbers matter, and the others can be anything.
fn add_block(f: &mut Builder, state: [Var<X>; 4], block: Var<P>) {
    let [mut a, mut b, mut c, mut d] = state.map(|number| f.get(number));
    for step in 0..BLOCK {
        let (bytes, number) = (f.ldr_w(block, 4 * word(step)), f.constant::<X>(constant(step) as u64));
        // The last result is `b`, so whatever needs it comes last.
        let sum = f.add_x(a, bytes);
        let sum = f.add_x(sum, number);
        let sum = match step / 16 {
            0 => {
                let mixed = f.eor_x(c, d);
                let mixed = f.and_x(mixed, b);
                let mixed = f.eor_x(mixed, d);
                f.add_x(sum, mixed)
            }
            1 => {
                // Both sides never have the same bit, so it's also their sum.
                let other = f.bic_x(c, d);
                let sum = f.add_x(sum, other);
                let mixed = f.and_x(b, d);
                f.add_x(sum, mixed)
            }
            2 => {
                let mixed = f.eor_x(c, d);
                let mixed = f.eor_x(mixed, b);
                f.add_x(sum, mixed)
            }
            _ => {
                let mixed = f.orn_x(b, d);
                let mixed = f.eor_x(mixed, c);
                f.add_x(sum, mixed)
            }
        };
        let turned = f.ror_w(sum, 32 - TURNS[step / 16][step % 4]);
        (a, d, c, b) = (d, c, b, f.add_x(b, turned));
    }
    for (number, more) in state.into_iter().zip([a, b, c, d]) {
        let sum = f.add_x(number, more);
        f.set(number, sum);
    }
}

fn write_digits(f: &mut Builder, state: [Var<X>; 4], to: Var<P>) {
    let [low, high] = [[0, 1], [2, 3]].map(|[first, second]| {
        let first = f.and_x_imm(state[first], Mask(BitRange { start: 0, len: 32 }));
        f.add_x_lsl(first, state[second], 32)
    });
    let bytes = f.fmov_d_x(low);
    let bytes: Val<B16> = f.ins_high(bytes.cast::<D2>(), high).cast();
    let (digits, low_bits) = (f.constant::<B16>(*b"0123456789abcdef"), f.constant::<B16>([0x0f; 16]));
    let halves = [f.ushr_16b(bytes, 4), f.and::<B16>(bytes, low_bits)];
    let [first, second] = halves.map(|half| f.tbl_16b(digits, half));
    let both = [f.zip1_16b(first, second), f.zip2_16b(first, second)];
    both.into_iter().enumerate().for_each(|(i, both)| f.str_q(both.cast::<Q>(), to, 16 * i));
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_results() {
        // From the RFC.
        for (text, digits) in [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789", "d174ab98d277d9f5a5611c2c9f419d9f"),
            ("12345678901234567890123456789012345678901234567890123456789012345678901234567890", "57edf4a22be3c955ac49da2e2107b67a"),
        ] {
            assert_eq!(String::from_utf8(super::simple(text.as_bytes())).unwrap(), digits, "{text}");
        }
    }
}
