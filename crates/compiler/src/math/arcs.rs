//! `atan`, `atan2`, `asin` and `acos`, which all are the angle of a point.
//!
//! ```text
//! the smaller coordinate divided by the larger one: t = n / d, so it's from 0 to 1, and the angle at most 45 degrees
//! t is close to a c with few bits                  → table: atan(c)
//! atan(t) = atan(c) + atan(r) with r = (t - c) / (1 + t * c) = (n - c * d) / (d + c * n)
//! atan(r) = r - r^3 / 3 + r^5 / 5 - ...
//!
//! asin(x): the angle of the point (sqrt(1 - x^2), x)
//! acos(x): the angle of the point (x, sqrt(1 - x^2))
//! ```

use super::{Calculate, EXACT_BITS, ROW_SIZE, Row, exact_product, exact_root, polynomial, sign_of, sum_with_smaller, without_sign};
use std::{f64::consts::{FRAC_PI_2, PI}, sync::LazyLock};

/// What's left of `pi` if that's rounded to a float.
const REST_OF_PI: f64 = 1.2246467991473532e-16;

pub fn arc_tangent<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    // From here on, it's always the same.
    let (most, one, zero) = (c.float(1e300), c.float(1.0), c.float(0.0));
    let size = without_sign(c, x);
    let size = c.smaller(size, most);
    let angle = angle(c, [size, zero], [one, zero], one);
    let sign = sign_of(c, x);
    c.or(angle, sign)
}

pub fn arc_sine<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let (size, sign, zero) = (without_sign(c, x), sign_of(c, x), c.float(0.0));
    let other = other_side(c, size);
    let angle = angle(c, [size, zero], other, zero);
    c.or(angle, sign)
}

pub fn arc_cosine<C: Calculate>(c: &mut C, x: C::Number) -> C::Number {
    let (size, zero) = (without_sign(c, x), c.float(0.0));
    let other = other_side(c, size);
    angle(c, other, [size, zero], x)
}

/// `atan2(y, x)`
pub fn angle_of_point<C: Calculate>(c: &mut C, y: C::Number, x: C::Number) -> C::Number {
    let [high, wide] = [y, x].map(|side| without_sign(c, side));
    let (zero, one, infinity) = (c.float(0.0), c.float(1.0), c.float(f64::INFINITY));
    // If both are infinite, that counts as if they were the same.
    let is_infinite = [high, wide].map(|side| c.is_equal(side, infinity));
    let is_any = c.or(is_infinite[0], is_infinite[1]);
    // Neither of them may be close to the largest or smallest floats. Where these factors make a coordinate 0 or lose digits, the other one is far larger.
    let (large, small) = (c.float(2f64.powi(900)), c.float(2f64.powi(-900)));
    let (up, down) = (c.float(2f64.powi(100)), c.float(2f64.powi(-100)));
    let sides = [c.is_less(high, large), c.is_less(wide, large)];
    let is_usual = c.and(sides[0], sides[1]);
    let factor = c.select(is_usual, one, down);
    let sides = [c.is_less(high, small), c.is_less(wide, small)];
    let is_small = c.and(sides[0], sides[1]);
    let factor = c.select(is_small, up, factor);
    let [high, wide] = [0, 1].map(|i| {
        let side = c.multiply([high, wide][i], factor);
        let instead = c.and(is_infinite[i], one);
        c.select(is_any, instead, side)
    });
    let angle = angle(c, [high, zero], [wide, zero], x);
    let sign = sign_of(c, y);
    let angle = c.or(angle, sign);
    let is_number = [y, x].map(|side| c.is_equal(side, side));
    let is_number = c.and(is_number[0], is_number[1]);
    let nan = c.add(y, x);
    c.select(is_number, angle, nan)
}

/// `sqrt(1 - x^2)`, for an `x` that isn't negative.
fn other_side<C: Calculate>(c: &mut C, x: C::Number) -> [C::Number; 2] {
    let one = c.float(1.0);
    let [square, too_much] = exact_product(c, x, x);
    let most = c.subtract(one, square);
    let kept = c.subtract(one, most);
    let rest = c.subtract(kept, square);
    let rest = c.add(rest, too_much);
    let sum = sum_with_smaller(c, most, rest);
    exact_root(c, sum)
}

/// The angle of a point above the x-axis, from 0 to pi. Its two coordinates are sums, without their signs. `side` has the one of the second coordinate.
fn angle<C: Calculate>(c: &mut C, y: [C::Number; 2], x: [C::Number; 2], side: C::Number) -> C::Number {
    let (zero, one) = (c.float(0.0), c.float(1.0));
    let is_steep = c.is_less(x[0], y[0]);
    let [n, n_rest] = [0, 1].map(|i| c.select(is_steep, x[i], y[i]));
    let [d, d_rest] = [0, 1].map(|i| c.select(is_steep, y[i], x[i]));
    // The angle of the point in the middle is 0.
    let is_zero = c.is_equal(d, zero);
    let d = c.select(is_zero, one, d);

    let inverse = c.divide(one, d);
    let t = c.multiply(n, inverse);
    let (parts, part) = (c.float(PARTS as f64), c.float(1.0 / PARTS as f64));
    let number = c.multiply(t, parts);
    let number = c.round(number);
    let close = c.multiply(number, part);
    let row = c.to_integer(number);
    let offset = c.shift_left(row, ROW_SIZE as u64);
    let [of_close, of_close_rest, factor, _] = c.row(&TABLE, offset);

    let above = c.multiply_subtract(n, close, d);
    let above_rest = c.multiply_subtract(n_rest, close, d_rest);
    let below = c.multiply_add(d, close, n);
    let kept = c.subtract(d, below);
    let below_rest = c.multiply_add(kept, close, n);
    let below_rest = c.add(below_rest, d_rest);
    let below_rest = c.multiply_add(below_rest, close, n_rest);
    let r = c.divide(above, below);
    let rest = c.multiply_subtract(above, r, below);
    let rest = c.add(rest, above_rest);
    let rest = c.multiply_subtract(rest, r, below_rest);
    // `1 / below`, up to 1%, is enough for this.
    let inverse = c.multiply(inverse, factor);
    let after = c.multiply(rest, inverse);

    let square = c.multiply(r, r);
    let others = polynomial(c, square, &[-1.0 / 3.0, 1.0 / 5.0, -1.0 / 7.0, 1.0 / 9.0]);
    let cube = c.multiply(r, square);
    let after = c.multiply_add(after, cube, others);
    let after = c.add(after, of_close_rest);

    // It's this, a quarter of a circle minus this, or plus this, or a half minus this.
    let is_left = c.shift_right(side, 63);
    let [start, start_rest] = [[FRAC_PI_2, PI], [REST_OF_PI / 2.0, REST_OF_PI]].map(|[quarter, half]| {
        let (quarter, half) = (c.float(quarter), c.float(half));
        let flat = c.and(is_left, half);
        c.select(is_steep, quarter, flat)
    });
    let is_backwards = c.xor(is_steep, is_left);
    let sign = sign_of(c, is_backwards);
    let [of_close, r, after] = [of_close, r, after].map(|part| c.xor(part, sign));
    let [sum, first_rest] = sum_with_smaller(c, start, of_close);
    let [sum, second_rest] = sum_with_smaller(c, sum, r);
    let after = c.add(after, start_rest);
    let after = c.add(after, first_rest);
    let after = c.add(after, second_rest);
    c.add(sum, after)
}

/// The table has a row for each multiple of `1 / PARTS` up to 1.
const PARTS: usize = 32;

/// `atan(c)` in two parts, and `1 / (1 + c^2)`.
pub static TABLE: LazyLock<Vec<Row>> = LazyLock::new(|| {
    let row = |number: usize| {
        let close = number as f64 / PARTS as f64;
        let [first, rest] = arc_tangent_of_part(number as i128);
        [first, rest, 1.0 / (1.0 + close * close), 0.0]
    };
    (0..=PARTS).map(row).collect()
});

/// `atan(number / PARTS)` as the sum of two floats. With `c = a / b` and `q = a^2 / (a^2 + b^2)`, that's
/// `a * b / (a^2 + b^2) * (1 + 2/3 * q + 2/3 * 4/5 * q^2 + ...)`, which Euler found.
fn arc_tangent_of_part(number: i128) -> [f64; 2] {
    let (a, b) = (number, PARTS as i128);
    let squares = a * a + b * b;
    let (mut part, mut sum, mut n) = ((a * b << EXACT_BITS) / squares, 0, 2);
    while part != 0 {
        sum += part;
        part = part * (a * a) / squares * n / (n + 1);
        n += 2;
    }
    let unit = 2f64.powi(-(EXACT_BITS as i32));
    let first = sum as f64;
    [first * unit, (sum - first as i128) as f64 * unit]
}
