//! Functions of two lists: which values both have, and how close two vectors are.

use super::{Item, List, ListVars, TextVars, fold::{STREAMS, each_vector, scalar_order, streams, sum_of}, look::load, order_of, sort::{pick, text_with}};
use crate::{ColumnType, Type, text::{compare_texts, length}};
use backend::{Builder, Cond, D, D2, P, S4, Val, Var, X};
use kernels::generate::lists::entry_width;

/// Of two vectors of floats with the same type and length, which are the [numbers](super::ListKind::Numbers) of lists without nulls. If they have different lengths, what's too much doesn't count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OfVectors {
    /// The sum of all products.
    Dot,
    /// The square of the distance.
    SquaredDistance,
    /// The sum of all differences, without their signs.
    Differences,
    /// The cosine of the angle between them. NaN if one of them is all zeros.
    Cosine,
}

impl OfVectors {
    /// A simple version.
    pub fn apply(self, of: Type, vectors: [&[u8]; 2]) -> i64 {
        let floats = |vector: &[u8]| -> Vec<f64> {
            if of == Type::Float32 { vector.as_chunks().0.iter().map(|bytes| f32::from_le_bytes(*bytes) as f64).collect() } else { vector.as_chunks().0.iter().map(|bytes| f64::from_le_bytes(*bytes)).collect() }
        };
        let [a, b] = vectors.map(floats);
        let (a, b) = (&a[..], &b[..]);
        let sum = |a: &[f64], b: &[f64], value: fn(f64, f64) -> f64| a.iter().zip(b).map(|(a, b)| value(*a, *b)).fold(0.0, |sum, value| sum + value);
        let product = |a: f64, b: f64| a * b;
        let result = match self {
            OfVectors::Dot => sum(a, b, product),
            OfVectors::SquaredDistance => sum(a, b, |a, b| (a - b).powi(2)),
            OfVectors::Differences => sum(a, b, |a, b| (a - b).abs()),
            OfVectors::Cosine => sum(a, b, product) / (sum(a, b, |a, _| a * a) * sum(a, b, |_, b| b * b)).sqrt(),
        };
        if of == Type::Float32 { (result as f32).to_bits() as i32 as i64 } else { result.to_bits() as i64 }
    }

    /// This starts new blocks.
    pub fn emit(self, f: &mut Builder, of: Type, vectors: [TextVars; 2]) -> Val<X> {
        let is_narrow = of.stored() == ColumnType::Int32;
        let lens = vectors.map(|vector| length(f, vector.first));
        let bytes = f.select_x(lens[0], Cond::Below, lens[1], lens[0], lens[1]);
        let entries = vectors.map(|vector| vector.start(f));
        // The sums of products of both, and for the cosine also those of each one with itself.
        let sums: Vec<[Var<D2>; STREAMS]> = (0..if self == OfVectors::Cosine { 3 } else { 1 }).map(|_| streams(f, [0; 2])).collect();
        each_vector(f, entries, bytes, &mut |f, [a, b], stream, _| {
            let add = |f: &mut Builder, number: usize, a: Val<D2>, b: Val<D2>| {
                let before = sums[number][stream];
                let sum = if is_narrow { f.fmla_4s(before.fixed().cast::<S4>(), a.cast::<S4>(), b.cast::<S4>()).cast() } else { f.fmla_2d(before, a, b) };
                f.set(before, sum);
            };
            let (a, b): (Val<D2>, Val<D2>) = (a.cast(), b.cast());
            match self {
                OfVectors::Dot => add(f, 0, a, b),
                OfVectors::SquaredDistance => {
                    let distance = if is_narrow { f.fsub_4s(a.cast::<S4>(), b.cast::<S4>()).cast() } else { f.fsub_2d(a, b) };
                    add(f, 0, distance, distance);
                }
                OfVectors::Differences => {
                    let before = sums[0][stream];
                    let sum = if is_narrow {
                        let difference = f.fabd_4s(a.cast(), b.cast());
                        f.fadd_4s(before.fixed().cast(), difference).cast()
                    } else {
                        let difference = f.fabd_2d(a, b);
                        f.fadd_2d(before, difference)
                    };
                    f.set(before, sum);
                }
                OfVectors::Cosine => [(a, b), (a, a), (b, b)].into_iter().enumerate().for_each(|(number, (a, b))| add(f, number, a, b)),
            }
        });
        let results: Vec<Val<D>> = sums.iter().map(|sums| {
            if is_narrow {
                let sum = sum_of(f, sums, |f, a, b| f.fadd_4s(a.cast::<S4>(), b.cast::<S4>()).cast());
                let pairs = f.fcvtl_2d(sum.cast());
                let others = f.fcvtl2_2d(sum.cast());
                let sum = f.fadd_2d(pairs, others);
                f.faddp_d(sum)
            } else {
                let sum = sum_of(f, sums, |f, a, b| f.fadd_2d(a, b));
                f.faddp_d(sum)
            }
        }).collect();
        let result = match results[..] {
            [sum] => sum.cast::<D2>(),
            [both, first, second] => {
                let squares = f.fmul_d(first, second);
                let sizes = f.fsqrt_2d(squares.cast());
                f.fdiv_d(both, sizes.cast()).cast()
            }
            _ => unreachable!("there are one or three"),
        };
        if is_narrow {
            let result = f.fcvtn_2s(result);
            return f.smov_x_s(result);
        }
        f.fmov_x_d(result.cast())
    }
}

/// How many values both lists have. They have to be sorted, without nulls and with each value only once. `places` gets the numbers of these in the first one, if it's there. This starts new
/// blocks.
fn common(f: &mut Builder, of: Type, lists: [ListVars; 2], places: Option<Var<P>>) -> Var<X> {
    let zero = f.mov_x_imm(0);
    let at = [f.variable(zero), f.variable(zero)];
    let (count, next, done) = (f.variable(zero), f.label(), f.label());
    f.place(next);
    for (at, list) in at.iter().zip(lists) {
        f.branch_x(*at, Cond::AboveEq, list.count, done);
    }
    // Less than 0 if the first one comes first.
    let order = if of.is_text() {
        let [a, b] = [0, 1].map(|side| text_with(f, lists[side], at[side]));
        compare_texts(f, a, b)
    } else {
        let [a, b] = [0, 1].map(|side| {
            let entries = lists[side].entries(f);
            let entry = super::add_entries(f, entries, at[side].fixed(), entry_width(of));
            let value = load(f, of, entry);
            scalar_order(f, of, value)
        });
        let (above, below) = (f.compare_x(a, Cond::Gt, b), f.compare_x(a, Cond::Lt, b));
        f.sub_x(above, below)
    };
    if let Some(places) = places {
        let to = f.add_p_scaled(places, count, 3);
        f.str_x(at[0], to, 0);
    }
    let zero = f.constant::<X>(0);
    for (counter, cond) in [(count, Cond::Eq), (at[0], Cond::Le), (at[1], Cond::Ge)] {
        let more = f.compare_x(order, cond, zero);
        let after = f.add_x(counter, more);
        f.set(counter, after);
    }
    f.jump(next);
    f.place(done);
    count
}

pub fn count_common(f: &mut Builder, of: Type, lists: [TextVars; 2]) -> Val<X> {
    let lists = lists.map(|list| ListVars::new(f, list));
    let count = common(f, of, lists, None);
    f.get(count)
}

/// Simple versions of both.
pub fn simple_common<'a>([a, b]: [List<'a>; 2]) -> Vec<Option<Item<'a>>> {
    a.iter().filter(|item| b.iter().any(|other| order_of(item.expect("there are no nulls"), other.expect("there are no nulls"), a.of) == 0)).collect()
}

/// A list of these values. It goes to `strings`, which moves on.
pub fn write_common(f: &mut Builder, of: Type, texts: [TextVars; 2], strings: Var<P>) -> [Val<X>; 2] {
    let lists = texts.map(|list| ListVars::new(f, list));
    let len = length(f, texts[0].first);
    let places = f.add_p(strings, len);
    let places = f.add_p_imm(places, super::sort::ROOM);
    let places = f.variable(places);
    let count = common(f, of, lists, Some(places));
    pick(f, of, lists[0], places, count, strings)
}
