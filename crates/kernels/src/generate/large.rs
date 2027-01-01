//! Decimals that can need more than 64 bits.
//!
//! Only some of them do, so that's a [type](extension::Type::LargeDecimal) of its own. While something is calculated, they're a pair of numbers. Everywhere else, they're like a
//! text whose bytes are in the order of the numbers. So everything that knows texts can sort them, group by them, and pass them on:
//!
//! ```text
//! 12 bytes: the number with 96 bits, with the most significant byte first and the sign flipped. The first byte is never 0 or 255
//! 17 bytes: 0 for a negative number and 255 for the others, and then 128 bits in the same way
//! ```
//!
//! That's the same as a short text, so it doesn't need any other memory. Only numbers from about 3.9 * 10^28 on take the second way. There's a single way to write each
//! number, so two of them are equal if their bytes are.

use super::decode::MAX_DECIMAL_BYTES;
use backend::{BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use extension::{Bytes, LARGEST, SHORT_TEXT};

/// The sign of a number with 96 bits.
const SIGN: i128 = 1 << 95;

/// How many different numbers have the same first byte.
const OF_BYTE: i128 = 1 << 88;

/// How many bytes the largest ones have.
pub const LONGEST: usize = 17;

/// Whether 12 bytes are enough.
pub fn is_short(number: i128) -> bool {
    (OF_BYTE - SIGN..SIGN - OF_BYTE).contains(&number)
}

pub fn to_bytes(number: i128) -> Vec<u8> {
    if is_short(number) {
        return (number + SIGN).to_be_bytes()[4..].to_vec();
    }
    [&[if number < 0 { 0 } else { u8::MAX }][..], &(number as u128 ^ 1 << 127).to_be_bytes()].concat()
}

pub fn from_bytes(bytes: &[u8]) -> i128 {
    let number = bytes.iter().skip((bytes.len() > 12) as usize).fold(0, |number, byte| number << 8 | *byte as u128);
    if bytes.len() > 12 { (number ^ 1 << 127) as i128 } else { number as i128 - SIGN }
}

/// The same as a text. If it's a long one, that uses some of this memory. If it has more than 38 digits, the text is empty.
///
/// # Safety
/// There has to be room for [`LONGEST`] bytes.
pub unsafe fn to_text(number: i128, memory: &mut *mut u8) -> Bytes {
    if number.unsigned_abs() > LARGEST as u128 {
        return Bytes::default();
    }
    let bytes = to_bytes(number);
    if bytes.len() <= SHORT_TEXT {
        return Bytes::new(&bytes);
    }
    unsafe {
        let start = *memory;
        start.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        *memory = start.add(bytes.len());
        Bytes::new(std::slice::from_raw_parts(start, bytes.len()))
    }
}

/// A number with 128 bits. The high ones have the sign.
#[derive(Clone, Copy)]
pub struct Wide<V = Val<X>> {
    pub high: V,
    pub low: V,
}

/// The highest bit.
pub const TOP: u64 = 1 << 63;

/// The high half of the numbers with 12 bytes goes from the negative one of this up to it.
const SHORT_LIMIT: u64 = (SIGN - OF_BYTE >> 64) as u64;

/// Makes texts of the numbers of a file. That's a [`DecodeFn`](super::decode::DecodeFn), and `extra` is the memory for long ones, which needs room for all of them.
pub fn decoder(bytes: usize) -> Function {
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
    pub fn fixed(self) -> Wide {
        Wide { high: self.high.fixed(), low: self.low.fixed() }
    }
}

// ---- The two ways to store them ----

/// The length of a text, given its first number.
pub fn length_of(f: &mut Builder, first: Val<X>) -> Val<X> {
    f.and_x_imm(first, Mask(BitRange { start: 0, len: 32 }))
}

/// From the two numbers of a text with 12 bytes.
pub fn of_short(f: &mut Builder, first: Val<X>, rest: Val<X>) -> Wide {
    let (bytes, sign) = (f.rev_x(first), f.constant::<X>(TOP));
    // The first four bytes are the lower half now, and the length is the higher one.
    let high = f.lsl_x(bytes, 32);
    let high = f.eor_x(high, sign);
    Wide { high: f.asr_x(high, 32), low: f.rev_x(rest) }
}

pub fn to_short(f: &mut Builder, Wide { high, low }: Wide) -> [Val<X>; 2] {
    // Adding this flips the sign and adds the length. The other bits of a negative number go away together with the carry.
    let more = f.constant::<X>((SHORT_TEXT as u64).swap_bytes() + (1 << 31));
    let first = f.add_x(high, more);
    [f.rev_x(first), f.rev_x(low)]
}

/// Where the result of a row comes from.
pub struct Results {
    /// Of a text, or only the first one for a number.
    pub halves: [Var<X>; 2],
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

    pub fn set(&self, f: &mut Builder, text: [Val<X>; 2]) {
        self.halves.iter().zip(text).for_each(|(half, value)| f.set(*half, value));
    }

    pub fn store_long(&self, f: &mut Builder, long: Label, strings: Var<P>) {
        f.place(long);
        self.set_long(f, strings);
        f.jump(self.stored);
    }

    pub fn set_long(&self, f: &mut Builder, strings: Var<P>) {
        let text = to_long(f, self.number, strings, self.nothing);
        self.set(f, text);
    }

    pub fn store_nothing(&self, f: &mut Builder) {
        f.place(self.nothing);
        let zero = f.constant::<X>(0);
        self.set(f, [zero; 2]);
        f.jump(self.stored);
    }
}

/// Goes to `nothing` if it has more than 38 digits.
pub fn to_long(f: &mut Builder, number: Wide<Var<X>>, strings: Var<P>, nothing: Label) -> [Val<X>; 2] {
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

pub fn subtract(f: &mut Builder, left: Wide, right: Wide) -> Wide {
    let (low, borrow) = f.sub_x_borrow(left.low, right.low);
    let high = f.sub_x(left.high, right.high);
    Wide { high: f.sub_x(high, borrow), low }
}

/// The opposite number if `negative` is -1, and the same if it's 0.
pub fn negate_if(f: &mut Builder, number: Wide, negative: Val<X>) -> Wide {
    let flipped = Wide { high: f.eor_x(number.high, negative), low: f.eor_x(number.low, negative) };
    subtract(f, flipped, Wide { high: negative, low: negative })
}

/// Without its sign.
pub fn size(f: &mut Builder, number: Wide) -> Wide {
    let negative = f.asr_x(number.high, 63);
    negate_if(f, number, negative)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_have_the_order_of_the_numbers() {
        let largest = 10i128.pow(38) - 1;
        let near = |number: i128| (-3..=3).map(move |more| number + more);
        let ends = [0, 1 << 31, 1 << 32, 1 << 63, 1 << 64, 1 << 88, SIGN - OF_BYTE, SIGN, 1 << 96, 1 << 120, largest - 3];
        let mut numbers: Vec<i128> = ends.into_iter().flat_map(|end| [end, -end]).flat_map(near).collect();
        numbers.sort();
        numbers.dedup();
        let bytes: Vec<Vec<u8>> = numbers.iter().map(|number| to_bytes(*number)).collect();
        assert!(bytes.is_sorted_by(|a, b| a < b));
        for (number, bytes) in numbers.iter().zip(&bytes) {
            assert_eq!(from_bytes(bytes), *number);
            assert_eq!(bytes.len(), if is_short(*number) { 12 } else { LONGEST }, "{number}");
        }
    }
}
