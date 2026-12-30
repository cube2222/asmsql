//! Packs values into rows that can be sorted, see [`Order`](crate::Order). There's a version for loops
//! over batches, which only have to find out whether a row is good enough, and one for single rows.

use super::{batch::Group, lanes::{Calculator, Lanes}, rows::Scalar};
use crate::{Bytes, Code, ColumnType, Packed, compare_texts};
use backend::{BitRange, Builder, Cond, D2, Label, Mask, P, S4, Val, Var, X};
use std::array::from_fn;

// ---- Single rows ----

/// The negative of the bits without the sign, if it's set. So both kinds of zero are 0. NaN is 1 more than
/// infinity.
pub fn float_order(f: &mut Builder, value: Scalar, ty: ColumnType) -> Scalar {
    let infinity = ty.infinity() as u64;
    let (zero, infinity, nan) = (f.constant::<X>(0), f.constant::<X>(infinity), f.constant::<X>(infinity + 1));
    let size = f.and_x_imm(value.number, Mask(BitRange { start: 0, len: ty.width() as u32 * 8 - 1 }));
    let negative = f.sub_x(zero, size);
    let number = f.select_x(value.number, Cond::Lt, zero, negative, size);
    let number = f.select_x(size, Cond::Gt, infinity, nan, number);
    Scalar { number, ..value }
}

/// The opposite. A negative number is the size of a float with a sign.
pub fn from_float_order(f: &mut Builder, value: Scalar, ty: ColumnType) -> Scalar {
    let (zero, sign) = (f.constant::<X>(0), f.constant::<X>(ty.min() as u64));
    let negative = f.sub_x(sign, value.number);
    Scalar { number: f.select_x(value.number, Cond::Lt, zero, negative, value.number), ..value }
}

pub fn pack(f: &mut Builder, word: usize, of: &[(Scalar, Packed)]) -> Val<X> {
    let mut packed: Option<Val<X>> = None;
    for (value, piece) in of {
        let number = encode(f, *value, piece.code);
        packed = Some(match (packed, piece.shift(word)) {
            (None, 0) => number,
            (None, shift @ 1..) => f.lsl_x(number, shift as usize),
            (None, shift) => f.lsr_x(number, -shift as usize),
            (Some(packed), shift @ 0..) => f.add_x_lsl(packed, number, shift as usize),
            (Some(packed), shift) => {
                let number = f.lsr_x(number, -shift as usize);
                f.orr_x(packed, number)
            }
        });
    }
    packed.unwrap_or_else(|| f.constant(0))
}

fn encode(f: &mut Builder, value: Scalar, code: Code) -> Val<X> {
    match code {
        Code::Null { last } => {
            let present = value.present.unwrap_or_else(|| f.constant(1));
            let one = f.constant::<X>(1);
            if last { f.eor_x(present, one) } else { present }
        }
        Code::Distance { from, descending, null } => {
            let from = f.constant::<X>(from as u64);
            let distance = if descending { f.sub_x(from, value.number) } else { f.sub_x(value.number, from) };
            let (Some(null), Some(present)) = (null, value.present) else { return distance };
            let (zero, null) = (f.constant::<X>(0), f.constant::<X>(null));
            f.select_x(present, Cond::Ne, zero, distance, null)
        }
    }
}

pub fn unpack(f: &mut Builder, words: &[Val<X>], piece: Packed) -> Scalar {
    let bits = Mask(BitRange { start: 0, len: piece.bits as u32 });
    let first = piece.start / 64;
    let code = match piece.shift(first) {
        _ if piece.bits == 0 => f.constant(0),
        0 if piece.bits == 64 => words[first],
        shift @ 0.. => f.ubfx_x(words[first], BitRange { start: shift as u32, len: piece.bits as u32 }),
        shift => {
            let low = f.lsr_x(words[first + 1], (64 + shift) as usize);
            let all = f.add_x_lsl(low, words[first], -shift as usize);
            if piece.bits == 64 { all } else { f.and_x_imm(all, bits) }
        }
    };
    match piece.code {
        Code::Null { last } => {
            let one = f.constant::<X>(1);
            Scalar { number: if last { f.eor_x(code, one) } else { code }, present: None }
        }
        Code::Distance { from, descending, null } => {
            let from = f.constant::<X>(from as u64);
            let number = if descending { f.sub_x(from, code) } else { f.add_x(from, code) };
            let present = null.map(|null| {
                let null = f.constant::<X>(null);
                f.compare_x(code, Cond::Ne, null)
            });
            Scalar { number, present }
        }
    }
}

/// 1 if the first words of a row aren't larger than those of the bound, else 0.
pub fn is_within(f: &mut Builder, words: &[Val<X>], bound: &[Var<X>]) -> Val<X> {
    let (&[word, ref rest @ ..], &[bound, ref bounds @ ..]) = (words, bound) else { return f.constant(1) };
    if rest.is_empty() {
        return f.compare_x(word, Cond::BelowEq, bound);
    }
    let rest = is_within(f, rest, bounds);
    let zero = f.constant::<X>(0);
    let if_same = f.select_x(word, Cond::Eq, bound, rest, zero);
    let less = f.compare_x(word, Cond::Below, bound);
    f.orr_x(if_same, less)
}

/// Skips a row if its key isn't smaller than the bound, where the words before a string decide first. This starts new
/// blocks. See [`GroupState::bound`](super::GroupState::bound).
pub fn keep_best(f: &mut Builder, words: &[Var<X>], texts: &[(usize, [Var<X>; 2], bool)], bound: &[Var<X>], skip: Label) {
    let keep = f.label();
    let (bound, strings) = bound.split_at(words.len());
    let mut from = 0;
    for ((after, text, descending), string) in texts.iter().zip(strings.as_chunks::<2>().0) {
        compare_words(f, &words[from..*after], &bound[from..*after], keep, skip);
        let unknown = f.constant::<X>(Bytes::UNKNOWN.first);
        f.branch_x(string[0], Cond::Eq, unknown, keep);
        let order = if *descending { compare_texts(f, *string, *text) } else { compare_texts(f, *text, *string) };
        let order = f.variable(order);
        let zero = f.constant::<X>(0);
        f.branch_x(order, Cond::Lt, zero, keep);
        f.branch_x(order, Cond::Gt, zero, skip);
        from = *after;
    }
    compare_words(f, &words[from..], &bound[from..], keep, skip);
    f.jump(skip);
    f.place(keep);
}

fn compare_words(f: &mut Builder, words: &[Var<X>], bound: &[Var<X>], smaller: Label, larger: Label) {
    for (word, bound) in words.iter().zip(bound) {
        f.branch_x(*word, Cond::Below, *bound, smaller);
        f.branch_x(*word, Cond::Above, *bound, larger);
    }
}

/// Loads the bound.
pub fn bound(f: &mut Builder, from: Val<P>, words: usize) -> Vec<Var<X>> {
    let word = |word| {
        let word = f.ldr_x(from, word * 8);
        f.variable(word)
    };
    (0..words).map(word).collect()
}

// ---- Batches ----

pub fn float_order_lanes(c: &mut Calculator, lanes: Lanes, ty: ColumnType) -> Lanes {
    let numbers = [0, ty.infinity(), ty.infinity() + 1, ty.max()];
    if ty == ColumnType::Int32 {
        let lanes = c.narrow(lanes);
        let f = &mut *c.f;
        let [zero, infinity, nan, rest] = numbers.map(|number| f.constant::<S4>([number as u32; 4]));
        let size: Val<S4> = f.and(lanes, rest);
        let negative = f.sub_4s(zero, size);
        let is_negative = f.cmgt_4s(zero, lanes);
        let number = f.select(is_negative, negative, size);
        let is_nan = f.cmgt_4s(size, infinity);
        return Lanes::Narrow(f.select(is_nan, nan, number));
    }
    let lanes = c.wide(lanes);
    let f = &mut *c.f;
    let [zero, infinity, nan, rest] = numbers.map(|number| f.constant::<D2>([number as u64; 2]));
    Lanes::Wide(lanes.map(|lanes| {
        let size: Val<D2> = f.and(lanes, rest);
        let negative = f.sub_2d(zero, size);
        let is_negative = f.cmgt_2d(zero, lanes);
        let number = f.select(is_negative, negative, size);
        let is_nan = f.cmgt_2d(size, infinity);
        f.select(is_nan, nan, number)
    }))
}

pub fn from_float_order_lanes(c: &mut Calculator, lanes: Lanes, ty: ColumnType) -> Lanes {
    if ty == ColumnType::Int32 {
        let lanes = c.narrow(lanes);
        let (zero, sign) = (c.f.constant::<S4>([0; 4]), c.f.constant::<S4>([ty.min() as u32; 4]));
        let (negative, is_negative) = (c.f.sub_4s(sign, lanes), c.f.cmgt_4s(zero, lanes));
        return Lanes::Narrow(c.f.select(is_negative, negative, lanes));
    }
    let lanes = c.wide(lanes);
    let (zero, sign) = (c.f.constant::<D2>([0; 2]), c.f.constant::<D2>([ty.min() as u64; 2]));
    Lanes::Wide(lanes.map(|lanes| {
        let (negative, is_negative) = (c.f.sub_2d(sign, lanes), c.f.cmgt_2d(zero, lanes));
        c.f.select(is_negative, negative, lanes)
    }))
}

/// Only the high halves of the word if the others are all 0.
pub fn pack_lanes(c: &mut Calculator, word: usize, of: &[(Group, Packed)]) -> Lanes {
    if of.iter().all(|(_, piece)| piece.shift(word) >= 32) {
        let mut packed = c.f.constant::<S4>([0; 4]);
        for (value, piece) in of {
            let number = encode_narrow(c, *value, piece.code);
            let shift = c.f.constant::<S4>([piece.shift(word) as u32 - 32; 4]);
            let number = c.f.ushl_4s(number, shift);
            packed = c.f.orr(packed, number);
        }
        return Lanes::Narrow(packed);
    }
    let mut packed = [c.f.constant::<D2>([0; 2]); 2];
    for (value, piece) in of {
        let number = encode_wide(c, *value, piece.code);
        // Negative numbers shift to the right.
        let shift = c.f.constant::<D2>([piece.shift(word) as u64; 2]);
        packed = from_fn(|i| {
            let number = c.f.ushl_2d(number[i], shift);
            c.f.orr(packed[i], number)
        });
    }
    Lanes::Wide(packed)
}

/// The low halves of the numbers, which is all of them if they fit.
fn encode_narrow(c: &mut Calculator, value: Group, code: Code) -> Val<S4> {
    match code {
        Code::Null { last } => {
            let one = c.f.constant::<S4>([1; 4]);
            match value.valid {
                Some(valid) if last => c.f.add_4s(valid, one),
                Some(valid) => c.f.and(valid, one),
                None => c.f.constant([!last as u32; 4]),
            }
        }
        Code::Distance { from, descending, null } => {
            let lanes = c.narrow(value.lanes);
            let from = c.f.constant::<S4>([from as u32; 4]);
            let distance = if descending { c.f.sub_4s(from, lanes) } else { c.f.sub_4s(lanes, from) };
            let (Some(null), Some(valid)) = (null, value.valid) else { return distance };
            let null = c.f.constant::<S4>([null as u32; 4]);
            c.f.select(valid, distance, null)
        }
    }
}

fn encode_wide(c: &mut Calculator, value: Group, code: Code) -> [Val<D2>; 2] {
    let Code::Distance { from, descending, null } = code else {
        let narrow = encode_narrow(c, value, code);
        return [c.f.uxtl_2d(narrow), c.f.uxtl2_2d(narrow)];
    };
    let lanes = c.wide(value.lanes);
    let valid = value.valid.map(|valid| c.wide_mask(valid));
    let from = c.f.constant::<D2>([from as u64; 2]);
    from_fn(|i| {
        let distance = if descending { c.f.sub_2d(from, lanes[i]) } else { c.f.sub_2d(lanes[i], from) };
        let (Some(null), Some(valid)) = (null, valid) else { return distance };
        let null = c.f.constant::<D2>([null; 2]);
        c.f.select(valid[i], distance, null)
    })
}

/// Which rows aren't larger than the bound, which has the same word of it in all lanes.
pub fn lanes_within(f: &mut Builder, word: Lanes, bound: Var<D2>) -> Val<S4> {
    match word {
        Lanes::Narrow(word) => {
            let bound = f.uzp2_4s(bound.fixed().cast(), bound.fixed().cast());
            f.cmhs_4s(bound, word)
        }
        Lanes::Wide([a, b]) => {
            let [a, b] = [a, b].map(|word| f.cmhs_2d(bound, word));
            f.uzp1_4s(a.cast(), b.cast())
        }
        Lanes::Mask(_) | Lanes::Constant(_) => unreachable!("words are packed"),
    }
}
