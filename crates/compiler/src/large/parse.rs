//! Reads large decimals from texts. As for [other numbers](crate::lines), 16 digits are converted at once:
//!
//! ```text
//! "-1234567890123456789.25"  →  1234567890123456, 78925  →  1234567890123456 * 10^5 + 78925, without its point
//! ```

use super::{LARGEST, kernel::add, to_text};
use crate::{
    Bytes, TextWork,
    lines::{OfValues, Source, no_digits, nibbles, numbers::{self, MOST_DIGITS, POWERS, combine_all, load, moved_to_end, skip_sign, without_point}, parse::wide_number},
    text::parse::InTexts,
};
use backend::{B16, Builder, Cond, Function, P, Val, Var, X};
use kernels::generate::large::{Results, Wide, negate_if};
use std::{mem::offset_of, ops::Range};

/// The first number with more digits than this.
static LIMITS: [u128; 39] = {
    let mut limits = [1; 39];
    let mut digits = 1;
    while digits < limits.len() {
        limits[digits] = limits[digits - 1] * 10;
        digits += 1;
    }
    limits
};

/// How many times 16 characters a text can have after its sign. Longer ones are left to plain Rust.
const MOST_PARTS: usize = 3;

pub fn memory() -> Vec<Range<usize>> {
    let limits = LIMITS.as_ptr_range();
    [numbers::memory(), vec![limits.start as usize..limits.end as usize]].concat()
}

/// The closest decimal to a text, or the one further away from 0 in the middle of two. `None` if it isn't a number, or if it has more digits.
pub fn parsed(text: &[u8], digits: u8, scale: u8) -> Option<i128> {
    wide_number(text.trim_ascii(), scale, false, LARGEST).filter(|number| number.unsigned_abs() < LIMITS[digits as usize])
}

/// What the kernel leaves out.
///
/// # Safety
/// The memory needs room for a number of each text.
pub unsafe fn parse_unusual(texts: &[Bytes], digits: u8, scale: u8, results: *mut Bytes, work: &mut TextWork) {
    for (number, text) in texts.iter().enumerate() {
        unsafe {
            let result = parsed(text.bytes(), digits, scale).map_or(Bytes::default(), |number| to_text(number, &mut work.strings));
            results.add(number).write_unaligned(result);
        }
    }
}

/// The digits of a text.
struct Digits {
    number: Wide<Var<X>>,
    /// How many of them come after the point.
    after_point: Var<X>,
    /// Something other than 0 if it's not a number.
    wrong: Var<X>,
}

/// See [`TextFn`](crate::TextFn). Stops at the first text that isn't written in the usual way, or that has no result.
pub fn kernel(digits: u8, scale: u8) -> Function {
    let (mut texts, at) = InTexts::new();
    texts.empty = [0; 2];
    let (end, out, work, unusual) = (texts.end(), texts.out(), texts.work(), texts.unusual());
    let f = texts.f();
    let (at, negative) = skip_sign(f, at);
    let len = f.distance(end, at.fixed());
    let len = f.variable(len);
    let [two, three, has_digits, too_long] = [(); 4].map(|()| f.label());
    let [high, low, after_point, wrong] = [(); 4].map(|()| f.uninitialized::<X>());
    let read = Digits { number: Wide { high, low }, after_point, wrong };
    // Without anything after the sign, this is as if there were too many.
    let before_last = f.sub_x_imm(len, 1);
    f.branch_x_imm(before_last, Cond::AboveEq, 16 * MOST_PARTS, unusual);
    f.branch_x_imm(len, Cond::Above, 32, three);
    f.branch_x_imm(len, Cond::Above, 16, two);
    read_parts(f, 1, at, len, &read);

    f.place(has_digits);
    f.branch_not_zero(wrong, unusual);
    let wanted = f.constant::<X>(scale as u64);
    f.branch_x(after_point, Cond::Above, wanted, too_long);
    // The missing digits after the point are zeros. It's clear before whether it fits then.
    let missing = f.sub_x(wanted, after_point);
    f.branch_x_imm(missing, Cond::Above, MOST_DIGITS, unusual);
    let limits = f.constant::<P>(LIMITS[(digits - scale) as usize..].as_ptr() as u64);
    let twice = f.lsl_x(after_point, 1);
    let limit = f.add_p_scaled(limits, twice, 3);
    let (limit_low, limit_high) = f.ldp_x(limit, 0);
    let fits = f.is_below_xx(high, low, limit_high, limit_low);
    f.branch_zero(fits, unusual);
    let powers = f.constant::<P>(POWERS.as_ptr() as u64);
    let factor = f.ldr_x_at(powers, missing);
    let number = multiplied(f, Wide { high: high.fixed(), low: low.fixed() }, factor);
    let zero = f.constant::<X>(0);
    let sign = f.sub_x(zero, negative);
    let number = negate_if(f, number, sign);
    let to = Results::new(f);
    let long = to.store(f, number, None, out);
    texts.advance();

    let f = texts.f();
    for (label, parts) in [(two, 2), (three, 3)] {
        f.place(label);
        read_parts(f, parts, at, len, &read);
        f.jump(has_digits);
    }

    // There are more digits after the point than the type has. If they fit in 64 bits together with all others, they're rounded here.
    f.place(too_long);
    let wanted = f.constant::<X>(scale as u64);
    let too_many = f.sub_x(after_point, wanted);
    let first_bits = f.lsr_x(low, 62);
    let is_large = f.orr_x(high, first_bits);
    f.branch_not_zero(is_large, unusual);
    f.branch_x_imm(too_many, Cond::Above, 18, unusual);
    let powers = f.constant::<P>(POWERS.as_ptr() as u64);
    let divisor = f.ldr_x_at(powers, too_many);
    let half = f.lsr_x(divisor, 1);
    let more = f.add_x(low, half);
    let rounded = f.sdiv_x(more, divisor);
    f.set(low, rounded);
    f.set(after_point, wanted);
    f.jump(has_digits);

    let was_rare = f.set_rare(true);
    f.place(long);
    let strings = f.ldr_p(work, offset_of!(TextWork, strings));
    let strings = f.variable(strings);
    to.set_long(f, strings);
    f.str_p(strings, work, offset_of!(TextWork, strings));
    f.jump(to.stored);
    f.place(to.nothing);
    f.jump(unusual);
    f.set_rare(was_rare);
    texts.into_function()
}

/// Reads up to this many times 16 characters, and at least one more than one time less.
fn read_parts(f: &mut Builder, parts: usize, at: Var<P>, len: Var<X>, to: &Digits) {
    // Where the point is, or the end if there's none.
    let points = f.constant::<B16>([b'.'.wrapping_sub(b'0'); 16]);
    let sixteen = f.constant::<X>(16);
    let mut point: Option<Val<X>> = None;
    let characters: Vec<Val<B16>> = (0..parts).map(|part| load(f, at.fixed(), 16 * part)).collect();
    for (part, characters) in characters.iter().enumerate().rev() {
        let is_point = f.cmeq_16b(*characters, points);
        let marks = nibbles(f, is_point);
        let zeros = f.trailing_zeros_x(marks);
        // That's 16 if it isn't among these.
        let place = f.lsr_x(zeros, 2);
        let here = f.add_x_imm(place, 16 * part);
        point = Some(point.map_or(here, |later| f.select_x(place, Cond::Ne, sixteen, here, later)));
    }
    let point = point.expect("there's at least one part");
    let has_point = f.compare_x(point, Cond::Below, len);
    let point = f.select_x(point, Cond::Below, len, point, len.fixed());
    let count = f.sub_x(len, has_point);

    let zero = f.constant::<X>(0);
    let mut number = Wide { high: zero, low: zero };
    let mut wrong = f.compare_x_imm(count, Cond::Eq, 0);
    for (part, characters) in characters.into_iter().enumerate() {
        let mut digits = without_point(f, characters, at, 16 * part, point);
        let mut factor = f.constant::<X>(POWERS[16]);
        if part + 1 == parts {
            let left = f.sub_x_imm(count, 16 * part);
            let left_nibbles = f.lsl_x(left, 2);
            digits = moved_to_end(f, digits, left_nibbles);
            let powers = f.constant::<P>(POWERS.as_ptr() as u64);
            factor = f.ldr_x_at(powers, left);
        }
        let others = no_digits(f, digits);
        wrong = f.orr_x(wrong, others);
        let low = combine_all(f, digits);
        let these = Wide { high: zero, low };
        number = if part == 0 { these } else {
            let before = multiplied(f, number, factor);
            add(f, before, these)
        };
    }
    if parts == MOST_PARTS {
        // Even more could need more than 128 bits.
        let is_too_long = f.compare_x_imm(count, Cond::Above, LIMITS.len() - 1);
        wrong = f.orr_x(wrong, is_too_long);
    }
    let after_point = f.sub_x(count, point);
    let after_point = f.select_x(has_point, Cond::Eq, zero, zero, after_point);
    for (variable, value) in [(to.number.high, number.high), (to.number.low, number.low), (to.after_point, after_point), (to.wrong, wrong)] {
        f.set(variable, value);
    }
}

/// Without a sign, and only if the result fits.
fn multiplied(f: &mut Builder, number: Wide, factor: Val<X>) -> Wide {
    let carried = f.umulh_x(number.low, factor);
    Wide { high: f.madd_x(number.high, factor, carried), low: f.mul_x(number.low, factor) }
}
