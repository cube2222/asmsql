//! `sin`, `cos`, `tan` and `cot`.
//!
//! ```text
//! x = k * pi/2 + r, where r is at most pi/4 in both directions
//! sin(x):  one of sin(r), cos(r), -sin(r) and -cos(r), depending on k
//! ```
//!
//! What's difficult is `r`, because `x` can be very close to a multiple of `pi/2`. Then nearly all digits of `x` cancel out, and those that are left have to be
//! right. So it takes 160 bits of `pi/2` below [`LARGE`]. From there on, it would take far more. But only `k` modulo 4 matters, so what's needed of
//! `2/pi` are the 212 bits that start where the product with `x` is below 4. There's a table with these for each exponent of `x`. Payne and Hanek found that in 1983, and [Ng
//! describes it](https://userpages.cs.umbc.edu/phatak/645/supl/Ng-ArgReduction.pdf): at most 61 zeros come before the first bit of what's left, so 121 bits after the point are enough.

use super::{Calculate, ROW_SIZE, Row, Simple, exact_product, exact_sum, polynomial, quotient, sign_of, sum_with_smaller, without_sign};
use backend::RareLanes;
use std::{f64::consts::{FRAC_2_PI, FRAC_PI_2}, sync::LazyLock};

/// What comes after the first 53 bits of `pi/2`.
const REST_OF_PI_2: [f64; 2] = [6.123233995736766e-17, -1.4973849048591698e-33];

/// From here on, that's not enough anymore, and it takes the table. Such numbers hardly ever occur, so plain Rust does that.
const LARGE: f64 = (1u64 << 45) as f64;

/// The exponent of [`LARGE`] as it's stored.
const FIRST: u64 = 1023 + 45;

pub fn sine<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    static LARGE_SINE: RareLanes = RareLanes::new(|x, result| if_large(x, result, sine_of));
    unless_large(c, x, sine_of, &LARGE_SINE)
}

pub fn cosine<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    static LARGE_COSINE: RareLanes = RareLanes::new(|x, result| if_large(x, result, cosine_of));
    unless_large(c, x, cosine_of, &LARGE_COSINE)
}

pub fn tangent<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    static LARGE_TANGENT: RareLanes = RareLanes::new(|x, result| if_large(x, result, |c, x, r| tangent_of(c, x, r, false)));
    unless_large(c, x, |c, x, r| tangent_of(c, x, r, false), &LARGE_TANGENT)
}

/// `1 / tan(x)`
pub fn cotangent<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    static LARGE_COTANGENT: RareLanes = RareLanes::new(|x, result| if_large(x, result, |c, x, r| tangent_of(c, x, r, true)));
    unless_large(c, x, |c, x, r| tangent_of(c, x, r, true), &LARGE_COTANGENT)
}

/// How many quarters of a circle are in an angle without its sign, and what's left, as a sum. Only the last two bits of the first one count.
type Reduced<N> = (N, [N; 2]);

/// A function of an angle, which it gets together with that. Angles from [`LARGE`] on are left to Rust.
fn unless_large<C: Calculate>(c: &mut C, x: C::Number, function: impl Fn(&mut C, C::Number, Reduced<C::Number>) -> C::Number, large: &'static RareLanes) -> C::Number {
    let size = without_sign(c, x);
    let reduced = reduced(c, size);
    let result = function(c, x, reduced);
    // Also infinity, but not NaN.
    let before = c.float(LARGE.next_down());
    let is_large = c.is_less(before, size);
    c.unless_rare(is_large, x, result, large)
}

fn if_large(x: u64, result: u64, function: impl Fn(&mut Simple, u64, Reduced<u64>) -> u64) -> u64 {
    let size = f64::from_bits(x).abs();
    if size >= LARGE { function(&mut Simple, x, reduced_large(&mut Simple, size.to_bits())) } else { result }
}

fn sine_of<C: Calculate>(c: &mut C, x: C::Number, (quadrant, r): Reduced<C::Number>) -> C::Number {
    let [sine, cosine] = both(c, r).map(|[value, rest]| c.add(value, rest));
    let is_odd = is_odd(c, quadrant);
    let result = c.select(is_odd, cosine, sine);
    let (changes, sign) = (is_negative(c, quadrant), sign_of(c, x));
    let sign = c.xor(changes, sign);
    c.xor(result, sign)
}

fn cosine_of<C: Calculate>(c: &mut C, _: C::Number, (quadrant, r): Reduced<C::Number>) -> C::Number {
    let [sine, cosine] = both(c, r).map(|[value, rest]| c.add(value, rest));
    let is_odd = is_odd(c, quadrant);
    let result = c.select(is_odd, sine, cosine);
    let one = c.bits(1);
    let next = c.add_integers(quadrant, one);
    let sign = is_negative(c, next);
    c.xor(result, sign)
}

fn tangent_of<C: Calculate>(c: &mut C, x: C::Number, (quadrant, r): Reduced<C::Number>, is_inverse: bool) -> C::Number {
    let [sine, cosine] = both(c, r).map(|[value, rest]| sum_with_smaller(c, value, rest));
    // After a quarter, the tangent is -1 / tan(r).
    let is_odd = is_odd(c, quadrant);
    let [mut above, mut below] = [[cosine, sine], [sine, cosine]].map(|[odd, even]| [0, 1].map(|i| c.select(is_odd, odd[i], even[i])));
    if is_inverse {
        (above, below) = (below, above);
    }
    let result = quotient(c, above, below);
    let (changes, sign) = (sign_of(c, is_odd), sign_of(c, x));
    let sign = c.xor(changes, sign);
    c.xor(result, sign)
}

/// All bits are set for an odd number of quarters.
fn is_odd<C: Calculate>(c: &mut C, quadrant: C::Number) -> C::Number {
    let (zero, one) = (c.bits(0), c.bits(1));
    let last = c.and(quadrant, one);
    c.subtract_integers(zero, last)
}

/// The sign of a sine in this quadrant.
fn is_negative<C: Calculate>(c: &mut C, quadrant: C::Number) -> C::Number {
    let two = c.bits(2);
    let half = c.and(quadrant, two);
    c.shift_left(half, 62)
}

/// The sine and cosine of `r + rest`, both as the sum of a float and something smaller.
fn both<C: Calculate>(c: &mut C, [r, rest]: [C::Number; 2]) -> [[C::Number; 2]; 2] {
    let (one, half) = (c.float(1.0), c.float(0.5));
    let [square, too_much] = exact_product(c, r, r);
    let halved = c.multiply(square, half);

    // r - r^3 / 3! + r^5 / 5! - ...
    let factors = c.polynomial_of_factorials(3, square);
    let cube = c.multiply(r, square);
    let after = c.multiply_subtract(rest, rest, halved);
    let sine = [r, c.multiply_subtract(after, cube, factors)];

    // 1 - r^2 / 2! + r^4 / 4! - ...
    let factors = c.polynomial_of_factorials(4, square);
    let most = c.subtract(one, halved);
    let kept = c.subtract(one, most);
    let after = c.subtract(kept, halved);
    let after = c.multiply_add(after, too_much, half);
    let after = c.multiply_subtract(after, r, rest);
    let fourth = c.multiply(square, square);
    [sine, [most, c.multiply_add(after, fourth, factors)]]
}

trait Factorials: Calculate {
    /// `1 / first! - x / (first + 2)! + x^2 / (first + 4)! - ...`
    fn polynomial_of_factorials(&mut self, first: u32, x: Self::Number) -> Self::Number;
}

impl<C: Calculate> Factorials for C {
    fn polynomial_of_factorials(&mut self, first: u32, x: C::Number) -> C::Number {
        let factors: Vec<f64> = (0..8).map(|i| {
            let factorial: f64 = (1..=first + 2 * i).map(f64::from).product();
            if i % 2 == 0 { 1.0 / factorial } else { -1.0 / factorial }
        }).collect();
        polynomial(self, x, &factors)
    }
}

fn reduced<C: Calculate>(c: &mut C, size: C::Number) -> Reduced<C::Number> {
    let (inverse, first) = (c.float(FRAC_2_PI), c.float(FRAC_PI_2));
    let k = c.multiply(size, inverse);
    let k = c.round(k);
    // This is exact: it's hardly larger than pi/4, and has no bits after the last one of `first`.
    let r = c.multiply_subtract(size, k, first);
    let [second, third] = REST_OF_PI_2.map(|part| c.float(-part));
    let [part, too_much] = exact_product(c, k, second);
    let [r, rest] = exact_sum(c, r, part);
    let rest = c.subtract(rest, too_much);
    let rest = c.multiply_add(rest, k, third);
    (c.to_integer(k), sum_with_smaller(c, r, rest))
}

/// The same from [`LARGE`] on. `x` is a whole number `m` with 53 bits, times a power of 2. The table has that power, multiplied with `2/pi` and modulo 4.
fn reduced_large<C: Calculate>(c: &mut C, size: C::Number) -> Reduced<C::Number> {
    let exponent = c.shift_right(size, 52);
    let first = c.bits(FIRST);
    let row = c.subtract_integers(exponent, first);
    let offset = c.shift_left(row, ROW_SIZE as u64);
    let table = c.row(&TABLE, offset);

    let zero = c.bits(0);
    let (mantissa, whole) = (c.bits((1 << 52) - 1), c.float(2f64.powi(52)));
    let m = c.and(size, mantissa);
    let m = c.or(m, whole);
    // All bits of the first two products are multiples of 2^-51 and 2^-104, so what's left of them without whole numbers is exact.
    let [[a, a_too_much], [b, b_too_much], [d, d_too_much]] = [0, 1, 2].map(|i| exact_product(c, m, table[i]));
    let mut without_whole = |number| {
        let whole = c.round(number);
        [whole, c.subtract(number, whole)]
    };
    let ([quarters, a], [of_b, b]) = (without_whole(a), without_whole(b));
    let a = c.subtract(a, a_too_much);
    let of_a = c.round(a);
    let part = c.subtract(a, of_a);
    let sum = c.add(part, b);
    let of_sum = c.round(sum);
    let part = c.subtract(part, of_sum);
    // They can cancel each other out nearly completely.
    let [part, rest] = exact_sum(c, part, b);
    let b_rest = c.subtract(zero, b_too_much);
    let [next, after] = exact_sum(c, d, b_rest);
    let after = c.add(after, rest);
    let after = c.subtract(after, d_too_much);
    let after = c.multiply_add(after, m, table[3]);
    let [part, rest] = exact_sum(c, part, next);
    let rest = c.add(rest, after);

    let (first, second) = (c.float(FRAC_PI_2), c.float(REST_OF_PI_2[0]));
    let [r, too_much] = exact_product(c, part, first);
    let after = c.multiply(rest, first);
    let after = c.multiply_add(after, part, second);
    let after = c.subtract(after, too_much);
    let more = c.add(of_a, of_b);
    let more = c.add(more, of_sum);
    let [quarters, more] = [quarters, more].map(|number| c.to_integer(number));
    (c.add_integers(quarters, more), sum_with_smaller(c, r, after))
}

/// The first bits of `2/pi` after the point.
const TWO_BY_PI: [u64; 20] = [
    0xa2f9836e4e441529, 0xfc2757d1f534ddc0, 0xdb6295993c439041, 0xfe5163abdebbc561,
    0xb7246e3a424dd2e0, 0x06492eea09d1921c, 0xfe1deb1cb129a73e, 0xe88235f52ebb4484,
    0xe99c7026b45f7e41, 0x3991d639835339f4, 0x9c845f8bbdf9283b, 0x1ff897ffde05980f,
    0xef2f118b5a0a6d1f, 0x6d367ecf27cb09b7, 0x4f463f669e5fea2d, 0x7527bac7ebe5f17b,
    0x3d0739f78a5292ea, 0x6bfb5fb11f8d5d08, 0x56033046fc7b6bab, 0xf0cfbc209af4361d,
];

/// For each exponent from [`FIRST`] on, four floats that follow each other: they have the bits from 2 to 2^-51, up to 2^-104, 2^-157 and 2^-210. The last row is
/// for infinity.
static TABLE: LazyLock<Vec<Row>> = LazyLock::new(|| {
    // The bit of `2/pi` that stands for `2^-number`.
    let bit = |number: i64| number > 0 && TWO_BY_PI[(number - 1) as usize / 64] >> (63 - (number - 1) % 64) & 1 == 1;
    let row = |exponent: u64| {
        if exponent == 2047 {
            return [f64::NAN; 4];
        }
        // `m` has 52 bits after the first one.
        let shift = exponent as i64 - 1023 - 52;
        std::array::from_fn(|part| {
            let last = 53 * (part as i64 + 1) - 2;
            let bits = (last - 52..=last).fold(0u64, |bits, number| bits << 1 | bit(number + shift) as u64);
            bits as f64 * 2f64.powi(-last as i32)
        })
    };
    (FIRST..=2047).map(row).collect()
});
