//! Calculates one number from all values of a list, such as their sum. Lists of numbers are gone through 16 bytes at a time, and long ones 64 bytes at a time, with a result of
//! its own for each of the four registers.
//!
//! The place of a null has a 0, so sums don't have to know which values are null.

use super::{Item, List, ListVars, TextVars, look::{Entry, for_each}};
use crate::{ColumnType, Type, float_order, from_float_order, generate::first_bytes, text::{compare_texts, no_result, text_at}};
use backend::{B16, BitRange, Builder, Cond, D, D2, Mask, P, Q, S4, Val, Var, X};
use kernels::generate::lists::entry_width;
use std::{array::from_fn, sync::LazyLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fold {
    /// How many values aren't null.
    Count,
    /// Of whole numbers and decimals with 64 bits, this has a second number: the address of an [error](crate::error_at) if the sum has more, or 0.
    Sum,
    /// As a float with 64 bits, also for whole numbers. For decimals, it's the average of the numbers that stand for them.
    Average,
    /// The sum of the squares of how far each value is from the average, in the same way.
    Squares,
    /// All values multiplied, in the same way.
    Product,
    /// The smallest or the largest value, or 0 if there's none.
    Extreme { largest: bool },
}

/// What a sum returns if it doesn't fit.
static TOO_LARGE: LazyLock<Vec<u8>> = LazyLock::new(|| no_result("the sum of a list doesn't fit in 64 bits"));

/// How many results the loops have, which are put together at the end.
pub const STREAMS: usize = 4;

/// Goes through this many bytes of some lists at once. `emit` gets the next 16 bytes of each, and which result they are for. At the end of a list, it also gets which of the
/// bytes are part of it, and all others are 0. This starts new blocks.
pub fn each_vector<const N: usize>(f: &mut Builder, starts: [Val<P>; N], bytes: Val<X>, emit: &mut dyn FnMut(&mut Builder, [Val<Q>; N], usize, Option<Val<Q>>)) {
    let (at, left) = (starts.map(|start| f.variable(start)), f.variable(bytes));
    let (single, last) = (f.label(), f.label());
    for (streams, after) in [(STREAMS, single), (1, last)] {
        let next = f.place_here();
        f.branch_x_imm(left, Cond::Below, 16 * streams, after);
        for stream in 0..streams {
            let vectors = at.map(|at| f.ldr_q(at, 16 * stream));
            emit(f, vectors, stream, None);
        }
        for at in at {
            let after = f.add_p_imm(at, 16 * streams);
            f.set(at, after);
        }
        let fewer = f.sub_x_imm(left, 16 * streams);
        f.set(left, fewer);
        f.jump(next);
        f.place(after);
    }
    let [inside] = first_bytes(f, left);
    let vectors = at.map(|at| {
        let vector = f.ldr_q(at, 0);
        f.and::<Q>(vector, inside)
    });
    emit(f, vectors, 1, Some(inside));
}

/// Variables that all start with the same constant.
pub fn streams<const N: usize>(f: &mut Builder, start: [u64; 2]) -> [Var<D2>; N] {
    from_fn(|_| {
        let start = f.constant::<D2>(start);
        f.variable(start)
    })
}

/// The two halves of a vector as floats with 64 bits, if it has numbers of this type. It's a single one if they have 64 bits already.
fn as_floats(f: &mut Builder, of: Type, vector: Val<Q>) -> Vec<Val<D2>> {
    match (of.stored(), of.is_float()) {
        (ColumnType::Int32, true) => vec![f.fcvtl_2d(vector.cast()), f.fcvtl2_2d(vector.cast())],
        (ColumnType::Int32, false) => [f.sxtl_2d(vector.cast()), f.sxtl2_2d(vector.cast())].map(|half| f.scvtf_2d(half)).to_vec(),
        (_, true) => vec![vector.cast()],
        (_, false) => vec![f.scvtf_2d(vector.cast::<D2>())],
    }
}

pub fn sum_of(f: &mut Builder, streams: &[Var<D2>], add: fn(&mut Builder, Val<D2>, Val<D2>) -> Val<D2>) -> Val<D2> {
    let mut values: Vec<Val<D2>> = streams.iter().map(|stream| stream.fixed()).collect();
    while values.len() > 1 {
        values = values.chunks(2).map(|pair| if let [a, b] = pair { add(f, *a, *b) } else { pair[0] }).collect();
    }
    values[0]
}

/// The sum of whole numbers, in two parts: the high one times 2^32 and the low one, neither of which can overflow.
fn whole_sum(f: &mut Builder, of: Type, list: ListVars) -> [Val<X>; 2] {
    let (entries, bytes) = (list.entries(f), f.lsl_x(list.count, entry_width(of).ilog2() as usize));
    if of.stored() == ColumnType::Int32 {
        let sums = streams::<STREAMS>(f, [0; 2]);
        each_vector(f, [entries], bytes, &mut |f, [vector], stream, _| {
            let sum = f.sadalp_2d(sums[stream], vector.cast::<S4>());
            f.set(sums[stream], sum);
        });
        let sum = sum_of(f, &sums, |f, a, b| f.add_2d(a, b));
        let sum = f.addp_d(sum);
        return [f.constant::<X>(0), f.fmov_x_d(sum)];
    }
    let (low, high) = (streams::<STREAMS>(f, [0; 2]), streams::<STREAMS>(f, [0; 2]));
    each_vector(f, [entries], bytes, &mut |f, [vector], stream, _| {
        let half = f.constant::<D2>([u32::MAX as u64; 2]);
        let lows: Val<D2> = f.and(vector.cast::<D2>(), half);
        let sum = f.add_2d(low[stream], lows);
        f.set(low[stream], sum);
        let sum = f.ssra_2d(high[stream], vector.cast::<D2>(), 32);
        f.set(high[stream], sum);
    });
    [high, low].map(|sums| {
        let sum = sum_of(f, &sums, |f, a, b| f.add_2d(a, b));
        let sum = f.addp_d(sum);
        f.fmov_x_d(sum)
    })
}

/// The sum as a float.
fn float_sum(f: &mut Builder, of: Type, list: ListVars) -> Val<D> {
    if !of.is_float() {
        let [high, low] = whole_sum(f, of, list);
        let (high, low) = (f.scvtf_d(high), f.scvtf_d(low));
        let unit = f.constant::<X>(2f64.powi(32).to_bits());
        let unit = f.fmov_d_x(unit);
        let high = f.fmul_d(high, unit);
        return f.fadd_d(high, low);
    }
    let sums = streams::<STREAMS>(f, [0; 2]);
    let (entries, bytes) = (list.entries(f), f.lsl_x(list.count, entry_width(of).ilog2() as usize));
    each_vector(f, [entries], bytes, &mut |f, [vector], stream, _| {
        for half in as_floats(f, of, vector) {
            let sum = f.fadd_2d(sums[stream], half);
            f.set(sums[stream], sum);
        }
    });
    let sum = sum_of(f, &sums, |f, a, b| f.fadd_2d(a, b));
    f.faddp_d(sum)
}

fn average(f: &mut Builder, of: Type, list: ListVars) -> Val<D> {
    let sum = float_sum(f, of, list);
    let sum = f.fmov_x_d(sum);
    let sum = f.variable(sum);
    let count = count(f, of, list);
    let (sum, count) = (f.fmov_d_x(sum), f.scvtf_d(count));
    f.fdiv_d(sum, count)
}

/// Goes through the values one by one, as floats. `next` returns the new result, given the last one and a value.
fn each_float(f: &mut Builder, of: Type, list: ListVars, start: f64, next: impl Fn(&mut Builder, Val<D2>, Val<D2>) -> Val<D2>) -> Val<X> {
    let [result] = streams(f, [start.to_bits(), 0]);
    for_each(f, of, list, &mut |f, _, entry| {
        let Entry::Number(value) = entry else { return };
        let value = match (of.stored(), of.is_float()) {
            (_, false) => f.scvtf_d(value).cast(),
            (ColumnType::Int32, true) => {
                let value = f.fmov_d_x(value);
                f.fcvtl_2d(value.cast())
            }
            (_, true) => f.fmov_d_x(value).cast(),
        };
        let before = f.get(result);
        let after = next(f, before, value);
        f.set(result, after);
    });
    let result = f.get(result);
    f.fmov_x_d(result.cast())
}

/// How many values aren't null.
fn count(f: &mut Builder, of: Type, list: ListVars) -> Val<X> {
    let (count, done) = (f.get(list.count), f.label());
    let count = f.variable(count);
    f.branch_zero(list.has_nulls, done);
    let (bits, bytes) = (list.bits(f, of), f.add_x_imm(list.count, 7));
    let bytes = f.lsr_x(bytes, 3);
    let counts = streams::<STREAMS>(f, [0; 2]);
    each_vector(f, [bits], bytes, &mut |f, [vector], stream, _| {
        let ones = f.cnt_16b(vector.cast::<B16>());
        let ones = f.uaddlv_16b(ones);
        let sum = f.add_2d(counts[stream], ones.cast::<D2>());
        f.set(counts[stream], sum);
    });
    let sum = sum_of(f, &counts, |f, a, b| f.add_2d(a, b));
    let sum = f.fmov_x_d(sum.cast());
    f.set(count, sum);
    f.place(done);
    f.get(count)
}

/// Turns floats into whole numbers with the same order. Lists have only one kind of zero and of NaN, so this only has to turn around those that are negative.
fn in_order(f: &mut Builder, of: Type, vector: Val<Q>) -> Val<Q> {
    match (of.is_float(), of.stored()) {
        (false, _) => vector,
        (true, ColumnType::Int32) => {
            let (signs, all) = (f.sshr_4s(vector.cast(), 31), f.constant::<S4>([i32::MAX as u32; 4]));
            let flips: Val<S4> = f.and(signs, all);
            f.eor::<S4>(vector.cast::<S4>(), flips).cast()
        }
        (true, _) => {
            let (signs, all) = (f.sshr_2d(vector.cast(), 63), f.constant::<D2>([i64::MAX as u64; 2]));
            let flips: Val<D2> = f.and(signs, all);
            f.eor::<D2>(vector.cast::<D2>(), flips).cast()
        }
    }
}

/// The smallest or largest number of a list.
fn extreme(f: &mut Builder, of: Type, list: ListVars, largest: bool) -> Val<X> {
    let is_narrow = of.stored() == ColumnType::Int32;
    let cond = if largest { Cond::Gt } else { Cond::Lt };
    // What every other value is better than.
    let worst = match (is_narrow, largest) {
        (true, true) => i32::MIN as i64,
        (true, false) => i32::MAX as i64,
        (false, true) => i64::MIN,
        (false, false) => i64::MAX,
    };
    let start = f.constant::<X>(worst as u64);
    let (result, by_one, done) = (f.variable(start), f.label(), f.label());
    f.branch_not_zero(list.has_nulls, by_one);

    let worst: Val<Q> = if is_narrow { f.constant::<S4>([worst as u32; 4]).cast() } else { f.constant::<D2>([worst as u64; 2]).cast() };
    let best: [Var<Q>; STREAMS] = from_fn(|_| f.variable(worst));
    let better = |f: &mut Builder, a: Val<Q>, b: Val<Q>| -> Val<Q> {
        match (is_narrow, largest) {
            (true, true) => f.smax_4s(a.cast(), b.cast()).cast(),
            (true, false) => f.smin_4s(a.cast(), b.cast()).cast(),
            (false, _) => {
                let is_larger = f.cmgt_2d(a.cast(), b.cast()).cast::<Q>();
                if largest { f.bsl_q(is_larger, a, b) } else { f.bsl_q(is_larger, b, a) }
            }
        }
    };
    let (entries, bytes) = (list.entries(f), f.lsl_x(list.count, entry_width(of).ilog2() as usize));
    each_vector(f, [entries], bytes, &mut |f, [vector], stream, inside| {
        let mut values = in_order(f, of, vector);
        if let Some(inside) = inside {
            values = f.bsl_q(inside, values, worst);
        }
        let now = better(f, best[stream].fixed(), values);
        f.set(best[stream], now);
    });
    let (a, b) = (better(f, best[0].fixed(), best[1].fixed()), better(f, best[2].fixed(), best[3].fixed()));
    let mut all = better(f, a, b);
    for by in if is_narrow { &[8, 4][..] } else { &[8] } {
        let others = f.ext_16b(all.cast::<B16>(), all.cast::<B16>(), *by);
        all = better(f, all, others.cast());
    }
    let number = if is_narrow { f.smov_x_s(all.cast()) } else { f.fmov_x_d(all.cast()) };
    f.set(result, number);
    f.jump(done);

    f.place(by_one);
    for_each(f, of, list, &mut |f, _, entry| {
        let Entry::Number(value) = entry else { return };
        let number = scalar_order(f, of, value.fixed());
        let number = f.select_x(number, cond, result, number, result.fixed());
        f.set(result, number);
    });
    f.place(done);
    let count = count(f, of, list);
    let zero = f.constant::<X>(0);
    let number = f.select_x(count, Cond::Ne, zero, result.fixed(), zero);
    // It's the same in the other direction.
    scalar_order(f, of, number)
}

/// See [`in_order`].
pub fn scalar_order(f: &mut Builder, of: Type, number: Val<X>) -> Val<X> {
    if !of.is_float() {
        return number;
    }
    let bits = entry_width(of) as u32 * 8;
    let signs = f.asr_x(number, 63);
    let flips = f.and_x_imm(signs, Mask(BitRange { start: 0, len: bits - 1 }));
    f.eor_x(number, flips)
}

/// The smallest or largest text of a list, which is a part of it, or an empty one if there's none. This starts new blocks.
pub fn extreme_text(f: &mut Builder, of: Type, list: TextVars, largest: bool) -> [Val<X>; 2] {
    let list = ListVars::new(f, list);
    let zero = f.mov_x_imm(0);
    let (best, is_known) = ([f.variable(zero), f.variable(zero)], f.variable(zero));
    for_each(f, of, list, &mut |f, _, entry| {
        let Entry::Bytes { start, len } = entry else { return };
        let (is_better, done) = (f.label(), f.label());
        let text = text_at(f, len.fixed(), start.fixed()).map(|half| f.variable(half));
        f.branch_zero(is_known, is_better);
        let (order, zero) = (compare_texts(f, text, best), f.constant::<X>(0));
        f.branch_x(order, if largest { Cond::Le } else { Cond::Ge }, zero, done);
        f.place(is_better);
        for (best, new) in best.iter().zip(text) {
            let new = f.get(new);
            f.set(*best, new);
        }
        let one = f.mov_x_imm(1);
        f.set(is_known, one);
        f.place(done);
    });
    best.map(|half| f.get(half))
}

impl Fold {
    pub fn ty(self, of: Type) -> Type {
        match self {
            Fold::Count => Type::Int64,
            Fold::Sum if of.is_float() => Type::Float64,
            Fold::Sum if let Type::Decimal { scale, .. } = of => Type::Decimal { digits: 38, scale },
            Fold::Sum => Type::Int64,
            Fold::Average | Fold::Squares | Fold::Product => Type::Float64,
            Fold::Extreme { .. } => of,
        }
    }

    /// Whether the result has an error next to it.
    pub fn can_fail(self, of: Type) -> bool {
        self == Fold::Sum && of.stored() == ColumnType::Int64 && !of.is_float()
    }

    /// A simple version, for tests and constants. Fails with the address of an error.
    pub fn apply(self, list: List) -> std::result::Result<i64, i64> {
        let of = list.of;
        let numbers: Vec<i64> = list.iter().flatten().map(|item| if let Item::Number(number) = item { number } else { 0 }).collect();
        let float = |number: i64| match (of.is_float(), of.stored()) {
            (false, _) => number as f64,
            (true, ColumnType::Int32) => f32::from_bits(number as u32) as f64,
            (true, _) => f64::from_bits(number as u64),
        };
        let floats = || numbers.iter().map(|number| float(*number));
        let average = || if of.is_float() { floats().sum::<f64>() } else { numbers.iter().map(|number| *number as i128).sum::<i128>() as f64 } / numbers.len() as f64;
        Ok(match self {
            Fold::Count => numbers.len() as i64,
            Fold::Sum if of.is_float() => floats().sum::<f64>().to_bits() as i64,
            Fold::Sum => return i64::try_from(numbers.iter().map(|number| *number as i128).sum::<i128>()).map_err(|_| TOO_LARGE.as_ptr() as i64),
            Fold::Average => average().to_bits() as i64,
            Fold::Squares => {
                let average = average();
                floats().map(|float| (float - average).powi(2)).sum::<f64>().to_bits() as i64
            }
            Fold::Product => floats().product::<f64>().to_bits() as i64,
            Fold::Extreme { largest } => {
                let order = |number: i64| if of.is_float() { float_order(number, of.stored()) } else { number };
                let numbers = numbers.iter().map(|number| order(*number));
                let best = if largest { numbers.max() } else { numbers.min() }.unwrap_or(0);
                if of.is_float() { from_float_order(best, of.stored()) } else { best }
            }
        })
    }

    /// The number, and an error if that's [possible](Self::can_fail). This starts new blocks.
    pub fn emit(self, f: &mut Builder, of: Type, list: TextVars) -> [Val<X>; 2] {
        let list = ListVars::new(f, list);
        let zero = f.constant::<X>(0);
        let result = match self {
            Fold::Count => count(f, of, list),
            Fold::Sum if of.is_float() => {
                let sum = float_sum(f, of, list);
                f.fmov_x_d(sum)
            }
            Fold::Sum => {
                let [high, low] = whole_sum(f, of, list);
                if !self.can_fail(of) {
                    return [low, zero];
                }
                // It fits if the high part does, together with what the low one adds to it.
                let more = f.lsr_x(low, 32);
                let all = f.add_x(high, more);
                let sum = f.lsl_x(high, 32);
                let sum = f.add_x(sum, low);
                let again = f.lsl_x(all, 32);
                let again = f.asr_x(again, 32);
                let error = f.constant::<X>(TOO_LARGE.as_ptr() as u64);
                return [sum, f.select_x(all, Cond::Eq, again, zero, error)];
            }
            Fold::Average => {
                let average = average(f, of, list);
                f.fmov_x_d(average)
            }
            Fold::Squares => {
                let average = average(f, of, list);
                let average = f.dup_lane_2d(average.cast(), 0);
                let average = f.variable(average);
                each_float(f, of, list, 0.0, |f, sum, value| {
                    let distance = f.fsub_2d(value, average);
                    f.fmla_2d(sum, distance, distance)
                })
            }
            Fold::Product => each_float(f, of, list, 1.0, |f, product, value| f.fmul_2d(product, value)),
            Fold::Extreme { largest } => extreme(f, of, list, largest),
        };
        [result, zero]
    }
}
