//! `exp`, `ln`, `log2`, `log10`, `power` and `cbrt`, for which there are no instructions. Those with angles are in modules of their own.
//!
//! Each of them is only written down once, for anything that can [`Calculate`]: generated code does that for two floats at once, and Rust for
//! a single one. Both take the same steps, so their results are the same to the last bit. There are no branches, apart from huge angles. The results are at most 0.64 units of the
//! last digit away from the exact ones, and at most 0.78 for `sin`, `cos`, `tan` and `cot`, going by 20,000 random numbers for each. 0.5 would be perfect.
//! `scripts/semantics/accuracy.py` measures that.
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

mod angles;
mod arcs;
mod hyperbolic;

pub use arcs::angle_of_point;

use backend::{Builder, D2, P, RareLanes, Val, floats};
use std::{f64::consts::{LN_2, LOG2_E, LOG10_E}, ops::Range, sync::LazyLock};

/// What's left of these if they are rounded to a float.
const REST_OF_LN_2: f64 = 2.3190468138462996e-17;
const REST_OF_LOG2_E: f64 = 2.0355273740931033e-17;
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
    fn divide(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn square_root(&mut self, a: Self::Number) -> Self::Number;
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
    fn xor(&mut self, a: Self::Number, b: Self::Number) -> Self::Number;
    fn select(&mut self, condition: Self::Number, yes: Self::Number, no: Self::Number) -> Self::Number;

    /// The usual `result` for `x`, or what a function in Rust returns for lanes where it `is_rare`. That function also gets the other lane if there's one.
    fn unless_rare(&mut self, is_rare: Self::Number, x: Self::Number, result: Self::Number, function: &'static RareLanes) -> Self::Number;

    /// The row of a table that starts after this many bytes.
    fn row(&mut self, table: &'static [Row], offset: Self::Number) -> [Self::Number; 4];
}

pub type Row = [f64; 4];

/// The size of a row is a power of 2, with this exponent.
const ROW_SIZE: usize = 5;

/// Those that need an angle or return one, and their relatives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Trigonometric {
    Sin,
    Cos,
    Tan,
    Cot,
    Asin,
    Acos,
    Atan,
    Sinh,
    Cosh,
    Tanh,
    Asinh,
    Acosh,
    Atanh,
}

impl Trigonometric {
    pub const ALL: [Trigonometric; 13] = {
        use Trigonometric::*;
        [Sin, Cos, Tan, Cot, Asin, Acos, Atan, Sinh, Cosh, Tanh, Asinh, Acosh, Atanh]
    };

    pub fn of<C: Calculate>(self, c: &mut C, x: C::Number) -> C::Number {
        match self {
            Trigonometric::Sin => angles::sine(c, x),
            Trigonometric::Cos => angles::cosine(c, x),
            Trigonometric::Tan => angles::tangent(c, x),
            Trigonometric::Cot => angles::cotangent(c, x),
            Trigonometric::Asin => arcs::arc_sine(c, x),
            Trigonometric::Acos => arcs::arc_cosine(c, x),
            Trigonometric::Atan => arcs::arc_tangent(c, x),
            Trigonometric::Sinh => hyperbolic::sine(c, x),
            Trigonometric::Cosh => hyperbolic::cosine(c, x),
            Trigonometric::Tanh => hyperbolic::tangent(c, x),
            Trigonometric::Asinh => hyperbolic::area_sine(c, x),
            Trigonometric::Acosh => hyperbolic::area_cosine(c, x),
            Trigonometric::Atanh => hyperbolic::area_tangent(c, x),
        }
    }
}

// ---- Sums of two floats ----
//
// They have about 106 bits together. The second one is at most half a unit of the last digit of the first one, or not much more.

/// A sum, and what's cut off of it. `b` has to be smaller than `a`, unless `a` is 0.
fn sum_with_smaller<C: Calculate>(c: &mut C, a: C::Number, b: C::Number) -> [C::Number; 2] {
    let sum = c.add(a, b);
    let kept = c.subtract(sum, a);
    [sum, c.subtract(b, kept)]
}

/// The same, whichever one is larger.
fn exact_sum<C: Calculate>(c: &mut C, a: C::Number, b: C::Number) -> [C::Number; 2] {
    let sum = c.add(a, b);
    let of_b = c.subtract(sum, a);
    let of_a = c.subtract(sum, of_b);
    let (rest_of_a, rest_of_b) = (c.subtract(a, of_a), c.subtract(b, of_b));
    [sum, c.add(rest_of_a, rest_of_b)]
}

/// A product, and how much larger that is than the exact one.
fn exact_product<C: Calculate>(c: &mut C, a: C::Number, b: C::Number) -> [C::Number; 2] {
    let product = c.multiply(a, b);
    [product, c.multiply_subtract(product, a, b)]
}

/// Infinite if the second one is 0.
fn quotient<C: Calculate>(c: &mut C, [a, a_rest]: [C::Number; 2], [b, b_rest]: [C::Number; 2]) -> C::Number {
    let one = c.float(1.0);
    let inverse = c.divide(one, b);
    let quotient = c.multiply(a, inverse);
    let rest = c.multiply_subtract(a, quotient, b);
    let rest = c.add(rest, a_rest);
    let rest = c.multiply_subtract(rest, quotient, b_rest);
    let result = c.multiply_add(quotient, rest, inverse);
    let is_finite = is_finite(c, quotient);
    c.select(is_finite, result, quotient)
}

/// The square root of a sum.
fn exact_root<C: Calculate>(c: &mut C, [a, a_rest]: [C::Number; 2]) -> [C::Number; 2] {
    let root = c.square_root(a);
    let rest = c.multiply_subtract(a, root, root);
    let rest = c.add(rest, a_rest);
    // The root of 0 is 0, and has no rest. There are no numbers this small apart from that.
    let (half, least) = (c.float(0.5), c.float(1e-160));
    let divisor = c.larger(root, least);
    let factor = c.divide(half, divisor);
    [root, c.multiply(rest, factor)]
}

fn without_sign<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let all_but_sign = c.bits(i64::MAX as u64);
    c.and(x, all_but_sign)
}

fn sign_of<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let sign = c.bits(1 << 63);
    c.and(x, sign)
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
    let k = c.to_integer(k);
    scaled(c, result, k)
}

/// `x * 2^k`, for a whole number `k` that may be too large or too small for a float, although the result isn't.
fn scaled<C: Calculate>(c: &mut C, x: C::Number, k: C::Number) -> C::Number {
    let half = c.shift_right(k, 1);
    let other = c.subtract_integers(k, half);
    [half, other].into_iter().fold(x, |result, k| {
        let factor = power_of_2(c, k);
        c.multiply(result, factor)
    })
}

/// From -1022 to 1023.
fn power_of_2<C: Calculate>(c: &mut C, k: C::Number) -> C::Number {
    let bias = c.bits(1023);
    let exponent = c.add_integers(k, bias);
    c.shift_left(exponent, 52)
}

/// `ln(x)`. NaN for negative numbers.
pub fn logarithm<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let [high, _] = logarithm_parts(c, x, None);
    high
}

/// The same with the base 2. It's exact for powers of 2.
pub fn logarithm_2<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    logarithm_times(c, x, [LOG2_E, REST_OF_LOG2_E])
}

/// The same with the base 10. It's exact for powers of 10.
pub fn logarithm_10<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    logarithm_times(c, x, [LOG10_E, REST_OF_LOG10_E])
}

fn logarithm_times<C: Calculate>(c: &mut C, x: C::Number, [factor, rest]: [f64; 2]) -> C::Number {
    let [high, low] = logarithm_parts(c, x, None);
    let (factor, rest) = (c.float(factor), c.float(rest));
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
    let size = without_sign(c, x);
    let result = power_of_size(c, size, [y, zero], false);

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

/// `x^(y + rest)` for an `x` that isn't negative, where the `rest` only makes a difference in the last digits, if it `has_rest`.
fn power_of_size<C: Calculate>(c: &mut C, x: C::Number, [y, rest]: [C::Number; 2], has_rest: bool) -> C::Number {
    let [high, low] = logarithm_parts(c, x, None);
    let [product, cut_off] = exact_product(c, y, high);
    let after = c.multiply(y, low);
    let mut after = c.subtract(after, cut_off);
    if has_rest {
        after = c.multiply_add(after, rest, high);
    }
    // Where the result is infinite or 0, this can be NaN.
    let far = c.float(800.0);
    let distance = without_sign(c, product);
    let is_close = c.is_less(distance, far);
    let after = c.and(after, is_close);
    power_of_e(c, [product, after], true)
}

/// The cube root. It's exact for third powers of whole numbers.
pub fn cube_root<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let (size, sign) = (without_sign(c, x), sign_of(c, x));
    // What's left of a third if it's rounded to a float.
    let third = [c.float(1.0 / 3.0), c.float(1.850371707708594e-17)];
    let root = power_of_size(c, size, third, true);
    c.or(root, sign)
}

/// The numbers in a table are for `z` from here on, up to twice as much. That's a bit less than the root of 2 divided by 2. Rows are for `2^45` floats, so 1 is
/// at the start of one.
const START: u64 = 0x3fe6_a000_0000_0000;
const ROW_BITS: usize = 7;

/// The sums of `ln(2) * e` and the first part of a logarithm in the table are exact, because both have only this many bits after the point.
const FIRST_BITS: u32 = 42;

/// The logarithm as the sum of two floats, of which the second one is at most half a unit of the last digit of the first one. If it's infinite or NaN, the second
/// one can be anything. With `doublings`, it's the one of `x * 2^doublings`.
fn logarithm_parts<C: Calculate>(c: &mut C, x: C::Number, doublings: Option<C::Number>) -> [C::Number; 2] {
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
    let mut e = c.subtract(e, too_much);
    if let Some(doublings) = doublings {
        e = c.add(e, doublings);
    }
    let offset = c.shift_right(distance, 52 - ROW_BITS - ROW_SIZE);
    let rows = c.bits(((1 << ROW_BITS) - 1) << ROW_SIZE);
    let offset = c.and(offset, rows);
    let [inverse, first, rest, _] = c.row(&TABLE.rows, offset);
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
    rows: Vec<Row>,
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
pub fn memory() -> [Range<usize>; 2] {
    [&TABLE.rows, &arcs::TABLE].map(|rows| {
        let range = rows.as_ptr_range();
        range.start as usize..range.end as usize
    })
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

    fn divide(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.fdiv_2d(a, b)
    }

    fn square_root(&mut self, a: Val<D2>) -> Val<D2> {
        self.fsqrt_2d(a)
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

    fn xor(&mut self, a: Val<D2>, b: Val<D2>) -> Val<D2> {
        self.eor(a, b)
    }

    fn select(&mut self, condition: Val<D2>, yes: Val<D2>, no: Val<D2>) -> Val<D2> {
        Builder::select(self, condition, yes, no)
    }

    fn unless_rare(&mut self, is_rare: Val<D2>, x: Val<D2>, result: Val<D2>, function: &'static RareLanes) -> Val<D2> {
        // All bits of a lane are set where it's rare, so the sum of both is only 0 if none is.
        let any = self.addp_d(is_rare);
        let any = self.fmov_x_d(any);
        let function = self.constant::<P>(function as *const RareLanes as u64);
        self.rare_2d(any, x, result, function)
    }

    fn row(&mut self, table: &'static [Row], offset: Val<D2>) -> [Val<D2>; 4] {
        let table = self.constant::<P>(table.as_ptr() as u64);
        let offsets = [self.fmov_x_d(offset.cast()), self.umov_x_high(offset)];
        let [(a, b), (c, d)] = offsets.map(|offset| {
            let row = self.add_p(table, offset);
            self.ldp_q(row, 0)
        });
        [self.uzp1_2d(a.cast(), c.cast()), self.uzp2_2d(a.cast(), c.cast()), self.uzp1_2d(b.cast(), d.cast()), self.uzp2_2d(b.cast(), d.cast())]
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

    fn divide(&mut self, a: u64, b: u64) -> u64 {
        Simple::floats([a, b], |[a, b]| a / b)
    }

    fn square_root(&mut self, a: u64) -> u64 {
        Simple::floats([a], |[a]| a.sqrt())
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

    fn xor(&mut self, a: u64, b: u64) -> u64 {
        a ^ b
    }

    fn select(&mut self, condition: u64, yes: u64, no: u64) -> u64 {
        condition & yes | !condition & no
    }

    fn unless_rare(&mut self, is_rare: u64, x: u64, result: u64, function: &'static RareLanes) -> u64 {
        if is_rare == 0 { result } else { function.call(x, result) }
    }

    fn row(&mut self, table: &'static [Row], offset: u64) -> [u64; 4] {
        table[offset as usize >> ROW_SIZE].map(f64::to_bits)
    }
}

fn all_bits(condition: bool) -> u64 {
    if condition { u64::MAX } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{array::from_fn, fmt::Write};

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

    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            random::next(&mut self.0)
        }

        /// From -1 to 1.
        fn part(&mut self) -> f64 {
            self.next() as i64 as f64 / 2f64.powi(63)
        }

        /// Any float that isn't negative, or one that's close to 1.
        fn float(&mut self) -> f64 {
            match self.next() % 3 {
                // There's only one NaN, because `NaN^0` is 1, but for one that asks for an exception, the C library returns NaN.
                0 => Some(f64::from_bits(self.next() >> 1)).filter(|float| !float.is_nan()).unwrap_or(f64::NAN),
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

    /// A number that has a result, from all of them.
    fn number_for(function: Trigonometric, random: &mut Random) -> f64 {
        let any = random.float();
        let any = if random.next() % 2 == 0 { any } else { -any };
        match function {
            Trigonometric::Sin | Trigonometric::Cos | Trigonometric::Tan | Trigonometric::Cot => match random.next() % 4 {
                0 => any,
                // As close as possible to where one of them is 0.
                1 => (random.next() >> (random.next() % 64)) as f64 * std::f64::consts::FRAC_PI_2,
                _ => random.part() * 10.0,
            },
            Trigonometric::Asin | Trigonometric::Acos | Trigonometric::Atanh => match random.next() % 3 {
                0 => any.clamp(-1.0, 1.0),
                1 => (1.0 - random.part().abs() * 2f64.powi(-((random.next() % 54) as i32))).copysign(any),
                _ => random.part(),
            },
            Trigonometric::Acosh => if random.next() % 2 == 0 { 1.0 + random.float() } else { 1.0 + random.part().abs() },
            Trigonometric::Sinh | Trigonometric::Cosh | Trigonometric::Tanh => if random.next() % 2 == 0 { any } else { random.part() * 711.0 * 2f64.powi(-((random.next() % 20) as i32)) },
            Trigonometric::Atan | Trigonometric::Asinh => if random.next() % 2 == 0 { any } else { random.part() * 5.0 },
        }
    }

    /// Any point, or one close to a diagonal or to an axis.
    fn point(random: &mut Random) -> [f64; 2] {
        let (mut x, mut y) = (random.float(), random.float());
        match random.next() % 3 {
            0 => {}
            1 => (y, x) = (random.part(), random.part()),
            _ => y = x * random.float(),
        }
        [y, x].map(|side| if random.next() % 2 == 0 { side } else { -side })
    }

    fn angle_of(y: f64, x: f64) -> f64 {
        f64::from_bits(angle_of_point(&mut Simple, y.to_bits(), x.to_bits()))
    }

    /// Compares with exact results, which are in `exact.txt` for some of the numbers that `print_results` uses. Not all functions of the C library are exact enough for that.
    #[test]
    fn close_to_exact_results() {
        for line in include_str!("math/exact.txt").lines() {
            let mut parts = line.split(' ');
            let name = parts.next().unwrap();
            let numbers: Vec<f64> = parts.map(|bits| f64::from_bits(u64::from_str_radix(bits, 16).unwrap())).collect();
            let (x, last, expected) = (numbers[0], numbers[numbers.len() - 2], numbers[numbers.len() - 1]);
            let ours = match name {
                "ln" => of(logarithm)(x),
                "log2" => of(logarithm_2)(x),
                "log10" => of(logarithm_10)(x),
                "exp" => of(exponential)(x),
                "cbrt" => of(cube_root)(x),
                "power" => power_of(x, last),
                "atan2" => angle_of(x, last),
                _ => {
                    let function = Trigonometric::ALL.into_iter().find(|function| format!("{function:?}").to_lowercase() == name).unwrap();
                    of(|c, x| function.of(c, x))(x)
                }
            };
            assert!(distance(ours, expected) <= 1, "{name}{:?} is {ours:?} instead of {expected:?}", &numbers[..numbers.len() - 1]);
        }
    }

    /// The same for many more numbers, and the functions for which the C library is exact enough.
    #[test]
    fn angles_are_close_to_the_library() {
        use Trigonometric::*;
        let mut random = Random(2);
        let functions: [(Trigonometric, fn(f64) -> f64); 6] = [(Sin, f64::sin), (Cos, f64::cos), (Tan, f64::tan), (Asin, f64::asin), (Acos, f64::acos), (Atan, f64::atan)];
        for (function, theirs) in functions {
            let ours = of(|c, x| function.of(c, x));
            for _ in 0..100_000 {
                let x = number_for(function, &mut random);
                assert!(distance(ours(x), theirs(x)) <= 1, "{function:?}({x:?}) is {:?} instead of {:?}", ours(x), theirs(x));
            }
        }
        for _ in 0..100_000 {
            let [y, x] = point(&mut random);
            assert!(distance(angle_of(y, x), y.atan2(x)) <= 1, "atan2({y:?}, {x:?}) is {:?} instead of {:?}", angle_of(y, x), y.atan2(x));
        }
    }

    /// For `scripts/semantics/accuracy.py`, which calculates the same with many more digits. Each line has a function, the bits of its arguments, and the ones of our result.
    #[test]
    #[ignore = "it's for a script"]
    fn print_results() {
        let count: usize = std::env::var("MATH_COUNT").map_or(20_000, |count| count.parse().expect("it's a number"));
        let (mut random, mut out) = (Random(3), String::new());
        let mut print = |name: &str, arguments: &[f64], result: f64| {
            write!(out, "{}", name.to_lowercase()).unwrap();
            arguments.iter().chain([&result]).for_each(|number| write!(out, " {:016x}", number.to_bits()).unwrap());
            out.push('\n');
        };
        for _ in 0..count {
            for function in Trigonometric::ALL {
                let x = number_for(function, &mut random);
                print(&format!("{function:?}"), &[x], of(|c, x| function.of(c, x))(x));
            }
            let ([y, x], power) = (point(&mut random), random.part() * 745.0);
            print("atan2", &[y, x], angle_of(y, x));
            print("cbrt", &[x], of(cube_root)(x));
            let size = x.abs();
            print("ln", &[size], of(logarithm)(size));
            print("log2", &[size], of(logarithm_2)(size));
            print("log10", &[size], of(logarithm_10)(size));
            print("exp", &[power], of(exponential)(power));
            print("power", &[size, power / size.ln().abs()], power_of(size, power / size.ln().abs()));
        }
        std::fs::write(std::env::var("MATH_RESULTS").expect("it's a path"), out).expect("it can be written");
    }

    #[test]
    fn unusual_angles() {
        const INFINITY: f64 = f64::INFINITY;
        const PI: f64 = std::f64::consts::PI;
        use Trigonometric::*;
        let is_same = |a: f64, b: f64| a == b && a.is_sign_negative() == b.is_sign_negative() || a.is_nan() && b.is_nan();
        let of = |function: Trigonometric, x: f64| f64::from_bits(function.of(&mut Simple, x.to_bits()));
        for (function, x, expected) in [
            // The closest float to a multiple of pi/2, relative to its size.
            (Cos, 6381956970095103.0 * 2f64.powi(797), -4.687165924254628e-19), (Sin, 1e300, -0.8178819121159085), (Cos, 1e22, 0.523214785395139), (Tan, -1e10, 0.5583496378112418), (Sin, f64::MAX, 0.004961954789184062),
            (Sin, PI, 1.2246467991473532e-16), (Cos, PI, -1.0), (Cos, PI / 2.0, 6.123233995736766e-17), (Tan, PI / 2.0, 16331239353195370.0), (Cot, PI / 2.0, 6.123233995736766e-17),
            (Cot, 0.0, INFINITY), (Cot, -0.0, -INFINITY), (Cot, 5e-324, INFINITY), (Tan, 5e-324, 5e-324), (Sin, 5e-324, 5e-324), (Sin, INFINITY, f64::NAN), (Cos, -INFINITY, f64::NAN),
            (Asin, 1.0, PI / 2.0), (Asin, -1.0, -PI / 2.0), (Asin, 5e-324, 5e-324), (Asin, 1.1, f64::NAN), (Acos, 1.0, 0.0), (Acos, -1.0, PI), (Acos, 0.0, PI / 2.0), (Acos, -1.1, f64::NAN),
            (Atan, INFINITY, PI / 2.0), (Atan, -INFINITY, -PI / 2.0), (Atan, 1.0, PI / 4.0), (Atan, 1e308, PI / 2.0), (Atan, 5e-324, 5e-324),
            (Sinh, 710.4758600739439, 1.7976931348621744e308), (Sinh, 710.5, INFINITY), (Sinh, -INFINITY, -INFINITY), (Sinh, 5e-324, 5e-324), (Cosh, 0.0, 1.0), (Cosh, -INFINITY, INFINITY),
            (Tanh, INFINITY, 1.0), (Tanh, -30.0, -1.0), (Tanh, 5e-324, 5e-324), (Asinh, INFINITY, INFINITY), (Asinh, -INFINITY, -INFINITY), (Asinh, 5e-324, 5e-324), (Asinh, f64::MAX, 710.475860073944),
            (Acosh, 1.0, 0.0), (Acosh, f64::MAX, 710.475860073944), (Acosh, INFINITY, INFINITY), (Acosh, 0.5, f64::NAN), (Atanh, 1.0, INFINITY), (Atanh, -1.0, -INFINITY), (Atanh, 5e-324, 5e-324), (Atanh, 1.5, f64::NAN),
        ] {
            assert!(is_same(of(function, x), expected), "{function:?}({x:?}) is {:?} instead of {expected:?}", of(function, x));
        }
        for function in Trigonometric::ALL {
            assert!(of(function, f64::NAN).is_nan(), "{function:?}(NaN) is {:?}", of(function, f64::NAN));
            let of_zero = of(function, 0.0);
            // All of them are the same for positive and negative numbers, apart from the sign.
            assert!(function == Acosh || function == Acos || of(function, -0.0).abs() == of_zero.abs(), "{function:?} of 0");
        }
        const SIDES: [f64; 12] = [0.0, 5e-324, 1e-300, 1.0, 1e300, INFINITY, -0.0, -5e-324, -1e-300, -1.0, -1e300, -INFINITY];
        for (y, x) in SIDES.into_iter().flat_map(|y| SIDES.map(|x| (y, x))) {
            assert!(distance(angle_of(y, x), y.atan2(x)) <= 1 && is_same(angle_of(y, x).signum(), y.atan2(x).signum()), "atan2({y:?}, {x:?}) is {:?} instead of {:?}", angle_of(y, x), y.atan2(x));
        }
        assert!(angle_of(f64::NAN, INFINITY).is_nan() && angle_of(0.0, f64::NAN).is_nan());
        for number in 0..=1000 {
            let number = number as f64;
            assert_eq!(super::tests::of(cube_root)(number * number * number), number);
        }
        for (x, root) in [(-8.0, -2.0), (INFINITY, INFINITY), (-INFINITY, -INFINITY), (1e-300, 1e-100), (f64::NAN, f64::NAN), (-0.0, -0.0)] {
            assert!(is_same(super::tests::of(cube_root)(x), root), "cbrt({x:?})");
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
        for exponent in -1074..=1023 {
            let power = if exponent < -1022 { f64::from_bits(1 << (exponent + 1074)) } else { 2f64.powi(exponent) };
            assert_eq!(of(logarithm_2)(power), exponent as f64);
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
