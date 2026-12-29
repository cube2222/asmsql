//! Numbers. Their digits are converted 16 at once:
//!
//! ```text
//! "-12.75,"   →  digits 1 2 7 5, moved to the end of 16 lanes  →  12, 75  →  1275  →  -1275 / 100
//! ```

use super::{OfValues, Source};
use crate::Type;
use backend::{B16, BitRange, Builder, Cond, Function, H8, Mask, P, S4, Val, Var, X};
use std::ops::Range;

/// By how many digits there are, where each of 16 lanes gets its digit from, if they are moved to the end.
static MOVE_TO_END: [[u8; 16]; 17] = {
    let mut table = [[0xff; 16]; 17];
    let mut count = 0;
    while count <= 16 {
        let mut i = 0;
        while i < count {
            table[count][16 - count + i] = i as u8;
            i += 1;
        }
        count += 1;
    }
    table
};

/// The most digits that this can convert. They always fit in 64 bits without a sign.
pub(crate) const MOST_DIGITS: usize = 19;

/// Powers of ten, as integers and as floats. They are exact.
pub(crate) static POWERS: [u64; MOST_DIGITS + 1] = {
    let mut powers = [1; MOST_DIGITS + 1];
    let mut i = 1;
    while i < powers.len() {
        powers[i] = powers[i - 1] * 10;
        i += 1;
    }
    powers
};

static FLOAT_POWERS: [f64; MOST_DIGITS + 1] = {
    let mut powers = [1.0; MOST_DIGITS + 1];
    let mut i = 1;
    while i < powers.len() {
        powers[i] = POWERS[i] as f64;
        i += 1;
    }
    powers
};

/// What it takes to divide by a power of ten.
#[repr(C)]
#[derive(Clone, Copy)]
struct Inverse {
    /// The first 128 bits of `1 / 5^n`, rounded up. The very first bit is 1.
    high: u64,
    low: u64,
    /// The exponent of `1 / 10^n` as a float has it, for a number whose first bit is the first of 64.
    exponent: u64,
    unused: u64,
}

static INVERSES: [Inverse; MOST_DIGITS + 1] = {
    let mut table = [Inverse { high: 1 << 63, low: 0, exponent: 1023 + 63, unused: 0 }; MOST_DIGITS + 1];
    let mut power = 1u128;
    let mut n = 1;
    while n < table.len() {
        power *= 5;
        // Long division of `2^k / 5^n`, one bit after the other. The first 1 is at the start of the 128 bits.
        let (mut quotient, mut rest, mut bits) = (0u128, 1u128, 0u64);
        while quotient >> 127 == 0 {
            rest <<= 1;
            quotient <<= 1;
            if rest >= power {
                rest -= power;
                quotient |= 1;
            }
            bits += 1;
        }
        quotient += 1;
        // It stands for `quotient / 2^bits`, and `1 / 10^n` has another `2^n` below.
        table[n] = Inverse { high: (quotient >> 64) as u64, low: quotient as u64, exponent: 1023 + 63 + 127 - bits - n as u64, unused: 0 };
        n += 1;
    }
    table
};

pub fn memory() -> Vec<Range<usize>> {
    fn range<T>(table: &'static [T]) -> Range<usize> {
        let range = table.as_ptr_range();
        range.start as usize..range.end as usize
    }
    vec![range(&MOVE_TO_END), range(&POWERS), range(&FLOAT_POWERS), range(&INVERSES)]
}

/// Loads 16 characters. If they are digits, these are their values, and otherwise something above 9.
pub(crate) fn load(f: &mut Builder, at: Val<P>, offset: usize) -> Val<B16> {
    let (bytes, zeros) = (f.ldur_q(at, offset), f.constant::<B16>([b'0'; 16]));
    f.sub_16b(bytes.cast(), zeros)
}

/// The number that the first digits stand for, given 4 times how many there are.
fn combine(f: &mut Builder, digits: Val<B16>, nibbles: Val<X>) -> Val<X> {
    let digits = moved_to_end(f, digits, nibbles);
    combine_all(f, digits)
}

/// The same digits with zeros before them, and nothing after them.
pub(crate) fn moved_to_end(f: &mut Builder, digits: Val<B16>, nibbles: Val<X>) -> Val<B16> {
    let table = f.constant::<P>(MOVE_TO_END.as_ptr() as u64);
    let places = f.add_p_scaled(table, nibbles, 2);
    let places = f.ldr_q(places, 0);
    f.tbl_16b(digits, places.cast())
}

/// The number that 16 digits stand for.
pub(crate) fn combine_all(f: &mut Builder, digits: Val<B16>) -> Val<X> {
    // Pairs of neighbors are put together until there are only two numbers.
    let tens = f.constant::<B16>(std::array::from_fn(|i| if i % 2 == 0 { 10 } else { 1 }));
    let scaled = f.mul_16b(digits, tens);
    let pairs = f.uaddlp_8h(scaled);
    let hundreds = f.constant::<H8>(std::array::from_fn(|i| if i % 2 == 0 { 100 } else { 1 }));
    let scaled = f.mul_8h(pairs, hundreds);
    let fours = f.uaddlp_4s(scaled);
    let ten_thousands = f.constant::<S4>([10_000, 1, 10_000, 1]);
    let scaled = f.mul_4s(fours, ten_thousands);
    let eights = f.uaddlp_2d(scaled);
    let (high, low) = (f.fmov_x_d(eights.cast()), f.umov_x_high(eights));
    let by = f.constant::<X>(POWERS[8]);
    f.madd_x(high, by, low)
}

/// Skips a minus, and returns 1 if there was one, or 0.
pub(crate) fn skip_sign(f: &mut Builder, at: Val<P>) -> (Var<P>, Var<X>) {
    let first = f.ldrb(at, 0);
    let negative = f.compare_x_imm(first, Cond::Eq, b'-' as usize);
    let at = f.add_p(at, negative);
    (f.variable(at), f.variable(negative))
}

pub fn integers<S: OfValues>(ty: Type) -> Function {
    let (mut source, at) = S::new();
    integer(&mut source, at, ty);
    source.into_function()
}

/// The next value if it's a whole number, with 32 or 64 bits. For one without a sign, everything from 2^63 on is unusual, and so are negative ones, which are an error.
pub fn integer(source: &mut impl Source, at: Val<P>, ty: Type) {
    let f = source.f();
    let (long, finish) = (f.label(), f.label());
    let (at, negative) = skip_sign(f, at);
    let digits = load(f, at.fixed(), 0);
    let others = source.others(digits, at.fixed(), 0);
    let f = source.f();
    let count = f.trailing_zeros_x(others);
    let number = combine(f, digits, count);
    let number = f.variable(number);
    let is_number = f.compare_x_imm(count, Cond::Ne, 0);
    let is_number = f.variable(is_number);
    let count_bytes = f.lsr_x(count, 2);
    let end = f.add_p(at, count_bytes);
    let end = f.variable(end);
    f.branch_x_imm(count, Cond::Eq, 64, long);

    f.place(finish);
    let mut value = f.negate_if_x(number, negative);
    let mut is_usual = f.get(is_number);
    if ty == Type::UInt64 {
        let first = f.constant::<X>(1 << 63);
        let is_negative = f.lsr_x(value, 63);
        (value, is_usual) = (f.eor_x(value, first), f.bic_x(is_usual, is_negative));
    }
    if ty == Type::Int32 {
        let largest = f.constant::<X>(i32::MAX as u64);
        let largest = f.add_x(largest, negative);
        let fits = f.compare_x(number, Cond::BelowEq, largest);
        is_usual = f.and_x(is_usual, fits);
    }
    let ends = source.ends_at(end.fixed());
    let is_usual = source.f().and_x(ends, is_usual);
    source.finish(value, is_usual, ty);

    // At least 16 digits.
    let f = source.f();
    f.place(long);
    let digits = load(f, at.fixed(), 16);
    let others = source.others(digits, at.fixed(), 16);
    let f = source.f();
    let count = f.trailing_zeros_x(others);
    let low = combine(f, digits, count);
    let count = f.lsr_x(count, 2);
    let after = f.add_p(end, count);
    f.set(end, after);
    // The number may be wrong if there are more digits, but that's as safe.
    let most = f.constant::<X>((MOST_DIGITS - 16) as u64);
    let is_short = f.compare_x(count, Cond::BelowEq, most);
    let count = f.select_x(count, Cond::Above, most, most, count);
    let powers = f.constant::<P>(POWERS.as_ptr() as u64);
    let power = f.ldr_x_at(powers, count);
    let all = f.madd_x(number, power, low);
    f.set(number, all);
    let largest = f.constant::<X>(i64::MAX as u64);
    let largest = f.add_x(largest, negative);
    let fits = f.compare_x(all, Cond::BelowEq, largest);
    let fits = f.and_x(fits, is_short);
    f.set(is_number, fits);
    f.jump(finish);
}

/// Where the point is among 16 characters, whether there is one, and where the number ends. Without a point, the first of these is the
/// end, and that is 16 if there's nothing but digits.
fn find_point(source: &mut impl Source, digits: Val<B16>, at: Var<P>) -> [Var<X>; 3] {
    // One bit for each character that isn't a digit. The first one can be the point.
    let others = source.others(digits, at.fixed(), 0);
    let f = source.f();
    let marks = f.constant::<X>(0x8888_8888_8888_8888);
    let marks = f.and_x(others, marks);
    let first = f.trailing_zeros_x(marks);
    let without_first = f.sub_x_imm(marks, 1);
    let marks = f.and_x(marks, without_first);
    let second = f.trailing_zeros_x(marks);
    let first = f.lsr_x(first, 2);
    let first = f.variable(first);
    let point = f.ldrb_at(at, first);
    let has_point = f.compare_x_imm(point, Cond::Eq, b'.' as usize);
    let has_point = f.variable(has_point);
    // Without a second one, this is 16.
    let second = f.lsr_x(second, 2);
    let zero = f.constant::<X>(0);
    let last = f.select_x(has_point, Cond::Ne, zero, second, first.fixed());
    [first, has_point, f.variable(last)]
}

/// The next value if it's a decimal with up to 15 digits. Those with more digits after the point than the type has are rounded, and half of
/// the last one goes away from 0.
pub fn decimal(source: &mut impl Source, at: Val<P>, digits: u8, scale: u8) {
    let ty = Type::Decimal { digits, scale };
    let (at, negative) = skip_sign(source.f(), at);
    let characters = load(source.f(), at.fixed(), 0);
    let [first, has_point, last] = find_point(source, characters, at);
    let f = source.f();
    let count = f.sub_x(last, has_point);
    let characters = without_point(f, characters, at, 0, first.fixed());
    let count_nibbles = f.lsl_x(count, 2);
    let number = combine(f, characters, count_nibbles);

    // Without a point, there are 0 after it. If it's right after these characters, the value is unusual, but this must not be negative.
    let after_point = f.sub_or_zero_x(count, first);
    let scale = f.constant::<X>(scale as u64);
    let (missing, too_many) = (f.sub_or_zero_x(scale, after_point), f.sub_or_zero_x(after_point, scale));
    let powers = f.constant::<P>(POWERS.as_ptr() as u64);
    let divisor = f.ldr_x_at(powers, too_many);
    let half = f.lsr_x(divisor, 1);
    let number = f.add_x(number, half);
    let number = f.sdiv_x(number, divisor);
    // Then it fits as well once there are zeros at the end.
    let most = f.constant::<X>(digits.min(18) as u64);
    let most = f.sub_x(most, missing);
    let limit = f.ldr_x_at(powers, most);
    let fits = f.compare_x(number, Cond::Below, limit);
    let factor = f.ldr_x_at(powers, missing);
    let number = f.mul_x(number, factor);
    let value = f.negate_if_x(number, negative);

    let is_number = f.compare_x_imm(count, Cond::Ne, 0);
    let is_short = f.compare_x_imm(last, Cond::Below, 16);
    let end = f.add_p(at, last);
    let is_usual = [fits, is_number, is_short].into_iter().reduce(|all, check| f.and_x(all, check)).unwrap();
    let ends = source.ends_at(end);
    let is_usual = source.f().and_x(ends, is_usual);
    source.finish(value, is_usual, ty);
}

pub fn floats<S: OfValues>(ty: Type) -> Function {
    let (mut source, at) = S::new();
    float(&mut source, at, ty);
    source.into_function()
}

/// The closest float to the next value, with 32 or 64 bits.
pub fn float(source: &mut impl Source, at: Val<P>, ty: Type) {
    let f = source.f();
    let (long, finish) = (f.label(), f.label());
    let (at, negative) = skip_sign(f, at);
    let digits = load(f, at.fixed(), 0);
    let [first, has_point, last] = find_point(source, digits, at);
    let f = source.f();
    f.branch_x_imm(last, Cond::Eq, 16, long);

    let count = f.sub_x(last, has_point);
    let digits = without_point(f, digits, at, 0, first.fixed());
    let count_nibbles = f.lsl_x(count, 2);
    let number = combine(f, digits, count_nibbles);
    // Without a point, this is 0.
    let after_point = f.sub_x(count, first);
    // Both of these are exact, so the result is only rounded once.
    let powers = f.constant::<P>(FLOAT_POWERS.as_ptr() as u64);
    let (number, power) = (f.scvtf_d(number), f.ldr_d_at(powers, after_point));
    let value = f.fdiv_d(number, power);
    let value = f.fmov_x_d(value);
    let value = f.variable(value);
    let is_number = f.compare_x_imm(count, Cond::Ne, 0);
    let is_number = f.variable(is_number);
    let end = f.add_p(at, last);
    let end = f.variable(end);

    f.place(finish);
    let sign = f.lsl_x(negative, 63);
    let mut value_bits = f.orr_x(value, sign);
    let mut is_usual = f.get(is_number);
    if ty == Type::Float32 {
        // It can't be rounded twice if it ends up in the middle of two of them. The number itself may not be exactly there.
        let cut_off = f.and_x_imm(value_bits, Mask(BitRange { start: 0, len: 29 }));
        let middle = f.constant::<X>(1 << 28);
        let is_certain = f.compare_x(cut_off, Cond::Ne, middle);
        is_usual = f.and_x(is_usual, is_certain);
        let wide = f.fmov_d_x(value_bits);
        let narrow = f.fcvtn_2s(wide.cast());
        value_bits = f.smov_x_s(narrow);
    }
    let ends = source.ends_at(end.fixed());
    let is_usual = source.f().and_x(ends, is_usual);
    source.finish(value_bits, is_usual, ty);

    let f = source.f();
    f.place(long);
    let digits = load(f, at.fixed(), 16);
    let others = source.others(digits, at.fixed(), 16);
    let f = source.f();
    long_float(f, at, others, [first, has_point], value, is_number, end);
    f.jump(finish);
}

/// The digits from `offset` on, if the point is at this place. Everything after it moves up.
pub(crate) fn without_point(f: &mut Builder, digits: Val<B16>, at: Var<P>, offset: usize, point: Val<X>) -> Val<B16> {
    let moved = load(f, at.fixed(), offset + 1);
    let places = f.constant::<B16>(std::array::from_fn(|i| (offset + i) as u8));
    let point = f.dup_16b(point);
    let is_before = f.cmhi_16b(point, places);
    f.select(is_before, digits, moved)
}

/// Converts a float with at least 16 characters, and up to 19 digits.
///
/// That's too many for exact floats. So this multiplies with 128 bits of `1 / 10^n`, which is always enough to round the
/// result correctly. See Lemire, "Number Parsing at a Gigabyte per Second".
///
/// `others` are about the 16 characters after the first 16.
fn long_float(f: &mut Builder, at: Var<P>, others: Val<X>, [first, has_point]: [Var<X>; 2], value: Var<X>, is_number: Var<X>, end: Var<P>) {
    /// The digits that are converted first. There are at least 15.
    const FIRST: usize = 12;
    // Without a point, all digits stay where they are. If it comes after the first 16 characters, the value is unusual. But it can also be behind the end, and
    // then it doesn't count.
    let is_within = f.compare_x_imm(first, Cond::Below, 16);
    let has_point = f.and_x(has_point, is_within);
    let (zero, nowhere) = (f.constant::<X>(0), f.constant::<X>(64));
    let first = f.select_x(has_point, Cond::Ne, zero, first, nowhere);
    let last = f.trailing_zeros_x(others);
    let last = f.lsr_x(last, 2);
    let last = f.add_x_imm(last, 16);
    let count = f.sub_x(last, has_point);
    let after = f.add_p(at, last);
    f.set(end, after);

    let (most, first_count) = (f.constant::<X>(MOST_DIGITS as u64), f.constant::<X>(FIRST as u64));
    let is_short = f.compare_x(count, Cond::BelowEq, most);
    // What comes out for more digits doesn't matter, but it must not read anything else.
    let count = f.select_x(count, Cond::Above, most, most, count);
    let digits = load(f, at.fixed(), 0);
    let digits = without_point(f, digits, at, 0, first);
    let first_nibbles = f.constant::<X>(4 * FIRST as u64);
    let high = combine(f, digits, first_nibbles);
    let digits = load(f, at.fixed(), FIRST);
    let digits = without_point(f, digits, at, FIRST, first);
    let rest = f.sub_x(count, first_count);
    let rest_nibbles = f.lsl_x(rest, 2);
    let low = combine(f, digits, rest_nibbles);
    let powers = f.constant::<P>(POWERS.as_ptr() as u64);
    let power = f.ldr_x_at(powers, rest);
    let number = f.madd_x(high, power, low);
    let after_point = f.sub_or_zero_x(count, first);

    let is_positive = f.compare_x_imm(number, Cond::Ne, 0);
    let usual = f.and_x(is_short, is_positive);
    f.set(is_number, usual);
    let bits = divided(f, number, after_point);
    f.set(value, bits);
}

/// The bits of the closest float to `number / 10^n`. The number isn't 0.
fn divided(f: &mut Builder, number: Val<X>, n: Val<X>) -> Val<X> {
    let inverses = f.constant::<P>(INVERSES.as_ptr() as u64);
    let n = f.lsl_x(n, 1);
    let inverse = f.add_p_scaled(inverses, n, 4);
    let (inverse_high, inverse_low) = f.ldp_x(inverse, 0);
    let exponent = f.ldr_x(inverse, 16);
    let shift = f.leading_zeros_x(number);
    let number = f.lsl_x_by(number, shift);
    // The high 128 of the 192 bits of the product.
    let (high, low) = (f.umulh_x(number, inverse_high), f.mul_x(number, inverse_high));
    let more = f.umulh_x(number, inverse_low);
    let low = f.add_x(low, more);
    let carry = f.compare_x(low, Cond::Below, more);
    let high = f.add_x(high, carry);

    // Keeps the 53 bits of the result, and one more to round it. The first bit is either the first or the second one.
    let is_first = f.lsr_x(high, 63);
    let cut = f.add_x_imm(is_first, 64 - 53 - 1 - 1);
    let mantissa = f.lsr_x_by(high, cut);
    // If it's exactly in the middle of two floats, the even one is right. Then all bits that were cut off are 0, or almost,
    // because the inverse is rounded up.
    let back = f.lsl_x_by(mantissa, cut);
    let is_exact = f.compare_x(back, Cond::Eq, high);
    let is_small = f.compare_x_imm(low, Cond::BelowEq, 1);
    let last_two = f.and_x_imm(mantissa, Mask(BitRange { start: 0, len: 2 }));
    let is_even = f.compare_x_imm(last_two, Cond::Eq, 1);
    let is_middle = f.and_x(is_exact, is_small);
    let is_middle = f.and_x(is_middle, is_even);
    let mantissa = f.sub_x(mantissa, is_middle);
    let last = f.and_x_imm(mantissa, Mask(BitRange { start: 0, len: 1 }));
    let mantissa = f.add_x(mantissa, last);
    let mantissa = f.lsr_x(mantissa, 1);
    // The first bit of the mantissa isn't stored, so it adds 1 to the exponent, and 2 if it was rounded up to the next
    // power of two.
    let exponent = f.add_x(exponent, is_first);
    let exponent = f.sub_x(exponent, shift);
    let exponent = f.sub_x_imm(exponent, 1);
    let exponent = f.lsl_x(exponent, 52);
    f.add_x(exponent, mantissa)
}
