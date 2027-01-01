//! Dividing whole numbers by constants without a slow instruction.

use backend::{Builder, S4, Val, X};

/// Divides a number that is at most 2^63 by a constant that isn't a power of two.
pub fn divide(f: &mut Builder, number: Val<X>, by: u64) -> Val<X> {
    let shift = by.ilog2();
    // Rounding it up makes the result too large by less than `1 / by`.
    let factor = (1u128 << (64 + shift)).div_ceil(by as u128);
    let factor = f.constant::<X>(factor as u64);
    let high = f.umulh_x(number, factor);
    f.lsr_x(high, shift as usize)
}

/// Divides by a number above 0, and rounds the result down.
pub fn divide_down(f: &mut Builder, number: Val<X>, divisor: i64) -> Val<X> {
    // Shifting rounds down.
    let shift = divisor.trailing_zeros() as usize;
    let shifted = if shift == 0 { number } else { f.asr_x(number, shift) };
    let mut quotient = shifted;
    if divisor >> shift > 1 {
        // If all bits of a negative number are flipped, it's at least 0. Flipping those of the quotient again rounds it down.
        let sign = f.asr_x(shifted, 63);
        let size = f.eor_x(shifted, sign);
        let size = by_constant(f, size, divisor >> shift);
        quotient = f.eor_x(size, sign);
    }
    quotient
}

/// Divides numbers from 0 to 2^31 - 1, like [`by_constant`].
pub fn by_constant_lanes(f: &mut Builder, numbers: Val<S4>, divisor: u32) -> Val<S4> {
    let shift = divisor.next_power_of_two().ilog2() as usize;
    match shift {
        0 => return numbers,
        _ if divisor.is_power_of_two() => return f.ushr_4s(numbers, shift),
        _ => {}
    }
    // Rounding it up makes the result too large by less than `1 / divisor`.
    let factor = (1u64 << (31 + shift)).div_ceil(divisor as u64);
    let factor = f.constant::<S4>([factor as u32; 4]);
    let products = [f.umull_2d(numbers, factor), f.umull2_2d(numbers, factor)];
    let high = f.uzp2_4s(products[0].cast(), products[1].cast());
    if shift == 1 { high } else { f.ushr_4s(high, shift - 1) }
}

/// Multiplies with `2^k / divisor`, and shifts the result back. The factor needs 65 bits with its sign, so the number itself
/// is added for the missing one. From "Division by Invariant Integers using Multiplication" by Granlund and Montgomery.
pub fn by_constant(f: &mut Builder, number: Val<X>, divisor: i64) -> Val<X> {
    let size = divisor.unsigned_abs();
    let mut quotient = number;
    if size > 1 {
        let shift = size.next_power_of_two().ilog2();
        let factor = 1 + (1u128 << (63 + shift)) / size as u128;
        let factor = f.constant::<X>(factor as u64);
        let high = f.smulh_x(number, factor);
        let sum = f.add_x(high, number);
        let rounded_down = f.asr_x(sum, shift as usize - 1);
        // Negative numbers are rounded up instead.
        let is_negative = f.lsr_x(number, 63);
        quotient = f.add_x(rounded_down, is_negative);
    }
    if divisor > 0 {
        return quotient;
    }
    let zero = f.constant::<X>(0);
    f.sub_x(zero, quotient)
}
