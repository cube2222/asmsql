//! Dividing whole numbers without a slow instruction, or without one that only exists for single numbers.

use crate::{Arithmetic, Bounds};
use backend::{Builder, D2, Val, X};

/// `//` or `%` of single numbers. If the divisor is 0, the result can be anything. `bounds` are those of the divisor.
pub fn divided(f: &mut Builder, op: Arithmetic, number: Val<X>, divisor: Val<X>, bounds: Bounds) -> Val<X> {
    let quotient = if bounds.min == bounds.max && bounds.min != 0 { by_constant(f, number, bounds.min) } else { f.sdiv_x(number, divisor) };
    if op == Arithmetic::Divide { quotient } else { f.msub_x(quotient, divisor, number) }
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
