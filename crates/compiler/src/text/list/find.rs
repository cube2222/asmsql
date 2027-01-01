//! Finds a value in a list. Numbers are compared 16 bytes at a time.

use super::{ConstantItem, TextVars, look::{Entry, ListVars, for_each, text_of}};
use crate::{Bytes, ColumnType, Comparison, Type, generate::{Scalar, branch_if_different, condition, float_order}, text::{compare_with, equals}};
use backend::{B16, Builder, Cond, D2, S4, Val, Var, X};
use kernels::generate::lists::entry_width;

/// The value that a list may have.
pub enum Wanted<'a> {
    Constant(&'a ConstantItem),
    Number(Var<X>),
    Text([Var<X>; 2]),
}

/// The first place in a list where a value is, counted from 1, or 0 if it's nowhere. This starts new blocks.
pub fn position(f: &mut Builder, of: Type, list: TextVars, wanted: &Wanted) -> Val<X> {
    let list = ListVars::new(f, list);
    let zero = f.mov_x_imm(0);
    let (result, done) = (f.variable(zero), f.label());
    let number = match wanted {
        Wanted::Constant(ConstantItem::Number(number)) => {
            let constant = f.constant::<X>(*number as u64);
            Some((f.variable(constant), *number == 0))
        }
        Wanted::Number(number) => Some((*number, true)),
        _ => None,
    };
    if let Some((wanted, can_be_zero)) = number {
        let by_one = f.label();
        if can_be_zero {
            // That's also in the place of nulls.
            let zero = f.constant::<X>(0);
            let one = f.constant::<X>(1);
            let is_unsure = f.select_x(wanted, Cond::Eq, zero, list.has_nulls.fixed(), zero);
            f.branch_x(is_unsure, Cond::Eq, one, by_one);
        }
        at_once(f, of, list, wanted, result);
        f.jump(done);
        f.place(by_one);
        if can_be_zero {
            for_each(f, of, list, &mut |f, number, entry| {
                let Entry::Number(value) = entry else { return };
                let place = f.add_x_imm(number, 1);
                f.set(result, place);
                f.branch_x(value, Cond::Eq, wanted, done);
            });
            let zero = f.mov_x_imm(0);
            f.set(result, zero);
        }
    } else {
        for_each(f, of, list, &mut |f, number, entry| {
            let Entry::Bytes { start, len } = entry else { return };
            let text = text_of(f, start, len);
            let place = f.add_x_imm(number, 1);
            f.set(result, place);
            let different = f.label();
            match wanted {
                Wanted::Constant(ConstantItem::Bytes(bytes)) => {
                    let is_same = equals(f, text[0], text[1], bytes.bytes());
                    f.branch_not_zero(is_same, done);
                }
                Wanted::Text(wanted) => {
                    f.branch_x(text[0], Cond::Ne, wanted[0], different);
                    branch_if_different(f, text[0], [text[1], wanted[1]], false, different);
                    f.jump(done);
                }
                _ => unreachable!("lists of texts have no numbers"),
            }
            f.place(different);
        });
        let zero = f.mov_x_imm(0);
        f.set(result, zero);
    }
    f.place(done);
    f.get(result)
}

/// 1 if `wanted op value` is true for any of its values, and 0 otherwise. Lists in lists can only be the same or not.
pub fn any(f: &mut Builder, of: Type, list: TextVars, op: Comparison, wanted: &Wanted) -> Val<X> {
    if op == Comparison::Eq {
        let place = position(f, of, list, wanted);
        return f.compare_x_imm(place, Cond::Ne, 0);
    }
    let list = ListVars::new(f, list);
    let one = f.mov_x_imm(1);
    let (result, done) = (f.variable(one), f.label());
    // Of a float, this is the number that has the same order.
    let order = |f: &mut Builder, number: Var<X>| {
        if !of.is_float() {
            return number;
        }
        let order = float_order(f, Scalar { number: number.fixed(), present: None }, of.stored());
        f.variable(order.number)
    };
    let wanted = match wanted {
        Wanted::Constant(ConstantItem::Number(number)) => {
            let number = f.constant::<X>(*number as u64);
            let number = f.variable(number);
            [order(f, number); 2]
        }
        Wanted::Constant(ConstantItem::Bytes(text)) => {
            let Bytes { first, rest } = text.text();
            [first, rest].map(|number| {
                let number = f.constant::<X>(number);
                f.variable(number)
            })
        }
        Wanted::Number(number) => [order(f, *number); 2],
        Wanted::Text(text) => *text,
    };
    for_each(f, of, list, &mut |f, _, entry| match entry {
        Entry::Null => {}
        Entry::Number(value) => {
            let value = order(f, value);
            f.branch_x(wanted[0], condition(op), value, done);
        }
        Entry::Bytes { start, len } => {
            let text = text_of(f, start, len);
            let holds = compare_with(f, op, wanted, text);
            f.branch_not_zero(holds, done);
        }
    });
    let zero = f.mov_x_imm(0);
    f.set(result, zero);
    f.place(done);
    f.get(result)
}

/// The first place with a null, or with anything else, or 0 if there's none.
pub fn first(f: &mut Builder, of: Type, list: TextVars, is_null: bool) -> Val<X> {
    let list = ListVars::new(f, list);
    let (result, done) = (f.uninitialized::<X>(), f.label());
    for_each(f, of, list, &mut |f, number, entry| if matches!(entry, Entry::Null) == is_null {
        let place = f.add_x_imm(number, 1);
        f.set(result, place);
        let one = f.constant::<X>(1);
        f.branch_not_zero(one, done);
    });
    let zero = f.mov_x_imm(0);
    f.set(result, zero);
    f.place(done);
    f.get(result)
}

/// The same for numbers, without looking at nulls.
fn at_once(f: &mut Builder, of: Type, list: ListVars, wanted: Var<X>, result: Var<X>) {
    let is_narrow = of.stored() == ColumnType::Int32;
    let width = entry_width(of);
    let entries = list.entries(f);
    let (at, left) = (f.variable(entries), f.get(list.count));
    let (left, found, done) = (f.variable(left), f.label(), f.label());
    let same: Val<B16> = if is_narrow { f.dup_4s(wanted).cast() } else { f.dup_2d(wanted).cast() };
    let (same, bits) = (f.variable(same), f.uninitialized::<X>());
    f.branch_zero(left, done);

    let next = f.place_here();
    // After the last value, there's always more that can be read.
    let values = f.ldr_q(at, 0);
    let equal: Val<B16> = if is_narrow { f.cmeq_4s(values.cast::<S4>(), same.fixed().cast()).cast() } else { f.cmeq_2d(values.cast::<D2>(), same.fixed().cast()).cast() };
    let equal = f.nibbles_16b(equal);
    let equal = f.fmov_x_d(equal);
    f.set(bits, equal);
    f.branch_not_zero(bits, found);
    let after = f.add_p_imm(at, 16);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 16 / width);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
    f.jump(done);

    f.place(found);
    // Four bits for each byte.
    let zeros = f.trailing_zeros_x(bits);
    let lane = f.lsr_x(zeros, 2 + width.ilog2() as usize);
    let before = { let entries = list.entries(f); f.distance(at, entries) };
    let before = f.lsr_x(before, width.ilog2() as usize);
    let place = f.add_x(before, lane);
    let place = f.add_x_imm(place, 1);
    let zero = f.constant::<X>(0);
    let place = f.select_x(place, Cond::BelowEq, list.count, place, zero);
    f.set(result, place);
    f.place(done);
}
