//! `exp`, `ln`, `log10` and `power`, for which there are no instructions.
//!
//! Each of them is only written down once, for anything that can [`Calculate`]: generated code does that for two floats at once, and Rust for
//! a single one. Both take the same steps, so their results are the same to the last bit. There are no branches, and the results are at most 0.62
//! units of the last digit away from the exact ones, going by 20,000 random numbers. 0.5 would be perfect.
//!
//! A logarithm is calculated with about 66 bits, as the sum of two floats. `log10` and `power` need that, because they multiply it. In `power`,
//! what's wrong with it would otherwise grow by up to 700 times.
//!
//! ```text
//! ln(x):   x = 2^e * z, with z close to 1       → table: a number i with few bits that is close to 1 / z, and ln(1 / i)
//!          z = (1 + r) / i, so r is small       → ln(x) = e * ln(2) + ln(1 / i) + r - r^2 / 2 + r^3 / 3 - ...
//! e^x:     x = k * ln(2) + r                    → 2^k * (1 + r + r^2 / 2 + r^3 / 6 + ...)
//! x^y:     e^(y * ln(x))
//! ```

use backend::{Builder, D2, P, Val, floats};
use std::{f64::consts::{LN_2, LOG2_E, LOG10_E}, ops::Range, sync::LazyLock};

/// What's left of these if they are rounded to a float.
const REST_OF_LN_2: f64 = 2.3190468138462996e-17;
const REST_OF_LOG10_E: f64 = 1.098319650216765e-17;

/// Calculates with the bits of floats. Conditions are numbers in which either all bits are set, or none of them.
pub trait Calculate {
    type Number: Copy;

    fn bits(&mut self, bits: u64) -> Self::Number;
    fn float(&mut self, float: f64) -> Self::Number {
        self.bits(float.to_bits())
    }

    // ---- As floats ----

    fn add(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn subtract(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn multiply(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    /// `sum + a * b`, which is only rounded once.
    fn multiply_add(&mut self, sum: Self::Number, a: Self::Number, b: Self::Number) -> Self::Number;
    /// `sum - a * b`
    fn multiply_subtract(&mut self, sum: Self::Number, a: Self::Number, b: Self::Number) -> Self::Number;
    /// NaN if one of them is.
    fn smaller(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn larger(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    /// The closest whole number.
    fn round(&mut self, a: Self::Number) -> Self::Number;
    /// Without the digits after the point.
    fn whole(&mut self, a: Self::Number) -> Self::Number;
    fn to_integer(&mut self, a: Self::Number) -> Self::Number;
    fn from_integer(&mut self, a: Self::Number) -> Self::Number;
    fn is_less(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn is_equal(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;

    // ---- As integers ----

    fn add_integers(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn subtract_integers(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn shift_left(&mut self, a: Self::Number, by: u64) -> Self::Number;
    /// Together with the sign.
    fn shift_right(&mut self, a: Self::Number, by: usize) -> Self::Number;
    fn and(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn or(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn select(&mut self, condition: Self::Number, yes: Self::Number, no: Self::Number) -> Self::Number;

    /// The row of [`TABLE`] that starts after this many bytes.
    fn row(&mut self, offset: Self::Number) -> [Self::Number; 3];
}

/// `first + second * x + ...`, where calculations wait as little as possible for each other: neighbors are put together first, and then these.
fn polynomial<C: Calculate>(c: &mut C, x: C::Number, factors: &[f64]) -> C::Number {
    let mut parts: Vec<C::Number> = factors.iter().map(|factor| c.float(*factor)).collect();
    let mut power = x;
    loop {
        parts = parts.chunks(2).map(|pair| if let [a, b] = *pair { c.multiply_add(a, b, power) } else { pair[0] }).collect();
        if let [result] = parts[..] {
            return result;
        }
        power = c.multiply(power, power);
    }
}

/// `e^x`
pub fn exponential<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    power_of_e(c, [x, x], false)
}

/// `e^(high + low)`, where `low` only makes a difference in the last digits, if it `has_low`.
fn power_of_e<C: Calculate>(c: &mut C, [high, low]: [C::Number; 2], has_low: bool) -> C::Number {
    // Everything beyond these is infinite or 0.
    let (least, most) = (c.float(-750.0), c.float(710.0));
    let high = c.smaller(high, most);
    let high = c.larger(high, least);
    let (per_unit, ln_2, rest) = (c.float(LOG2_E), c.float(LN_2), c.float(REST_OF_LN_2));
    let k = c.multiply(high, per_unit);
    let k = c.round(k);
    // This is exact: it's at most 0.35, and has no bits after the last one of `ln_2`.
    let r = c.multiply_subtract(high, k, ln_2);
    let low = if has_low { c.multiply_subtract(low, k, rest) } else {
        let more = c.multiply(k, rest);
        let zero = c.float(0.0);
        c.subtract(zero, more)
    };
    let mut factors = vec![0.5];
    (3..=13).for_each(|n| factors.push(factors.last().unwrap() / n as f64));
    let after = polynomial(c, r, &factors);
    let square = c.multiply(r, r);
    let after = c.multiply(square, after);
    let one = c.float(1.0);
    let sum = c.add(one, r);
    // e^(r + low) = e^r + low * e^r, because it's so small.
    let result = c.add(sum, after);
    let after = c.multiply_add(after, low, result);
    // What's cut off of the first sum comes back in the second one.
    let kept = c.subtract(sum, one);
    let cut_off = c.subtract(r, kept);
    let after = c.add(cut_off, after);
    let result = c.add(sum, after);
    // 2^k may be too large or too small for a float, although the result isn't.
    let k = c.to_integer(k);
    let half = c.shift_right(k, 1);
    let other = c.subtract_integers(k, half);
    [half, other].into_iter().fold(result, |result, k| {
        let bias = c.bits(1023);
        let exponent = c.add_integers(k, bias);
        let factor = c.shift_left(exponent, 52);
        c.multiply(result, factor)
    })
}

/// `ln(x)`. NaN for negative numbers.
pub fn logarithm<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let [high, _] = logarithm_parts(c, x);
    high
}

/// The same with the base 10. It's exact for powers of 10.
pub fn logarithm_10<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let [high, low] = logarithm_parts(c, x);
    let (factor, rest) = (c.float(LOG10_E), c.float(REST_OF_LOG10_E));
    let product = c.multiply(high, factor);
    let cut_off = c.multiply_subtract(product, high, factor);
    let after = c.multiply(low, factor);
    let after = c.multiply_add(after, high, rest);
    let after = c.subtract(after, cut_off);
    let result = c.add(product, after);
    // Calculating with infinity gives NaN.
    let is_finite = is_finite(c, high);
    c.select(is_finite, result, high)
}

fn is_finite<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let difference = c.subtract(x, x);
    c.is_equal(difference, difference)
}

/// `x^y`. NaN if `x` is negative, and `y` isn't a whole number.
pub fn power<C: Calculate>(c: &mut C, x: C::Number, y: C::Number) -> C::Number {
    let (zero, one, half) = (c.float(0.0), c.float(1.0), c.float(0.5));
    let sign = c.bits(1 << 63);
    let all_but_sign = c.bits(i64::MAX as u64);
    let size = c.and(x, all_but_sign);
    let [high, low] = logarithm_parts(c, size);
    let product = c.multiply(y, high);
    let cut_off = c.multiply_subtract(product, y, high);
    let after = c.multiply(y, low);
    let after = c.subtract(after, cut_off);
    // Where the result is infinite or 0, this can be NaN.
    let far = c.float(800.0);
    let distance = c.and(product, all_but_sign);
    let is_close = c.is_less(distance, far);
    let after = c.and(after, is_close);
    let result = power_of_e(c, [product, after], true);

    // 1 to any power is 1, also if that's infinite.
    let (is_one, is_number) = (c.is_equal(size, one), c.is_equal(y, y));
    let is_one = c.and(is_one, is_number);
    let result = c.select(is_one, one, result);
    // Only odd numbers keep the sign.
    let [is_whole, is_even] = [one, half].map(|part| {
        let number = c.multiply(y, part);
        let whole = c.whole(number);
        c.is_equal(whole, number)
    });
    let changes_sign = c.select(is_even, zero, x);
    let changes_sign = c.and(changes_sign, is_whole);
    let sign = c.and(changes_sign, sign);
    let result = c.or(result, sign);
    let (nan, is_negative) = (c.bits(floats::NAN), c.is_less(x, zero));
    let without_result = c.select(is_whole, result, nan);
    let result = c.select(is_negative, without_result, result);
    // These are right for NaN as well.
    let (is_one, is_zero) = (c.is_equal(x, one), c.is_equal(y, zero));
    let is_one = c.or(is_one, is_zero);
    c.select(is_one, one, result)
}

/// The numbers in a table are for `z` from here on, up to twice as much. That's a bit less than the root of 2 divided by 2. Rows are for `2^45` floats, so 1 is
/// at the start of one.
const START: u64 = 0x3fe6_a000_0000_0000;
const ROW_BITS: usize = 7;
/// Of a row.
const SIZE_BITS: usize = 5;

/// The sums of `ln(2) * e` and the first part of a logarithm in the table are exact, because both have only this many bits after the point.
const FIRST_BITS: u32 = 42;

/// The logarithm as the sum of two floats, of which the second one is at most half a unit of the last digit of the first one. If it's infinite or NaN, the second
/// one can be anything.
fn logarithm_parts<C: Calculate>(c: &mut C, x: C::Number) -> [C::Number; 2] {
    let (zero, least) = (c.float(0.0), c.float(f64::MIN_POSITIVE));
    // Tiny numbers don't have all of their bits.
    let (factor, exponent) = (c.float(2f64.powi(54)), c.float(54.0));
    let is_tiny = c.is_less(x, least);
    let larger = c.multiply(x, factor);
    let usual = c.select(is_tiny, larger, x);
    let too_much = c.and(is_tiny, exponent);

    let start = c.bits(START);
    let distance = c.subtract_integers(usual, start);
    let e = c.shift_right(distance, 52);
    let shifted = c.shift_left(e, 52);
    let z = c.subtract_integers(usual, shifted);
    let e = c.from_integer(e);
    let e = c.subtract(e, too_much);
    let offset = c.shift_right(distance, 52 - ROW_BITS - SIZE_BITS);
    let rows = c.bits(((1 << ROW_BITS) - 1) << SIZE_BITS);
    let offset = c.and(offset, rows);
    let [inverse, first, rest] = c.row(offset);
    let one = c.float(1.0);
    // This is exact as well.
    let minus_one = c.float(-1.0);
    let r = c.multiply_add(minus_one, z, inverse);

    let (ln_2, ln_2_rest) = (c.float(TABLE.ln_2[0]), c.float(TABLE.ln_2[1]));
    let first = c.multiply_add(first, e, ln_2);
    let rest = c.multiply_add(rest, e, ln_2_rest);
    let sum = c.add(first, r);
    let kept = c.subtract(first, sum);
    let cut_off = c.add(kept, r);
    let mut low = c.add(rest, cut_off);
    // `- r^2 / 2`, and what's cut off of that.
    let minus_half = c.float(-0.5);
    let half = c.multiply(r, minus_half);
    let square = c.multiply(r, half);
    let high = c.add(sum, square);
    let kept = c.subtract(sum, high);
    let cut_off = c.add(kept, square);
    low = c.add(low, cut_off);
    let cut_off = c.multiply_subtract(square, r, half);
    low = c.subtract(low, cut_off);
    // `r^3 / 3 - r^4 / 4 + ...`
    let factors: Vec<f64> = (3..=9).map(|n| if n % 2 == 1 { -2.0 / n as f64 } else { 2.0 / n as f64 }).collect();
    let others = polynomial(c, r, &factors);
    let cube = c.multiply(r, square);
    low = c.multiply_add(low, cube, others);

    let result = c.add(high, low);
    let kept = c.subtract(high, result);
    let after = c.add(kept, low);

    let (nan, infinity, minus_infinity) = (c.bits(floats::NAN), c.float(f64::INFINITY), c.float(f64::NEG_INFINITY));
    let (is_positive, is_finite) = (c.is_less(zero, x), c.is_less(x, infinity));
    let is_usual = c.and(is_positive, is_finite);
    let (is_zero, is_negative) = (c.is_equal(x, zero), c.is_less(x, zero));
    let unusual = c.select(is_negative, nan, x);
    let unusual = c.select(is_zero, minus_infinity, unusual);
    // Adding 0 to NaN makes it one that doesn't ask for an exception.
    let unusual = c.multiply(unusual, one);
    [c.select(is_usual, result, unusual), after]
}

struct Table {
    /// The number `i` close to `1 / z`, the two parts of `ln(1 / i)`, and nothing.
    rows: Vec<[f64; 4]>,
    ln_2: [f64; 2],
}

static TABLE: LazyLock<Table> = LazyLock::new(|| {
    let row = |number: u64| {
        let [start, end] = [number, number + 1].map(|number| f64::from_bits(START + (number << (52 - ROW_BITS))));
        // It's exactly 1 around 1, where the logarithm is close to 0 and would lose all of its digits. Everywhere else, it has so few bits that `z * i - 1`
        // is exact.
        let parts = if start < 1.0 { 128.0 } else { 256.0 };
        let inverse = if start == 1.0 || end == 1.0 { parts } else { (parts * 2.0 / (start + end)).round() };
        let [first, rest] = split(ln(parts as i128, inverse as i128));
        [inverse / parts, first, rest, 0.0]
    };
    Table { rows: (0..1 << ROW_BITS).map(row).collect(), ln_2: split(ln(2, 1)) }
});

/// The memory that generated code reads for this.
pub fn memory() -> Range<usize> {
    let range = TABLE.rows.as_ptr_range();
    range.start as usize..range.end as usize
}

/// Numbers in here have this many bits after the point.
const EXACT_BITS: u32 = 108;

/// `ln(a / b)`, for small numbers. With `s = (a - b) / (a + b)`, that's `2 * (s + s^3 / 3 + s^5 / 5 + ...)`.
fn ln(a: i128, b: i128) -> i128 {
    let (above, below) = (a - b, a + b);
    let (mut power, mut sum, mut n) = ((above << EXACT_BITS) / below, 0, 1);
    while power != 0 {
        sum += power / n;
        power = power * above / below * above / below;
        n += 2;
    }
    2 * sum
}

/// As a float with [`FIRST_BITS`], and the rest.
fn split(number: i128) -> [f64; 2] {
    let shift = EXACT_BITS - FIRST_BITS;
    let first = (number + (1 << (shift - 1))) >> shift;
    [first as f64 / 2f64.powi(FIRST_BITS as i32), (number - (first << shift)) as f64 / 2f64.powi(EXACT_BITS as i32)]
}

/// Generated code, with two numbers at once.
impl Calculate for Builder {
    type Number = Val<D2>;

    fn bits(&mut self, bits: u64) -> Val<D2> {
        self.constant([bits; 2])
    }

    fn add(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fadd_2d(a, b)
    }

    fn subtract(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fsub_2d(a, b)
    }

    fn multiply(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fmul_2d(a, b)
    }

    fn multiply_add(&mut self, sum: Val<D2>, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fmla_2d(sum, a, b)
    }

    fn multiply_subtract(&mut self, sum: Val<D2>, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fmls_2d(sum, a, b)
    }

    fn smaller(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fmin_2d(a, b)
    }

    fn larger(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fmax_2d(a, b)
    }

    fn round(&mut self, a: Val<D2>) -> Val<D2> {
        self.frintn_2d(a)
    }

    fn whole(&mut self, a: Val<D2>) -> Val<D2> {
        self.frintz_2d(a)
    }

    fn to_integer(&mut self, a: Val<D2>) -> Val<D2> {
        self.fcvtzs_2d(a)
    }

    fn from_integer(&mut self, a: Val<D2>) -> Val<D2> {
        self.scvtf_2d(a)
    }

    fn is_less(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fcmgt_2d(b, a)
    }

    fn is_equal(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fcmeq_2d(a, b)
    }

    fn add_integers(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.add_2d(a, b)
    }

    fn subtract_integers(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.sub_2d(a, b)
    }

    fn shift_left(&mut self, a: Val<D2>, by: u64) -> Val<D2> {
        let by = Calculate::bits(self, by);
        self.ushl_2d(a, by)
    }

    fn shift_right(&mut self, a: Val<D2>, by: usize) -> Val<D2> {
        self.sshr_2d(a, by)
    }

    fn and(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        Builder::and(self, a, b)
    }

    fn or(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.orr(a, b)
    }

    fn select(&mut self, condition: Val<D2>, yes: Val<D2>, no: Val<D2>) -> Val<D2> {
        Builder::select(self, condition, yes, no)
    }

    fn row(&mut self, offset: Val<D2>) -> [Val<D2>; 3] {
        let table = self.constant::<P>(TABLE.rows.as_ptr() as u64);
        let offsets = [self.fmov_x_d(offset.cast()), self.umov_x_high(offset)];
        let [(a, b), (c, d)] = offsets.map(|offset| {
            let row = self.add_p(table, offset);
            self.ldp_q(row, 0)
        });
        [self.uzp1_2d(a.cast(), c.cast()), self.uzp2_2d(a.cast(), c.cast()), self.uzp1_2d(b.cast(), d.cast())]
    }
}

/// A single number at a time, in Rust.
pub struct Simple;

impl Simple {
    fn floats<const N: usize>(numbers: [u64; N], calculate: impl Fn([f64; N]) -> f64) -> u64 {
        floats::or_nan64(calculate(numbers.map(f64::from_bits)), &numbers)
    }
}

impl Calculate for Simple {
    type Number = u64;

    fn bits(&mut self, bits: u64) -> u64 {
        bits
    }

    fn add(&mut self, a: u64, b: u64) -> u64 {
        Simple::floats([a, b], |[a, b]| a + b)
    }

    fn subtract(&mut self, a: u64, b: u64) -> u64 {
        Simple::floats([a, b], |[a, b]| a - b)
    }

    fn multiply(&mut self, a: u64, b: u64) -> u64 {
        Simple::floats([a, b], |[a, b]| a * b)
    }

    fn multiply_add(&mut self, sum: u64, a: u64, b: u64) -> u64 {
        floats::multiply_add(sum, a, b)
    }

    fn multiply_subtract(&mut self, sum: u64, a: u64, b: u64) -> u64 {
        floats::multiply_subtract(sum, a, b)
    }

    fn smaller(&mut self, a: u64, b: u64) -> u64 {
        floats::smaller(a, b)
    }

    fn larger(&mut self, a: u64, b: u64) -> u64 {
        floats::larger(a, b)
    }

    fn round(&mut self, a: u64) -> u64 {
        Simple::floats([a], |[a]| a.round_ties_even())
    }

    fn whole(&mut self, a: u64) -> u64 {
        Simple::floats([a], |[a]| a.trunc())
    }

    fn to_integer(&mut self, a: u64) -> u64 {
        f64::from_bits(a) as i64 as u64
    }

    fn from_integer(&mut self, a: u64) -> u64 {
        (a as i64 as f64).to_bits()
    }

    fn is_less(&mut self, a: u64, b: u64) -> u64 {
        all_bits(f64::from_bits(a) < f64::from_bits(b))
    }

    fn is_equal(&mut self, a: u64, b: u64) -> u64 {
        all_bits(f64::from_bits(a) == f64::from_bits(b))
    }

    fn add_integers(&mut self, a: u64, b: u64) -> u64 {
        a.wrapping_add(b)
    }

    fn subtract_integers(&mut self, a: u64, b: u64) -> u64 {
        a.wrapping_sub(b)
    }

    fn shift_left(&mut self, a: u64, by: u64) -> u64 {
        a << by
    }

    fn shift_right(&mut self, a: u64, by: usize) -> u64 {
        (a as i64 >> by) as u64
    }

    fn and(&mut self, a: u64, b: u64) -> u64 {
        a & b
    }

    fn or(&mut self, a: u64, b: u64) -> u64 {
        a | b
    }

    fn select(&mut self, condition: u64, yes: u64, no: u64) -> u64 {
        condition & yes | !condition & no
    }

    fn row(&mut self, offset: u64) -> [u64; 3] {
        let row = TABLE.rows[offset as usize >> SIZE_BITS];
        [row[0], row[1], row[2]].map(f64::to_bits)
    }
}

fn all_bits(condition: bool) -> u64 {
    if condition { u64::MAX } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::array::from_fn;

    fn of(function: impl Fn(&mut Simple, u64) -> u64) -> impl Fn(f64) -> f64 {
        move |x| f64::from_bits(function(&mut Simple, x.to_bits()))
    }

    fn power_of(x: f64, y: f64) -> f64 {
        f64::from_bits(power(&mut Simple, x.to_bits(), y.to_bits()))
    }

    /// How many floats there are between them.
    fn distance(a: f64, b: f64) -> u64 {
        if a == b || a.is_nan() && b.is_nan() {
            return 0;
        }
        let order = |float: f64| if float < 0.0 { -(float.abs().to_bits() as i64) } else { float.to_bits() as i64 };
        if a.is_nan() || b.is_nan() { u64::MAX } else { order(a).abs_diff(order(b)) }
    }

    /// SplitMix64.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
            let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
            let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
            z ^ z >> 31
        }

        /// From -1 to 1.
        fn part(&mut self) -> f64 {
            self.next() as i64 as f64 / 2f64.powi(63)
        }

        /// Any float that isn't negative, or one that's close to 1.
        fn float(&mut self) -> f64 {
            match self.next() % 3 {
                0 => f64::from_bits(self.next() >> 1),
                1 => 1.0 + self.part() * 2f64.powi(-((self.next() % 54) as i32)),
                _ => (self.part() * 20.0).exp(),
            }
        }
    }

    /// The C library is within one unit of the exact result, and so are we. Its `log10` can be almost two units away.
    #[test]
    fn close_to_the_library() {
        let mut random = Random(1);
        for _ in 0..300_000 {
            let x = random.float();
            assert!(distance(of(logarithm)(x), x.ln()) <= 1, "ln({x:?}) is {:?} instead of {:?}", of(logarithm)(x), x.ln());
            assert!(distance(of(logarithm_10)(x), x.log10()) <= 2, "log10({x:?}) is {:?} instead of {:?}", of(logarithm_10)(x), x.log10());
            for x in [random.part() * 750.0, random.part(), x, -x] {
                assert!(distance(of(exponential)(x), x.exp()) <= 1, "exp({x:?}) is {:?} instead of {:?}", of(exponential)(x), x.exp());
            }
            // Any exponent with a result that isn't infinite or 0, small numbers, and whole ones.
            for y in [random.part() * 745.0 / x.ln().abs(), random.part() * 4.0, (random.part() * 20.0).round()] {
                assert!(distance(power_of(x, y), x.powf(y)) <= 1, "{x:?}^{y:?} is {:?} instead of {:?}", power_of(x, y), x.powf(y));
                assert!(distance(power_of(-x, y), (-x).powf(y)) <= 1, "-{x:?}^{y:?} is {:?} instead of {:?}", power_of(-x, y), (-x).powf(y));
            }
        }
    }

    #[test]
    fn unusual_numbers() {
        const NUMBERS: [f64; 17] = [
            0.0, -0.0, 1.0, -1.0, 0.5, -0.5, 2.0, 3.0, -3.0, 1e300, -1e300, 5e-324, 2e-308, 9007199254740993.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN,
        ];
        let is_same = |a: f64, b: f64| distance(a, b) <= 1 && (a.is_nan() || a.is_sign_negative() == b.is_sign_negative());
        for x in NUMBERS {
            for (name, ours, theirs) in [("ln", of(logarithm)(x), x.ln()), ("log10", of(logarithm_10)(x), x.log10()), ("exp", of(exponential)(x), x.exp())] {
                assert!(is_same(ours, theirs), "{name}({x:?}) is {ours:?} instead of {theirs:?}");
            }
            for y in NUMBERS {
                // These are errors in queries.
                let expected = if x == f64::NEG_INFINITY && y.fract() != 0.0 && !y.is_infinite() { f64::NAN } else { x.powf(y) };
                assert!(is_same(power_of(x, y), expected), "{x:?}^{y:?} is {:?} instead of {expected:?}", power_of(x, y));
            }
        }
        for exponent in -323..=308 {
            let power: f64 = format!("1e{exponent}").parse().unwrap();
            if exponent > -308 {
                assert_eq!(of(logarithm_10)(power), exponent as f64);
            }
            if (0..=22).contains(&exponent) {
                assert_eq!(power_of(10.0, exponent as f64), power);
            }
        }
    }

    /// Whatever the comments say that is exact.
    #[test]
    fn table() {
        for (number, [inverse, first, rest, _]) in TABLE.rows.iter().enumerate() {
            let [start, last] = [number as u64, number as u64 + 1].map(|number| START + (number << (52 - ROW_BITS)));
            for z in [start, last - 1].map(f64::from_bits) {
                let r = z.mul_add(*inverse, -1.0);
                assert!(r.abs() < 2f64.powi(-7) && (*first == 0.0 || first.abs() > r.abs()), "{number}");
            }
            assert!((first + rest + inverse.ln()).abs() < 1e-16);
            assert_eq!((first * 2f64.powi(FIRST_BITS as i32)).fract(), 0.0);
        }
        let ones: [usize; 2] = from_fn(|i| ((1f64.to_bits() - START) >> (52 - ROW_BITS)) as usize - i);
        assert!(ones.iter().all(|row| TABLE.rows[*row][..3] == [1.0, 0.0, 0.0]));
        assert_eq!(TABLE.ln_2[0] + TABLE.ln_2[1], LN_2);
    }
}
