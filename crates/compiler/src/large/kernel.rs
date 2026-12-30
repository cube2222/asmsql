//! Kernels for [functions of large decimals](LargeFunction), one row after the other.
//!
//! Nearly all numbers have 12 bytes. For these, there's a single way through the code, without any branch that depends on the numbers. Everything else is in blocks of its own,
//! which come back to the same calculation:
//!
//! ```text
//! load 12 bytes → calculate with 128 bits → store 12 bytes
//!      ↘ 17 bytes, or none ↗             ↘ 17 bytes, or none, if it's too large
//! ```

use super::{LARGEST, LONGEST, LargeFunction, LargeKind, PIECES};
use crate::{
    Arithmetic, Bytes, MAX_DECIMAL_BYTES, SHORT_TEXT, TextWork, Type,
    generate::TextWriter,
    plan::power_of_ten,
    text::address,
};
use backend::{BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::mem::offset_of;

/// A number with 128 bits. The high ones have the sign.
#[derive(Clone, Copy)]
pub(super) struct Wide<V = Val<X>> {
    pub high: V,
    pub low: V,
}

/// The highest bit.
const TOP: u64 = 1 << 63;

/// The high half of the numbers with 12 bytes goes from the negative one of this up to it.
const SHORT_LIMIT: u64 = (super::SIGN - super::OF_BYTE >> 64) as u64;

impl LargeFunction {
    /// See [`RowFn`](crate::RowFn). `None` if there's only plain Rust for it so far.
    pub fn kernel(self) -> Option<Function> {
        match self.kind {
            LargeKind::Text { scale: 19.. } => return None,
            LargeKind::Calculated { op, .. } if !matches!(op, Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply) => return None,
            _ => {}
        }
        let mut builder = Builder::new();
        let f = &mut builder;
        let (values, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
        let strings = f.ldr_p(work, offset_of!(TextWork, strings));
        let strings = f.variable(strings);
        let [done, others, calculate] = [(); 3].map(|()| f.label());
        f.branch_zero(left, done);
        let next = f.place_here();
        let numbers = if let LargeKind::OfFloat { scale, .. } = self.kind { vec![of_float(f, values, scale, others)] } else { self.load(f, values, others) };
        f.place(calculate);
        let to = Results::new(f);
        let mut long = None;
        match (self.kind, self.ty()) {
            (_, Type::LargeDecimal { .. }) => {
                let (number, fails) = self.calculate(f, &numbers);
                long = Some(to.store(f, number, fails, out));
            }
            (LargeKind::Text { scale }, _) => {
                let text = print(f, numbers[0], scale, strings);
                to.set(f, text);
                f.place(to.stored);
                f.stp_x(to.halves[0], to.halves[1], out, 0);
            }
            _ => {
                let number = self.number(f, numbers[0].fixed());
                f.set(to.halves[0], number);
                f.place(to.stored);
                f.str_x(to.halves[0], out, 0);
            }
        }
        for (pointer, by) in [(values, (2 * self.large + self.small) as usize * size_of::<u64>()), (out, self.ty().stored().width())] {
            let after = f.add_p_imm(pointer, by);
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, next);
        f.place(done);
        let ok = f.mov_x_imm(0);
        f.ret(ok);

        f.set_rare(true);
        f.place(others);
        if let LargeKind::OfFloat { scale, .. } = self.kind { of_large_float(f, values, scale, &numbers[0], to.nothing) } else { self.load_others(f, values, &numbers, to.nothing) }
        f.jump(calculate);
        if let Some(long) = long {
            to.store_long(f, long, strings);
        }
        to.store_nothing(f);
        Some(builder.finish())
    }

    /// The values of a row, if all large ones have 12 bytes. Otherwise, this goes to `others`, but those with 64 bits are there already.
    fn load(self, f: &mut Builder, values: Var<P>, others: Label) -> Vec<Wide<Var<X>>> {
        let mut are_others = vec![];
        let mut numbers: Vec<Wide> = (0..self.large as usize).map(|text| {
            let (first, rest) = f.ldp_x(values, 16 * text);
            let len = length_of(f, first);
            let short = f.constant::<X>(SHORT_TEXT as u64);
            are_others.push(f.eor_x(len, short));
            of_short(f, first, rest)
        }).collect();
        numbers.extend((0..self.small as usize).map(|number| {
            let low = f.ldr_x(values, 8 * (2 * self.large as usize + number));
            Wide { high: f.asr_x(low, 63), low }
        }));
        let numbers = numbers.into_iter().map(|Wide { high, low }| Wide { high: f.variable(high), low: f.variable(low) }).collect();
        if let Some(are_others) = are_others.into_iter().reduce(|left, right| f.orr_x(left, right)) {
            f.branch_not_zero(are_others, others);
        }
        numbers
    }

    /// The same for large values with any length. An empty one stands for null, or for a result that isn't there.
    fn load_others(self, f: &mut Builder, values: Var<P>, numbers: &[Wide<Var<X>>], nothing: Label) {
        for (text, number) in numbers[..self.large as usize].iter().enumerate() {
            let (first, rest) = f.ldp_x(values, 16 * text);
            let rest = f.variable(rest);
            let len = length_of(f, first);
            f.branch_zero(len, nothing);
            let short = of_short(f, first, rest.fixed());
            f.set(number.high, short.high);
            f.set(number.low, short.low);
            let after = f.label();
            f.branch_x_imm(len, Cond::BelowEq, SHORT_TEXT, after);
            // The first byte only says that it's a long one.
            let at = address(f, rest);
            let at = f.add_p_imm(at, 1);
            let (high, low) = f.ldp_x(at, 0);
            let (high, low, sign) = (f.rev_x(high), f.rev_x(low), f.constant::<X>(TOP));
            let high = f.eor_x(high, sign);
            f.set(number.high, high);
            f.set(number.low, low);
            f.place(after);
        }
    }

    /// A result with 128 bits, and maybe something that isn't 0 if there's none. What needs more than 38 digits is found later.
    fn calculate(self, f: &mut Builder, numbers: &[Wide<Var<X>>]) -> (Wide, Option<Val<X>>) {
        let of = |number: usize| numbers[number].fixed();
        match self.kind {
            LargeKind::Same { .. } => (of(0), None),
            LargeKind::Abs { .. } => (size(f, of(0)), None),
            // Each side has at most 38 digits. If the sum needs more than 128 bits, what's left of it has more than 38 as well.
            LargeKind::Calculated { op: Arithmetic::Add, .. } => (add(f, of(0), of(1)), None),
            LargeKind::Calculated { op: Arithmetic::Subtract, is_swapped, .. } => {
                let (left, right) = if is_swapped { (of(1), of(0)) } else { (of(0), of(1)) };
                (subtract(f, left, right), None)
            }
            LargeKind::Calculated { .. } => multiply(f, of(0), of(1), self.small > 0),
            LargeKind::DividedBy { op, divisor, .. } => (divided(f, op, of(0), divisor), None),
            LargeKind::Rounded { divisor, .. } => {
                let (negative, all) = (f.asr_x(of(0).high, 63), size(f, of(0)));
                let half = Wide { high: f.constant::<X>(0), low: f.constant::<X>(divisor as u64 / 2) };
                let moved = add(f, all, half);
                let quotient = divided(f, Arithmetic::Divide, moved, divisor);
                (negate_if(f, quotient, negative), None)
            }
            LargeKind::OfFloat { digits: 38, .. } => (of(0), None),
            LargeKind::OfFloat { digits, .. } => {
                let (all, limit) = (size(f, of(0)), 10u128.pow(digits as u32));
                let (high, low) = (f.constant::<X>((limit >> 64) as u64), f.constant::<X>(limit as u64));
                let fits = f.is_below_xx(all.high, all.low, high, low);
                (of(0), Some(f.compare_x_imm(fits, Cond::Eq, 0)))
            }
            LargeKind::Pieces { .. } => put_together(f, [0, 1, 2, 3].map(|number| numbers[number].low.fixed())),
            LargeKind::Piece { .. } | LargeKind::Whole | LargeKind::Float { .. } | LargeKind::Text { .. } => unreachable!("it isn't a large decimal"),
        }
    }

    /// A result with 64 bits.
    fn number(self, f: &mut Builder, of: Wide) -> Val<X> {
        match self.kind {
            LargeKind::Piece { number } => {
                let half = if number < 2 { of.low } else { of.high };
                match number % 2 {
                    0 => f.and_x_imm(half, Mask(BitRange { start: 0, len: 32 })),
                    _ if number + 1 < PIECES => f.lsr_x(half, 32),
                    // The last one has the sign.
                    _ => f.asr_x(half, 32),
                }
            }
            LargeKind::Whole => of.low,
            LargeKind::Float { scale } => to_float(f, of, scale),
            _ => unreachable!("it's a text"),
        }
    }
}

/// Makes texts of the numbers of a file. That's a [`DecodeFn`](crate::DecodeFn), and `extra` is the memory for long ones, which needs room for all of them.
pub(crate) fn decoder(bytes: usize) -> Function {
    assert!((1..=MAX_DECIMAL_BYTES).contains(&bytes));
    let mut builder = Builder::new();
    let f = &mut builder;
    let (input, groups) = (f.parameter::<P>(), f.parameter::<X>());
    let (strings, out) = (f.parameter::<P>(), f.parameter::<P>());
    let left = f.lsl_x(groups, 3);
    let left = f.variable(left);
    let next = f.place_here();
    let first = f.ldur_x(input, 0);
    let first = f.rev_x(first);
    // Moves the number down, and fills up the rest with its sign.
    let unused = 8 * (MAX_DECIMAL_BYTES - bytes);
    let number = if bytes > 8 {
        let low = f.ldur_x(input, bytes - 8);
        Wide { high: if unused == 0 { first } else { f.asr_x(first, unused) }, low: f.rev_x(low) }
    } else {
        let low = if unused == 64 { first } else { f.asr_x(first, unused - 64) };
        Wide { high: f.asr_x(low, 63), low }
    };
    let to = Results::new(f);
    let long = to.store(f, number, None, out);
    for (pointer, by) in [(input, bytes), (out, size_of::<Bytes>())] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    let ok = f.mov_x_imm(0);
    f.ret(ok);

    f.set_rare(true);
    to.store_long(f, long, strings);
    to.store_nothing(f);
    builder.finish()
}

impl Wide<Var<X>> {
    fn fixed(self) -> Wide {
        Wide { high: self.high.fixed(), low: self.low.fixed() }
    }
}

// ---- The two ways to store them ----

/// The length of a text, given its first number.
fn length_of(f: &mut Builder, first: Val<X>) -> Val<X> {
    f.and_x_imm(first, Mask(BitRange { start: 0, len: 32 }))
}

/// From the two numbers of a text with 12 bytes.
fn of_short(f: &mut Builder, first: Val<X>, rest: Val<X>) -> Wide {
    let (bytes, sign) = (f.rev_x(first), f.constant::<X>(TOP));
    // The first four bytes are the lower half now, and the length is the higher one.
    let high = f.lsl_x(bytes, 32);
    let high = f.eor_x(high, sign);
    Wide { high: f.asr_x(high, 32), low: f.rev_x(rest) }
}

fn to_short(f: &mut Builder, Wide { high, low }: Wide) -> [Val<X>; 2] {
    // Adding this flips the sign and adds the length. The other bits of a negative number go away together with the carry.
    let more = f.constant::<X>((SHORT_TEXT as u64).swap_bytes() + (1 << 31));
    let first = f.add_x(high, more);
    [f.rev_x(first), f.rev_x(low)]
}

/// Where the result of a row comes from.
pub(super) struct Results {
    /// Of a text, or only the first one for a number.
    halves: [Var<X>; 2],
    /// The number of a text.
    number: Wide<Var<X>>,
    pub stored: Label,
    /// A rare block for rows without a result.
    pub nothing: Label,
}

impl Results {
    pub fn new(f: &mut Builder) -> Self {
        let [high, low] = [(); 2].map(|()| f.uninitialized());
        Results { halves: [(); 2].map(|()| f.uninitialized()), number: Wide { high, low }, stored: f.label(), nothing: f.label() }
    }

    /// Writes a number as a text. If `fails` isn't 0, there is none. Returns the start of a rare block for long ones.
    pub fn store(&self, f: &mut Builder, number: Wide, fails: Option<Val<X>>, out: Var<P>) -> Label {
        f.set(self.number.high, number.high);
        f.set(self.number.low, number.low);
        if let Some(fails) = fails {
            f.branch_not_zero(fails, self.nothing);
        }
        let long = f.label();
        let (limit, all) = (f.constant::<X>(SHORT_LIMIT), f.constant::<X>(2 * SHORT_LIMIT));
        let distance = f.add_x(self.number.high, limit);
        f.branch_x(distance, Cond::AboveEq, all, long);
        let text = to_short(f, self.number.fixed());
        self.set(f, text);
        f.place(self.stored);
        f.stp_x(self.halves[0], self.halves[1], out, 0);
        long
    }

    fn set(&self, f: &mut Builder, text: [Val<X>; 2]) {
        self.halves.iter().zip(text).for_each(|(half, value)| f.set(*half, value));
    }

    fn store_long(&self, f: &mut Builder, long: Label, strings: Var<P>) {
        f.place(long);
        self.set_long(f, strings);
        f.jump(self.stored);
    }

    pub fn set_long(&self, f: &mut Builder, strings: Var<P>) {
        let text = to_long(f, self.number, strings, self.nothing);
        self.set(f, text);
    }

    fn store_nothing(&self, f: &mut Builder) {
        f.place(self.nothing);
        let zero = f.constant::<X>(0);
        self.set(f, [zero; 2]);
        f.jump(self.stored);
    }
}

/// Goes to `nothing` if it has more than 38 digits.
fn to_long(f: &mut Builder, number: Wide<Var<X>>, strings: Var<P>, nothing: Label) -> [Val<X>; 2] {
    let all = size(f, number.fixed());
    let (high, low) = (f.constant::<X>((LARGEST >> 64) as u64), f.constant::<X>(LARGEST as u64));
    let is_too_large = f.is_below_xx(high, low, all.high, all.low);
    f.branch_not_zero(is_too_large, nothing);
    let (sign, ones) = (f.constant::<X>(TOP), f.constant::<X>(0xff));
    let negative = f.asr_x(number.high, 63);
    let mark = f.bic_x(ones, negative);
    f.strb(mark, strings, 0);
    let high = f.eor_x(number.high, sign);
    let (high, low) = (f.rev_x(high), f.rev_x(number.low));
    let at = f.add_p_imm(strings, 1);
    f.stp_x(high, low, at, 0);
    let start = f.ldr_x(strings, 0);
    let len = f.constant::<X>(LONGEST as u64);
    let nowhere = f.constant::<P>(0);
    let text = [f.add_x_lsl(len, start, 32), f.distance(strings, nowhere)];
    let after = f.add_p_imm(strings, LONGEST);
    f.set(strings, after);
    text
}

// ---- Calculating ----

pub(super) fn add(f: &mut Builder, left: Wide, right: Wide) -> Wide {
    let (low, carry) = f.add_x_carry(left.low, right.low);
    let high = f.add_x(left.high, right.high);
    Wide { high: f.add_x(high, carry), low }
}

fn subtract(f: &mut Builder, left: Wide, right: Wide) -> Wide {
    let (low, borrow) = f.sub_x_borrow(left.low, right.low);
    let high = f.sub_x(left.high, right.high);
    Wide { high: f.sub_x(high, borrow), low }
}

/// The opposite number if `negative` is -1, and the same if it's 0.
pub(super) fn negate_if(f: &mut Builder, number: Wide, negative: Val<X>) -> Wide {
    let flipped = Wide { high: f.eor_x(number.high, negative), low: f.eor_x(number.low, negative) };
    subtract(f, flipped, Wide { high: negative, low: negative })
}

/// Without its sign.
fn size(f: &mut Builder, number: Wide) -> Wide {
    let negative = f.asr_x(number.high, 63);
    negate_if(f, number, negative)
}

/// If the right one is small, it has at most 64 bits without its sign.
fn multiply(f: &mut Builder, left: Wide, right: Wide, is_small: bool) -> (Wide, Option<Val<X>>) {
    let sign = f.eor_x(left.high, right.high);
    let negative = f.asr_x(sign, 63);
    let [left, right] = [left, right].map(|side| size(f, side));
    let zero = f.constant::<X>(0);
    // If both have more than 64 bits, it's too large. Otherwise, the one with more of them comes first.
    let (left, right, mut fails) = if is_small { (left, right.low, None) } else {
        let mut select = |yes: Val<X>, no: Val<X>| f.select_x(right.high, Cond::Eq, zero, yes, no);
        let (first, second) = (Wide { high: select(left.high, right.high), low: select(left.low, right.low) }, select(right.low, left.low));
        let other = select(zero, left.high);
        (first, second, Some(other))
    };
    let (low, middle) = (f.mul_x(left.low, right), f.umulh_x(left.low, right));
    let (more, beyond) = (f.mul_x(left.high, right), f.umulh_x(left.high, right));
    let (high, carry) = f.add_x_carry(middle, more);
    // The highest bit is the sign.
    let last = f.lsr_x(high, 63);
    for other in [beyond, carry, last] {
        fails = Some(fails.map_or(other, |fails| f.orr_x(fails, other)));
    }
    (negate_if(f, Wide { high, low }, negative), fails)
}

/// The sum of all pieces, each of which can have up to 64 bits by now.
fn put_together(f: &mut Builder, pieces: [Val<X>; PIECES as usize]) -> (Wide, Option<Val<X>>) {
    let moved = |f: &mut Builder, number: Val<X>| Wide { high: f.asr_x(number, 32), low: f.lsl_x(number, 32) };
    let same = |f: &mut Builder, number: Val<X>| Wide { high: f.asr_x(number, 63), low: number };
    let (first, second) = (same(f, pieces[0]), moved(f, pieces[1]));
    let lower = add(f, first, second);
    let (third, last) = (same(f, pieces[2]), moved(f, pieces[3]));
    let higher = add(f, third, last);
    let carried = same(f, lower.high);
    // What comes after the first 64 bits, which has to fit in another 64.
    let higher = add(f, higher, carried);
    let sign = f.asr_x(higher.low, 63);
    (Wide { high: higher.low, low: lower.low }, Some(f.eor_x(higher.high, sign)))
}

// ---- Dividing by constants ----

/// What it takes to divide by a constant without a slow instruction. From "Improved division by invariant integers" by Möller and Granlund.
struct Divisor {
    /// Moved to the left until the highest bit is a 1, and how far that is.
    number: u64,
    shift: u32,
    /// `2^128 / number`, without its first bit.
    inverse: u64,
}

impl Divisor {
    fn new(divisor: u64) -> Divisor {
        let shift = divisor.leading_zeros();
        let number = divisor << shift;
        Divisor { number, shift, inverse: (u128::MAX / number as u128) as u64 }
    }

    /// The quotient and the rest of a number with 128 bits, whose high ones are less than the divisor.
    fn divide(&self, f: &mut Builder, number: Wide) -> [Val<X>; 2] {
        let (divisor, inverse) = (f.constant::<X>(self.number), f.constant::<X>(self.inverse));
        let product = Wide { high: f.umulh_x(number.high, inverse), low: f.mul_x(number.high, inverse) };
        let guess = add(f, product, number);
        let quotient = f.add_x_imm(guess.high, 1);
        let rest = f.msub_x(quotient, divisor, number.low);
        // It can be too large by 1, and very rarely too small by 1.
        let is_above = f.compare_x(rest, Cond::Above, guess.low);
        let more = f.add_x(rest, divisor);
        let rest = f.select_x(rest, Cond::Above, guess.low, more, rest);
        let quotient = f.sub_x(quotient, is_above);
        let is_missing = f.compare_x(rest, Cond::AboveEq, divisor);
        let less = f.sub_x(rest, divisor);
        [f.add_x(quotient, is_missing), f.select_x(rest, Cond::AboveEq, divisor, less, rest)]
    }
}

/// The quotient and the rest of a number that isn't negative.
fn divided_by(f: &mut Builder, all: Wide, divisor: u64) -> (Wide, Val<X>) {
    let by = Divisor::new(divisor);
    // In three parts, because it's moved as far as the divisor.
    let zero = f.constant::<X>(0);
    let [first, second, third] = if by.shift == 0 { [zero, all.high, all.low] } else {
        let (shift, other) = (by.shift as usize, 64 - by.shift as usize);
        let (high, low) = (f.lsl_x(all.high, shift), f.lsl_x(all.low, shift));
        [f.lsr_x(all.high, other), f.add_x_lsr(high, all.low, other), low]
    };
    let [high, rest] = by.divide(f, Wide { high: first, low: second });
    let [low, rest] = by.divide(f, Wide { high: rest, low: third });
    (Wide { high, low }, f.lsr_x(rest, by.shift as usize))
}

/// The quotient or the rest, in one of the ways that SQL and floor division have.
fn divided(f: &mut Builder, op: Arithmetic, number: Wide, divisor: i64) -> Wide {
    let negative = f.asr_x(number.high, 63);
    let all = size(f, number);
    let (quotient, rest) = divided_by(f, all, divisor.unsigned_abs());
    let zero = f.constant::<X>(0);
    let rest = Wide { high: zero, low: rest };
    let sign = |f: &mut Builder| if divisor < 0 { let ones = f.constant::<X>(u64::MAX); f.eor_x(negative, ones) } else { negative };
    match op {
        Arithmetic::Divide => {
            let sign = sign(f);
            negate_if(f, quotient, sign)
        }
        Arithmetic::Remainder => negate_if(f, rest, negative),
        // For a negative number with a rest, it's one more, and what's missing to the divisor.
        Arithmetic::Floor => {
            let has_rest = f.compare_x(rest.low, Cond::Ne, zero);
            let more = f.and_x(has_rest, negative);
            let quotient = add(f, quotient, Wide { high: zero, low: more });
            let sign = sign(f);
            negate_if(f, quotient, sign)
        }
        Arithmetic::Modulo => {
            let size = f.constant::<X>(divisor.unsigned_abs());
            let missing = f.sub_x(size, rest.low);
            let missing = f.select_x(rest.low, Cond::Eq, zero, zero, missing);
            Wide { high: zero, low: f.select_x(negative, Cond::Eq, zero, rest.low, missing) }
        }
        _ => unreachable!("it divides"),
    }
}

// ---- Texts ----

/// The two numbers of the text that stands for it, with up to 18 digits after the point.
fn print(f: &mut Builder, number: Wide<Var<X>>, scale: u8, strings: Var<P>) -> [Val<X>; 2] {
    let all = size(f, number.fixed());
    let (mut whole, mut fraction) = (all, None);
    if scale > 0 {
        let (quotient, rest) = divided_by(f, all, 10u64.pow(scale as u32));
        (whole, fraction) = (quotient, Some(f.variable(rest)));
    }
    let whole = Wide { high: f.variable(whole.high), low: f.variable(whole.low) };
    let negative = f.lsr_x(number.high, 63);
    let mut writer = TextWriter::new(f, strings);
    writer.minus(negative);

    let [usual, two, last, after] = [(); 4].map(|()| writer.f.label());
    let f = &mut *writer.f;
    let first_bit = f.lsr_x(whole.low, 63);
    let is_wide = f.orr_x(whole.high, first_bit);
    f.branch_zero(is_wide, usual);
    // Hardly any has this many digits before the point: up to 38, of which the last ones are written in two parts with 18 each.
    const PART: u64 = 10u64.pow(18);
    let (rest, last_part) = divided_by(f, whole.fixed(), PART);
    let (first_part, middle_part) = divided_by(f, rest, PART);
    let [first_part, middle_part, last_part] = [first_part.low, middle_part, last_part].map(|part| f.variable(part));
    f.branch_zero(first_part, two);
    writer.whole(first_part.fixed(), 100);
    writer.eighteen(middle_part.fixed());
    writer.f.jump(last);
    writer.f.place(two);
    writer.whole(middle_part.fixed(), PART);
    writer.f.place(last);
    writer.eighteen(last_part.fixed());
    writer.f.jump(after);

    writer.f.place(usual);
    writer.whole(whole.low.fixed(), i64::MAX as u64);
    writer.f.place(after);
    if let Some(fraction) = fraction {
        writer.fraction(fraction.fixed(), scale as usize);
    }
    writer.finish(None)
}

// ---- Floats ----

/// The bits of a float, once its point has moved by this many digits, and it's a whole number.
fn rounded_float(f: &mut Builder, values: Var<P>, scale: u8) -> Val<X> {
    let bits = f.ldr_x(values, 0);
    let float = f.fmov_d_x(bits);
    let one = f.constant::<backend::D>(power_of_ten(scale).to_bits());
    let float = if scale == 0 { float } else { f.fmul_d(float, one) };
    let rounded = f.frinta_2d(float.cast());
    f.fmov_x_d(rounded.cast())
}

/// What a float has for numbers from 1 on that are less than 2.
const NO_EXPONENT: usize = 1023;

fn exponent(f: &mut Builder, bits: Val<X>) -> Val<X> {
    let without_sign = f.lsl_x(bits, 1);
    f.lsr_x(without_sign, 53)
}

/// The closest number if it has 64 bits. Otherwise, this goes to `others`.
fn of_float(f: &mut Builder, values: Var<P>, scale: u8, others: Label) -> Wide<Var<X>> {
    let bits = rounded_float(f, values, scale);
    let float = f.fmov_d_x(bits);
    let low = f.fcvtzs_2d(float.cast());
    let low = f.fmov_x_d(low.cast());
    let high = f.asr_x(low, 63);
    let number = Wide { high: f.variable(high), low: f.variable(low) };
    let exponent = exponent(f, bits);
    f.branch_x_imm(exponent, Cond::AboveEq, NO_EXPONENT + 63, others);
    number
}

/// The same if it has more, which is always exact.
fn of_large_float(f: &mut Builder, values: Var<P>, scale: u8, number: &Wide<Var<X>>, nothing: Label) {
    let bits = rounded_float(f, values, scale);
    let exponent = exponent(f, bits);
    f.branch_x_imm(exponent, Cond::AboveEq, NO_EXPONENT + 127, nothing);
    let (hidden, zero, all) = (f.constant::<X>(1 << 52), f.constant::<X>(0), f.constant::<X>(64));
    let mantissa = f.and_x_imm(bits, Mask(BitRange { start: 0, len: 52 }));
    let mantissa = f.orr_x(mantissa, hidden);
    // It moves to the left by 11 to 74 bits. The CPU leaves out 64 of these on its own.
    let by = f.sub_x_imm(exponent, NO_EXPONENT + 52);
    let moved = f.lsl_x_by(mantissa, by);
    let rest = f.sub_x(all, by);
    let carried = f.lsr_x_by(mantissa, rest);
    let low = f.select_x(by, Cond::Below, all, moved, zero);
    let high = f.select_x(by, Cond::Below, all, carried, moved);
    let negative = f.asr_x(bits, 63);
    let result = negate_if(f, Wide { high, low }, negative);
    f.set(number.high, result.high);
    f.set(number.low, result.low);
}

/// The closest float, whose bits are the result. This divides exactly, until there are at least 61 bits of the result, and only rounds these. A last bit that's set if anything is
/// left makes sure that they are on the right side of the middle between two floats.
fn to_float(f: &mut Builder, number: Wide, scale: u8) -> Val<X> {
    let (zero, one) = (f.constant::<X>(0), f.constant::<X>(1));
    let sign = f.constant::<X>(TOP);
    let sign = f.and_x(number.high, sign);
    let all = size(f, number);
    let either = f.orr_x(all.high, all.low);
    // Moves it to the left until the highest bit is a 1.
    let is_low = f.compare_x(all.high, Cond::Eq, zero);
    let high = f.select_x(all.high, Cond::Eq, zero, all.low, all.high);
    let low = f.select_x(all.high, Cond::Eq, zero, zero, all.low);
    let zeros = f.leading_zeros_x(high);
    let high = f.lsl_x_by(high, zeros);
    let sixty_three = f.constant::<X>(63);
    let others = f.sub_x(sixty_three, zeros);
    let carried = f.lsr_x(low, 1);
    let carried = f.lsr_x_by(carried, others);
    let (high, low) = (f.orr_x(high, carried), f.lsl_x_by(low, zeros));

    // What the first 64 bits of the result have to be multiplied with, as a power of two.
    let (mut result, mut exponent, mut rest) = (high, 64, low);
    // A power of ten with up to 19 zeros has 64 bits.
    const MOST: u32 = 19;
    let halved = |f: &mut Builder, number: Wide| {
        let (high, low) = (f.lsr_x(number.high, 1), f.lsr_x(number.low, 1));
        let moved = f.lsl_x(number.high, 63);
        (Wide { high, low: f.orr_x(low, moved) }, f.and_x(number.low, one))
    };
    if scale > 0 {
        let first = Divisor::new(10u64.pow((scale as u32).min(MOST)));
        // Then its high half is less than the divisor.
        let (half, last) = halved(f, Wide { high, low });
        [result, rest] = first.divide(f, half);
        exponent = 1 + first.shift as i64;
        let more = (scale as u32).saturating_sub(MOST);
        if more > 0 {
            let second = Divisor::new(10u64.pow(more));
            let [low, left] = first.divide(f, Wide { high: rest, low: zero });
            let (half, last) = halved(f, Wide { high: result, low });
            let left = f.orr_x(left, last);
            [result, rest] = second.divide(f, half);
            rest = f.orr_x(rest, left);
            exponent += 1 - 64 + second.shift as i64;
        }
        rest = f.orr_x(rest, last);
    }
    let is_inexact = f.compare_x(rest, Cond::Ne, zero);
    let result = f.orr_x(result, is_inexact);
    let float = f.ucvtf_d(result);
    // 2^(exponent - zeros), and another 64 less if the high half was empty.
    let bias = f.constant::<X>((1023 + exponent) as u64);
    let power = f.sub_x(bias, zeros);
    let moved = f.lsl_x(is_low, 6);
    let power = f.sub_x(power, moved);
    let power = f.lsl_x(power, 52);
    let power = f.fmov_d_x(power);
    let float = f.fmul_d(float, power);
    let bits = f.fmov_x_d(float);
    let bits = f.select_x(either, Cond::Eq, zero, zero, bits);
    f.orr_x(bits, sign)
}
