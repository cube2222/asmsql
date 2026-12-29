//! `gcd`: the largest number that divides two others.
//!
//! A number is halved until it's odd, which takes a single step, because the CPU can count the zeros at the end of its bits. The difference of two odd numbers is even again, and
//! has the same divisors in common with both of them. So at most 64 of these steps are needed, and never a division. That's Stein's algorithm.

use backend::{Builder, Cond, Val, Var, X};

/// Starts new blocks. If the result is 2^63, which doesn't fit, it's the smallest number instead.
pub fn emit(f: &mut Builder, numbers: [Var<X>; 2]) -> Val<X> {
    let [a, b] = numbers.map(|number| {
        let size = f.abs_x(number);
        f.variable(size)
    });
    let done = f.label();
    // 0 is divided by everything, so it's the other one.
    let either = f.orr_x(a, b);
    let result = f.variable(either);
    f.branch_zero(a, done);
    f.branch_zero(b, done);

    let twos = f.trailing_zeros_x(either);
    let twos = f.variable(twos);
    let zeros = f.trailing_zeros_x(a);
    let odd = f.lsr_x_by(a, zeros);
    f.set(a, odd);
    let next = f.place_here();
    let zeros = f.trailing_zeros_x(b);
    let odd = f.lsr_x_by(b, zeros);
    let (first, second) = (f.get(a), odd);
    let smaller = f.select_x(first, Cond::Below, second, first, second);
    let larger = f.select_x(first, Cond::Below, second, second, first);
    let difference = f.sub_x(larger, smaller);
    f.set(a, smaller);
    f.set(b, difference);
    f.branch_not_zero(difference, next);
    let divisor = f.lsl_x_by(a, twos);
    f.set(result, divisor);
    f.place(done);
    f.get(result)
}

/// A simple version.
pub fn simple(a: i64, b: i64) -> i64 {
    let (mut a, mut b) = (a.unsigned_abs(), b.unsigned_abs());
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a as i64
}
