//! Packs values into rows that can be sorted, see [`Order`](crate::Order). There's a version for loops
//! over batches, which only have to find out whether a row is good enough, and one for single rows.

use super::{batch, rows::Scalar};
use crate::{Code, Packed, build::INFINITY};
use backend::{BitRange, Builder, Cond, D2, Mask, P, S4, Val, Var, X};
use batch::{Group, Lanes};
use std::array::from_fn;

/// The highest bit is the sign.
const WITHOUT_SIGN: Mask = Mask(BitRange { start: 0, len: 63 });

// ---- Single rows ----

/// The negative of the bits without the sign, if it's set. So both kinds of zero are 0. NaN is 1 more than
/// infinity.
pub fn float_order(f: &mut Builder, value: Scalar) -> Scalar {
    let (zero, infinity, nan) = (f.constant::<X>(0), f.constant::<X>(INFINITY as u64), f.constant::<X>(INFINITY as u64 + 1));
    let size = f.and_x_imm(value.number, WITHOUT_SIGN);
    let negative = f.sub_x(zero, size);
    let number = f.select_x(value.number, Cond::Lt, zero, negative, size);
    let number = f.select_x(size, Cond::Gt, infinity, nan, number);
    Scalar { number, ..value }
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

/// Loads the first words of the bound.
pub fn bound(f: &mut Builder, from: Val<P>, words: usize) -> Vec<Var<X>> {
    let word = |word| {
        let word = f.ldr_x(from, word * 8);
        f.variable(word)
    };
    (0..words).map(word).collect()
}

// ---- Batches ----

pub fn float_order_lanes(f: &mut Builder, value: Group) -> Group {
    let Lanes::Wide(lanes) = value.lanes else { unreachable!("floats have 64 bits") };
    let [zero, infinity, nan, rest] = [0, INFINITY as u64, INFINITY as u64 + 1, i64::MAX as u64].map(|number| f.constant::<D2>([number; 2]));
    let lanes = lanes.map(|lanes| {
        let size: Val<D2> = f.and(lanes, rest);
        let negative = f.sub_2d(zero, size);
        let is_negative = f.cmgt_2d(zero, lanes);
        let number = f.select(is_negative, negative, size);
        let is_nan = f.cmgt_2d(size, infinity);
        f.select(is_nan, nan, number)
    });
    Group { lanes: Lanes::Wide(lanes), ..value }
}

/// Only the high halves of the word if the others are all 0.
pub fn pack_lanes(f: &mut Builder, word: usize, of: &[(Group, Packed)]) -> Lanes {
    if of.iter().all(|(_, piece)| piece.shift(word) >= 32) {
        let mut packed = f.constant::<S4>([0; 4]);
        for (value, piece) in of {
            let number = encode_narrow(f, *value, piece.code);
            let shift = f.constant::<S4>([piece.shift(word) as u32 - 32; 4]);
            let number = f.ushl_4s(number, shift);
            packed = f.orr(packed, number);
        }
        return Lanes::Narrow(packed);
    }
    let mut packed = [f.constant::<D2>([0; 2]); 2];
    for (value, piece) in of {
        let number = encode_wide(f, *value, piece.code);
        // Negative numbers shift to the right.
        let shift = f.constant::<D2>([piece.shift(word) as u64; 2]);
        packed = from_fn(|i| {
            let number = f.ushl_2d(number[i], shift);
            f.orr(packed[i], number)
        });
    }
    Lanes::Wide(packed)
}

/// The low halves of the numbers, which is all of them if they fit.
fn encode_narrow(f: &mut Builder, value: Group, code: Code) -> Val<S4> {
    let one = f.constant::<S4>([1; 4]);
    match code {
        Code::Null { last } => match value.valid {
            Some(valid) if last => f.add_4s(valid, one),
            Some(valid) => f.and(valid, one),
            None => f.constant([!last as u32; 4]),
        },
        Code::Distance { from, descending, null } => {
            let lanes = match value.lanes {
                Lanes::Narrow(lanes) => lanes,
                Lanes::Wide([a, b]) => f.uzp1_4s(a.cast(), b.cast()),
                Lanes::Mask(lanes) => f.and(lanes, one),
            };
            let from = f.constant::<S4>([from as u32; 4]);
            let distance = if descending { f.sub_4s(from, lanes) } else { f.sub_4s(lanes, from) };
            let (Some(null), Some(valid)) = (null, value.valid) else { return distance };
            let null = f.constant::<S4>([null as u32; 4]);
            f.select(valid, distance, null)
        }
    }
}

fn encode_wide(f: &mut Builder, value: Group, code: Code) -> [Val<D2>; 2] {
    let Code::Distance { from, descending, null } = code else {
        let narrow = encode_narrow(f, value, code);
        return [f.uxtl_2d(narrow), f.uxtl2_2d(narrow)];
    };
    let lanes = match value.lanes {
        Lanes::Wide(lanes) => lanes,
        Lanes::Narrow(lanes) => [f.sxtl_2d(lanes), f.sxtl2_2d(lanes)],
        Lanes::Mask(lanes) => {
            let one = f.constant::<S4>([1; 4]);
            let lanes = f.and(lanes, one);
            [f.uxtl_2d(lanes), f.uxtl2_2d(lanes)]
        }
    };
    let valid = value.valid.map(|valid| [f.sxtl_2d(valid), f.sxtl2_2d(valid)]);
    let from = f.constant::<D2>([from as u64; 2]);
    from_fn(|i| {
        let distance = if descending { f.sub_2d(from, lanes[i]) } else { f.sub_2d(lanes[i], from) };
        let (Some(null), Some(valid)) = (null, valid) else { return distance };
        let null = f.constant::<D2>([null; 2]);
        f.select(valid[i], distance, null)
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
        Lanes::Mask(_) => unreachable!("words are numbers"),
    }
}
