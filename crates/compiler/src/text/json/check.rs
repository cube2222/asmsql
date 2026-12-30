//! Generates the kernel that checks whether texts are valid JSON.
//!
//! It goes from one value to the next, and remembers a bit for each bracket that's open. Strings are checked 16 bytes at a time. Anything
//! that isn't valid goes to the simple version, which also has to explain what's wrong, and so do texts with very deep values.

use crate::{
    Bytes,
    text::{TextVars, length},
};
use backend::{B16, BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::array::from_fn;

/// How many brackets can be open. Each of them has a bit.
const DEEPEST: usize = 64;

/// See [`TextFn`](super::super::TextFn). Each result is two numbers, of which the second one is 0 if the text is valid. Stops at the first
/// text that isn't.
pub fn kernel() -> Function {
    let mut f = Builder::new();
    let (input, left, out, _) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let [invalid, valid] = from_fn(|_| f.label());
    f.branch_zero(left, invalid);
    let next = f.place_here();
    let (first, rest) = f.ldp_x(input, 0);
    let (first, rest) = (f.variable(first), f.variable(rest));
    let start = TextVars { first, rest, place: input }.start(&mut f);
    let len = length(&mut f, first);
    let end = f.add_p(start, len);
    let (at, end, zero) = (f.variable(start), f.variable(end), f.mov_x_imm(0));
    let (depth, objects, ends) = (f.variable(zero), f.variable(zero), f.uninitialized());
    let mut code = Code { f, at, end, depth, objects, ends, invalid };
    code.values(valid);

    let mut f = code.f;
    f.place(valid);
    let zero = f.constant::<X>(0);
    f.stp_x(zero, zero, out, 0);
    for pointer in [input, out] {
        let after = f.add_p_imm(pointer, size_of::<Bytes>());
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(invalid);
    let result = f.get(left);
    f.ret(result);
    f.finish()
}

struct Code {
    f: Builder,
    at: Var<P>,
    end: Var<P>,
    /// How many brackets are open.
    depth: Var<X>,
    /// A bit for each of them, starting with the last one: whether it's an object.
    objects: Var<X>,
    /// Where something is in the current 16 bytes of a string.
    ends: Var<X>,
    invalid: Label,
}

impl Code {
    /// Goes through all values, and then to `valid`.
    fn values(&mut self, valid: Label) {
        let [value, key, after_value, string, number, word, closing, last] = from_fn(|_| self.f.label());
        self.f.place(value);
        self.skip_spaces();
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b'"' as usize, string);
        let bit = f.constant::<X>((b'[' ^ b'{') as u64);
        let folded = f.orr_x(byte, bit);
        f.branch_x_imm(folded, Cond::Ne, b'{' as usize, number);

        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        f.branch_x_imm(self.depth, Cond::Eq, DEEPEST, self.invalid);
        let deeper = f.add_x_imm(self.depth, 1);
        f.set(self.depth, deeper);
        let is_object = f.compare_x_imm(byte, Cond::Eq, b'{' as usize);
        let objects = f.add_x_lsl(is_object, self.objects, 1);
        f.set(self.objects, objects);
        self.skip_spaces();
        let f = &mut self.f;
        // If nothing is in there, this has to be the bracket of the same kind.
        let byte = f.ldrb(self.at, 0);
        let bit = f.constant::<X>((b'[' ^ b'{') as u64);
        let folded = f.orr_x(byte, bit);
        f.branch_x_imm(folded, Cond::Eq, b'}' as usize, closing);
        let is_object = f.and_x_imm(self.objects, Mask(BitRange { start: 0, len: 1 }));
        f.branch_zero(is_object, value);

        f.place(key);
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, b'"' as usize, self.invalid);
        self.string();
        self.skip_spaces();
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, b':' as usize, self.invalid);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        f.jump(value);

        f.place(string);
        self.string();
        let f = &mut self.f;
        f.jump(after_value);
        f.place(number);
        self.number(word);
        let f = &mut self.f;
        f.jump(after_value);
        f.place(word);
        self.word();

        let f = &mut self.f;
        f.place(after_value);
        f.branch_zero(self.depth, last);
        self.skip_spaces();
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, b',' as usize, closing);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        let is_object = f.and_x_imm(self.objects, Mask(BitRange { start: 0, len: 1 }));
        f.branch_zero(is_object, value);
        self.skip_spaces();
        let f = &mut self.f;
        f.jump(key);

        f.place(closing);
        let byte = f.ldrb(self.at, 0);
        let is_object = f.and_x_imm(self.objects, Mask(BitRange { start: 0, len: 1 }));
        // That's the only difference between the two.
        let array = f.constant::<X>(b']' as u64);
        let wanted = f.add_x_lsl(array, is_object, (b'}' - b']').trailing_zeros() as usize);
        f.branch_x(byte, Cond::Ne, wanted, self.invalid);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        let objects = f.lsr_x(self.objects, 1);
        f.set(self.objects, objects);
        let fewer = f.sub_x_imm(self.depth, 1);
        f.set(self.depth, fewer);
        f.jump(after_value);

        // There can only be spaces after the value.
        f.place(last);
        let left = f.distance(self.end, self.at);
        f.branch_zero(left, valid);
        let next = f.place_here();
        let byte = f.ldrb(self.at, 0);
        branch_unless_space(f, byte, self.invalid);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        let left = f.distance(self.end, after);
        f.branch_not_zero(left, next);
    }

    /// Goes to the next byte that isn't a space. If there's none, the text isn't valid.
    fn skip_spaces(&mut self) {
        let f = &mut self.f;
        let visible = f.label();
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Above, b' ' as usize, visible);
        let next = f.place_here();
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, self.invalid);
        let byte = f.ldrb(self.at, 0);
        branch_unless_space(f, byte, self.invalid);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        let byte = f.ldrb(after, 0);
        f.branch_x_imm(byte, Cond::BelowEq, b' ' as usize, next);
        f.place(visible);
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, self.invalid);
    }

    /// Goes behind a string, starting at its first quote.
    fn string(&mut self) {
        let f = &mut self.f;
        let (next, found, escaped, unicode, end) = (f.label(), f.label(), f.label(), f.label(), f.label());
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        f.place(next);
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, self.invalid);
        let bytes: Val<B16> = f.ldr_q(self.at, 0).cast();
        let [quote, slash, visible] = [b'"', b'\\', b' '].map(|byte| f.constant::<B16>([byte; 16]));
        let (quotes, slashes, others) = (f.cmeq_16b(bytes, quote), f.cmeq_16b(bytes, slash), f.cmhi_16b(visible, bytes));
        let hits: Val<B16> = f.orr(quotes, slashes);
        let hits: Val<B16> = f.orr(hits, others);
        let hits = f.shrn_8b(hits.cast(), 4);
        let hits = f.fmov_x_d(hits);
        f.set(self.ends, hits);
        f.branch_not_zero(hits, found);
        let after = f.add_p_imm(self.at, 16);
        f.set(self.at, after);
        f.jump(next);

        f.place(found);
        let first = f.trailing_zeros_x(self.ends);
        let first = f.lsr_x(first, 2);
        let place = f.add_p(self.at, first);
        let (byte, kind) = (f.ldrb(place, 0), f.ldrb(place, 1));
        let after = f.add_p_imm(place, 1);
        f.set(self.at, after);
        let left = f.distance(self.end, place);
        f.branch_x_imm(left, Cond::Le, 0, self.invalid);
        f.branch_x_imm(byte, Cond::Eq, b'"' as usize, end);
        f.branch_x_imm(byte, Cond::Ne, b'\\' as usize, self.invalid);
        let after = f.add_p_imm(place, 2);
        f.set(self.at, after);
        f.branch_x_imm(kind, Cond::Eq, b'u' as usize, unicode);
        f.jump(escaped);

        f.place(unicode);
        for i in 0..4 {
            let byte = f.ldrb(self.at, i);
            let small = f.constant::<X>(0x20);
            let small = f.orr_x(byte, small);
            let (zero, a) = (f.constant::<X>(b'0' as u64), f.constant::<X>(b'a' as u64));
            let (digit, letter) = (f.sub_x(byte, zero), f.sub_x(small, a));
            let (is_digit, is_letter) = (f.compare_x_imm(digit, Cond::BelowEq, 9), f.compare_x_imm(letter, Cond::BelowEq, 5));
            let is_valid = f.orr_x(is_digit, is_letter);
            f.branch_zero(is_valid, self.invalid);
        }
        let after = f.add_p_imm(self.at, 4);
        f.set(self.at, after);
        f.jump(next);

        f.place(escaped);
        let before = f.sub_p_imm(self.at, 1);
        let kind = f.ldrb(before, 0);
        for valid in b"\"\\/bfnrt" {
            f.branch_x_imm(kind, Cond::Eq, *valid as usize, next);
        }
        f.jump(self.invalid);
        f.place(end);
    }

    /// Goes behind a number, or to `other` if it's something else.
    fn number(&mut self, other: Label) {
        let f = &mut self.f;
        let (minus, digits, fraction, exponent, sign, end) = (f.label(), f.label(), f.label(), f.label(), f.label(), f.label());
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Eq, b'-' as usize, minus);
        f.branch_x_imm(byte, Cond::Above, b'9' as usize, other);
        f.jump(digits);
        f.place(minus);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);

        f.place(digits);
        let (first, second) = (f.ldrb(self.at, 0), f.ldrb(self.at, 1));
        // After a 0, there can't be other digits.
        let zero = f.constant::<X>(b'0' as u64);
        let is_zero = f.compare_x(first, Cond::Eq, zero);
        let digit = f.sub_x(second, zero);
        let has_more = f.compare_x_imm(digit, Cond::BelowEq, 9);
        let is_wrong = f.and_x(is_zero, has_more);
        // This can be a byte that comes after the text, but then others look at it again.
        f.branch_not_zero(is_wrong, self.invalid);
        self.digits();
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, b'.' as usize, fraction);
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, fraction);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        self.digits();
        let f = &mut self.f;
        f.place(fraction);
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, end);
        let byte = f.ldrb(self.at, 0);
        let small = f.constant::<X>(0x20);
        let small = f.orr_x(byte, small);
        f.branch_x_imm(small, Cond::Eq, b'e' as usize, exponent);
        f.jump(end);
        f.place(exponent);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        let byte = f.ldrb(after, 0);
        let (is_plus, is_minus) = (f.compare_x_imm(byte, Cond::Eq, b'+' as usize), f.compare_x_imm(byte, Cond::Eq, b'-' as usize));
        let has_sign = f.orr_x(is_plus, is_minus);
        f.branch_zero(has_sign, sign);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        f.place(sign);
        self.digits();
        self.f.place(end);
    }

    /// Goes behind some digits. There has to be at least one.
    fn digits(&mut self) {
        let f = &mut self.f;
        let (next, end) = (f.label(), f.label());
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Le, 0, self.invalid);
        let zero = f.constant::<X>(b'0' as u64);
        let byte = f.ldrb(self.at, 0);
        let digit = f.sub_x(byte, zero);
        f.branch_x_imm(digit, Cond::Above, 9, self.invalid);
        f.place(next);
        let after = f.add_p_imm(self.at, 1);
        f.set(self.at, after);
        let left = f.distance(self.end, after);
        f.branch_x_imm(left, Cond::Le, 0, end);
        let byte = f.ldrb(after, 0);
        let digit = f.sub_x(byte, zero);
        f.branch_x_imm(digit, Cond::BelowEq, 9, next);
        f.place(end);
    }

    /// Goes behind `true`, `false` or `null`.
    fn word(&mut self) {
        let f = &mut self.f;
        let (others, end) = (f.label(), f.label());
        let word = |word: &[u8; 4]| u32::from_le_bytes(*word) as u64;
        let bytes = f.ldur_w(self.at, 0);
        let [is_true, is_null] = [b"true", b"null"].map(|text| {
            let word = f.constant::<X>(word(text));
            f.compare_x(bytes, Cond::Eq, word)
        });
        let is_any = f.orr_x(is_true, is_null);
        let after = f.add_p_imm(self.at, 4);
        f.branch_zero(is_any, others);
        f.set(self.at, after);
        f.jump(end);
        f.place(others);
        let (first, last) = (f.ldur_w(self.at, 0), f.ldrb(self.at, 4));
        let fals = f.constant::<X>(word(b"fals"));
        f.branch_x(first, Cond::Ne, fals, self.invalid);
        f.branch_x_imm(last, Cond::Ne, b'e' as usize, self.invalid);
        let after = f.add_p_imm(self.at, 5);
        f.set(self.at, after);
        f.place(end);
        // It may have been cut off.
        let left = f.distance(self.end, self.at);
        f.branch_x_imm(left, Cond::Lt, 0, self.invalid);
    }
}

fn branch_unless_space(f: &mut Builder, byte: Val<X>, to: Label) {
    let any = [b' ', b'\t', b'\n', b'\r'].map(|space| f.compare_x_imm(byte, Cond::Eq, space as usize));
    let any = any.into_iter().reduce(|a, b| f.orr_x(a, b)).unwrap();
    f.branch_zero(any, to);
}
