//! `sinh`, `cosh`, `tanh`, and `asinh`, `acosh` and `atanh`, which are the way back.
//!
//! ```text
//! x = k * ln(2) + r, so e^x = 2^k * (cosh(r) + sinh(r)) and e^-x = 2^-k * (cosh(r) - sinh(r))
//! 2 * sinh(x) = 2^k * ((1 - q) * cosh(r) + (1 + q) * sinh(r)) with q = 2^(-2k)
//! 2 * cosh(x) = 2^k * ((1 + q) * cosh(r) + (1 - q) * sinh(r))
//!
//! asinh(x) = ln(x + sqrt(x^2 + 1))
//! acosh(x) = ln(x + sqrt(x^2 - 1))
//! atanh(x) = (ln(1 + x) - ln(1 - x)) / 2
//! ```
//!
//! For a small `x`, `k` is 0, and `sinh(x)` is only `sinh(r)`, so no digits cancel out. For logarithms close to 1, what's missing after rounding to a float is
//! added at the end.

use super::{Calculate, REST_OF_LN_2, exact_product, exact_root, exact_sum, is_finite, logarithm_parts, polynomial, power_of_2, quotient, scaled, sign_of, sum_with_smaller, without_sign};
use std::f64::consts::{LN_2, LOG2_E};

pub fn sine<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let size = without_sign(c, x);
    let parts = Parts::of(c, size, 712.0);
    let result = parts.twice(c, true);
    let (result, sign) = (parts.whole(c, result), sign_of(c, x));
    c.xor(result, sign)
}

pub fn cosine<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let size = without_sign(c, x);
    let parts = Parts::of(c, size, 712.0);
    let result = parts.twice(c, false);
    parts.whole(c, result)
}

pub fn tangent<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let size = without_sign(c, x);
    // From about 19 on, it's 1.
    let parts = Parts::of(c, size, 50.0);
    let [sine, cosine] = [true, false].map(|is_sine| {
        let [sum, rest] = parts.twice(c, is_sine);
        sum_with_smaller(c, sum, rest)
    });
    let (result, sign) = (quotient(c, sine, cosine), sign_of(c, x));
    c.xor(result, sign)
}

/// See the start of this file.
struct Parts<N> {
    k: N,
    q: N,
    r: N,
    /// `cosh(r) - 1`, and `sinh(r) - r`.
    others: [N; 2],
}

impl<N: Copy> Parts<N> {
    /// Of a number that isn't negative. If it's larger than `most`, that's used in its place.
    fn of<C: Calculate<Number = N>>(c: &mut C, x: N, most: f64) -> Parts<N> {
        let most = c.float(most);
        let x = c.smaller(x, most);
        let (per_unit, ln_2, rest) = (c.float(LOG2_E), c.float(LN_2), c.float(REST_OF_LN_2));
        let k = c.multiply(x, per_unit);
        let k = c.round(k);
        // This is exact, as in `power_of_e`.
        let exact = c.multiply_subtract(x, k, ln_2);
        let too_much = c.multiply(k, rest);
        let r = c.subtract(exact, too_much);
        let kept = c.subtract(exact, r);
        let rest = c.subtract(kept, too_much);
        let square = c.multiply(r, r);
        let [even, odd] = [2, 3].map(|first| {
            let factors: Vec<f64> = (0..7).map(|i| 1.0 / (1..=first + 2 * i).map(f64::from).product::<f64>()).collect();
            polynomial(c, square, &factors)
        });
        let cosine = c.multiply(square, even);
        let cosine = c.multiply_add(cosine, r, rest);
        let cube = c.multiply(r, square);
        let sine = c.multiply(cube, odd);
        let sine = c.add(sine, rest);
        // It makes no difference anymore if it's smaller than this.
        let enough = c.float(60.0);
        let limited = c.smaller(k, enough);
        let (k, limited, zero) = (c.to_integer(k), c.to_integer(limited), c.bits(0));
        let doubled = c.add_integers(limited, limited);
        let exponent = c.subtract_integers(zero, doubled);
        Parts { k, q: power_of_2(c, exponent), r, others: [cosine, sine] }
    }

    /// Twice the sine, or else the cosine, divided by `2^k`. As the sum of two floats.
    fn twice<C: Calculate<Number = N>>(&self, c: &mut C, is_sine: bool) -> [N; 2] {
        let one = c.float(1.0);
        // `1 - q` and `1 + q`, and what's cut off.
        let less = {
            let sum = c.subtract(one, self.q);
            let kept = c.subtract(one, sum);
            [sum, c.subtract(kept, self.q)]
        };
        let more = sum_with_smaller(c, one, self.q);
        let [of_cosine, of_sine] = if is_sine { [less, more] } else { [more, less] };
        let [cosine, sine] = self.others;
        let [product, too_much] = exact_product(c, of_sine[0], self.r);
        let [sum, rest] = sum_with_smaller(c, of_cosine[0], product);
        let rest = c.subtract(rest, too_much);
        let rest = c.add(rest, of_cosine[1]);
        let rest = c.multiply_add(rest, of_sine[1], self.r);
        let rest = c.multiply_add(rest, of_cosine[0], cosine);
        [sum, c.multiply_add(rest, of_sine[0], sine)]
    }

    /// Half of the sum, times `2^k`.
    fn whole<C: Calculate<Number = N>>(&self, c: &mut C, [sum, rest]: [N; 2]) -> N {
        let (result, one) = (c.add(sum, rest), c.bits(1));
        let k = c.subtract_integers(self.k, one);
        scaled(c, result, k)
    }
}

/// From here on, `sqrt(x^2 + 1)` and `sqrt(x^2 - 1)` are `x`.
const LARGE: f64 = (1u64 << 30) as f64;

pub fn area_sine<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let (size, sign, one) = (without_sign(c, x), sign_of(c, x), c.float(1.0));
    let [square, too_much] = exact_product(c, size, size);
    let [sum, rest] = exact_sum(c, one, square);
    let rest = c.subtract(rest, too_much);
    let [root, root_rest] = exact_root(c, [sum, rest]);
    let [sum, rest] = sum_with_smaller(c, root, size);
    let rest = c.add(rest, root_rest);
    let result = unless_large(c, size, [sum, rest]);
    // That's closer for numbers next to 0, where the next term is `x^3 / 6`.
    let tiny = c.float(2f64.powi(-27));
    let is_tiny = c.is_less(size, tiny);
    let result = c.select(is_tiny, size, result);
    c.or(result, sign)
}

/// NaN below 1.
pub fn area_cosine<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let minus_one = c.float(-1.0);
    let [square, too_much] = exact_product(c, x, x);
    let [sum, rest] = sum_with_smaller(c, square, minus_one);
    let rest = c.subtract(rest, too_much);
    let sum = sum_with_smaller(c, sum, rest);
    let [root, root_rest] = exact_root(c, sum);
    let [sum, rest] = sum_with_smaller(c, x, root);
    let rest = c.add(rest, root_rest);
    unless_large(c, x, [sum, rest])
}

/// The logarithm of a sum, or of `2 * x` if `x` is large.
fn unless_large<C: Calculate>(c: &mut C, x: C::Number, [sum, rest]: [C::Number; 2]) -> C::Number {
    let (large, zero, one) = (c.float(LARGE), c.float(0.0), c.float(1.0));
    let is_large = c.is_less(large, x);
    let sum = c.select(is_large, x, sum);
    let rest = c.select(is_large, zero, rest);
    let doublings = c.and(is_large, one);
    let [result, _] = logarithm_of_sum(c, [sum, rest], Some(doublings));
    result
}

/// NaN if it's larger than 1.
pub fn area_tangent<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let (size, sign) = (without_sign(c, x), sign_of(c, x));
    let (one, half, all_signs) = (c.float(1.0), c.float(0.5), c.bits(1 << 63));
    let minus = c.or(size, all_signs);
    let [more, less] = [size, minus].map(|size| {
        let sum = sum_with_smaller(c, one, size);
        logarithm_of_sum(c, sum, None)
    });
    // The second one is negative, and larger than the first one. For 1, it's infinite.
    let difference = c.subtract(more[0], less[0]);
    let kept = c.add(difference, less[0]);
    let rest = c.subtract(more[0], kept);
    let rest = c.add(rest, more[1]);
    let rest = c.subtract(rest, less[1]);
    let sum = c.add(difference, rest);
    let is_finite = is_finite(c, difference);
    let sum = c.select(is_finite, sum, difference);
    let result = c.multiply(sum, half);
    c.or(result, sign)
}

/// `ln(sum + rest) + doublings * ln(2)`, also as a sum. If the first part of it is infinite or NaN, the second one can be anything.
fn logarithm_of_sum<C: Calculate>(c: &mut C, [sum, rest]: [C::Number; 2], doublings: Option<C::Number>) -> [C::Number; 2] {
    let [high, low] = logarithm_parts(c, sum, doublings);
    let more = c.divide(rest, sum);
    let low = c.add(low, more);
    let result = c.add(high, low);
    let is_finite = is_finite(c, high);
    let result = c.select(is_finite, result, high);
    let kept = c.subtract(high, result);
    [result, c.add(kept, low)]
}
