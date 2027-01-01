//! Dividing whole numbers without a slow instruction, or without one that only exists for single numbers.

use crate::{Arithmetic, Bounds};
use backend::{Builder, D2, Val, X};
pub use kernels::generate::division::{by_constant, by_constant_lanes, divide, divide_down};

/// `//` or `%` of single numbers. If the divisor is 0, the result can be anything. `bounds` are those of the divisor.
pub fn divided(f: &mut Builder, op: Arithmetic, number: Val<X>, divisor: Val<X>, bounds: Bounds) -> Val<X> {
    let quotient = if bounds.min == bounds.max && bounds.min != 0 { by_constant(f, number, bounds.min) } else { f.sdiv_x(number, divisor) };
    if op == Arithmetic::Divide { quotient } else { f.msub_x(quotient, divisor, number) }
}

/// The same as [`divided`] for [`Arithmetic::Floor`] and [`Arithmetic::Modulo`], whose divisor is a constant.
pub fn rounded_down(f: &mut Builder, op: Arithmetic, number: Val<X>, divisor: i64) -> Val<X> {
    let quotient = divide_down(f, number, divisor);
    if op == Arithmetic::Floor {
        return quotient;
    }
    let divisor = f.constant::<X>(divisor as u64);
    f.msub_x(quotient, divisor, number)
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
