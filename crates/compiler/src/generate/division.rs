//! Dividing whole numbers without a slow instruction, or without one that only exists for single numbers.

use crate::{Arithmetic, Bounds};
use backend::{Builder, D2, S4, Val, X};

/// `//` or `%` of single numbers. If the divisor is 0, the result can be anything. `bounds` are those of the divisor.
pub fn divided(f: &mut Builder, op: Arithmetic, number: Val<X>, divisor: Val<X>, bounds: Bounds) -> Val<X> {
    let quotient = if bounds.min == bounds.max && bounds.min != 0 { by_constant(f, number, bounds.min) } else { f.sdiv_x(number, divisor) };
    if op == Arithmetic::Divide { quotient } else { f.msub_x(quotient, divisor, number) }
}

/// Divides a number that is at most 2^63 by a constant that isn't a power of two.
pub fn divide(f: &mut Builder, number: Val<X>, by: u64) -> Val<X> {
    let shift = by.ilog2();
    // Rounding it up makes the result too large by less than `1 / by`.
    let factor = (1u128 << (64 + shift)).div_ceil(by as u128);
    let factor = f.constant::<X>(factor as u64);
    let high = f.umulh_x(number, factor);
    f.lsr_x(high, shift as usize)
}

/// The same as [`divided`] for [`Arithmetic::Floor`] and [`Arithmetic::Modulo`], whose divisor is a constant.
pub fn rounded_down(f: &mut Builder, op: Arithmetic, number: Val<X>, divisor: i64) -> Val<X> {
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
    if op == Arithmetic::Floor {
        return quotient;
    }
    let divisor = f.constant::<X>(divisor as u64);
    f.msub_x(quotient, divisor, number)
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
fn by_constant(f: &mut Builder, number: Val<X>, divisor: i64) -> Val<X> {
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

/// Numbers that floats with 64 bits can divide exactly, with some bits to spare.
pub const EXACT: Bounds = Bounds { min: -(1 << 50), max: 1 << 50, nullable: false };

/// The same for two numbers at once, both within [`EXACT`].
pub fn divided_lanes(f: &mut Builder, op: Arithmetic, number: Val<D2>, divisor: Val<D2>, bounds: Bounds) -> Val<D2> {
    let (number, divisor) = (f.scvtf_2d(number), f.scvtf_2d(divisor));
    // Rounding can only make a quotient a whole number if it is one.
    let quotient = if bounds.min == bounds.max && bounds.min != 0 {
        // The next larger float, so that rounding never makes a whole number smaller.
        let size = (1.0 / bounds.min.unsigned_abs() as f64).next_up();
        let inverse = f.constant::<D2>([size.copysign(bounds.min as f64).to_bits(); 2]);
        f.fmul_2d(number, inverse)
    } else {
        f.fdiv_2d(number, divisor)
    };
    if op == Arithmetic::Divide {
        return f.fcvtzs_2d(quotient);
    }
    let quotient = f.frintz_2d(quotient);
    let rest = f.fmls_2d(number, quotient, divisor);
    f.fcvtzs_2d(rest)
}
