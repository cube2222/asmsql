//! Lists in another order: sorted, without values that are there twice, or only some of the values.
//!
//! Nearly all lists are short, so this sorts by merging. Numbers first become ones whose order is the one of the list. Then each 4 of them are sorted without any branches, and
//! runs of 4, 8, 16 and so on are merged from both ends at once:
//!
//! ```text
//! 5 1 4 2 | 8 3 7 6  →  1 2 4 5 | 3 6 7 8  →  1 2 3 4 → ← 5 6 7 8
//! ```
//!
//! Texts are sorted by their first 8 bytes, next to their places in the list. Only if these are the same, the texts themselves are compared.

use super::{Item, List, ListVars, TextVars, fold::scalar_order, list_of, look::{Entry, bit, for_each, load}, make::add_bit, order_of};
use crate::{ColumnType, Type, generate::branch_if_different, text::{compare_texts, length, text_at}};
use backend::{Builder, Cond, Label, P, Val, Var, X};
use kernels::generate::{copy::copy, lists::{END_WIDTH, START, add_entries, entry_width, finish, first_byte, header}};
use std::array::from_fn;

/// How a list is sorted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ListOrder {
    pub descending: bool,
    pub nulls_first: bool,
    /// Whether each value is only there once, and null isn't.
    pub is_distinct: bool,
    /// Whether the result has the places of the values instead of the values themselves, counted from 1.
    pub of_places: bool,
}

impl ListOrder {
    /// Each value once, and no nulls.
    pub const DISTINCT: ListOrder = ListOrder { descending: false, nulls_first: false, is_distinct: true, of_places: false };
}

/// How many numbers are sorted at once.
const FEW: usize = 4;
const WORD: usize = 8;

/// What's sorted if it isn't just a number: the number, and the place of the value in the list, counted from 0.
const PAIR: usize = 2 * WORD;

/// Between a list and what's after it for a while, because the bytes of texts are copied in larger pieces.
pub const ROOM: usize = 64;

/// A simple version.
pub fn simple(list: List, order: ListOrder) -> Vec<u8> {
    let mut items: Vec<(usize, Option<Item>)> = list.iter().enumerate().filter(|(_, item)| item.is_some() || !order.is_distinct).collect();
    items.sort_by(|(_, a), (_, b)| match (a, b) {
        (Some(a), Some(b)) => if order.descending { order_of(*b, *a, list.of) } else { order_of(*a, *b, list.of) },
        _ => if order.nulls_first { a.is_some() as i64 - b.is_some() as i64 } else { b.is_some() as i64 - a.is_some() as i64 },
    }.cmp(&0));
    if order.is_distinct {
        items.dedup_by_key(|(_, item)| *item);
    }
    if order.of_places {
        return list_of(Type::Int64, &items.iter().map(|(number, _)| Some(Item::Number(*number as i64 + 1))).collect::<Vec<_>>());
    }
    list_of(list.of, &items.into_iter().map(|(_, item)| item).collect::<Vec<_>>())
}

/// The values at some places, which are numbers from 1 on. All others are null.
pub fn simple_pick(list: List, places: impl Iterator<Item = i64>) -> Vec<u8> {
    list_of(list.of, &places.map(|place| usize::try_from(place - 1).ok().filter(|number| *number < list.len()).and_then(|number| list.get(number))).collect::<Vec<_>>())
}

/// The size of what's sorted.
fn element(of: Type, order: ListOrder) -> usize {
    if of.is_text() || order.of_places { PAIR } else { WORD }
}

/// How many bytes are needed for the list and for what's sorted, from how many the list has.
pub fn longest(of: Type, len: usize, order: ListOrder) -> usize {
    let count = len / entry_width(of);
    let result = if order.of_places { START + count * WORD } else { len.max(START) };
    // There are two copies of what's sorted, and room for filling up the last few.
    result + ROOM + 2 * (count + FEW) * element(of, order)
}

/// The same for turning a list around.
pub fn longest_turned(of: Type, len: usize) -> usize {
    len.max(START) + ROOM + len / entry_width(of) * WORD
}

/// Writes the sorted list to `strings`, which moves on. This starts new blocks.
pub fn emit(f: &mut Builder, of: Type, text: TextVars, order: ListOrder, strings: Var<P>) -> [Val<X>; 2] {
    let list = ListVars::new(f, text);
    let size = element(of, order);
    // What's sorted comes after the longest list that there could be.
    let longest = if order.of_places { f.lsl_x(list.count, WORD.ilog2() as usize) } else { length(f, text.first) };
    let elements = f.add_p(strings, longest);
    let elements = f.add_p_imm(elements, ROOM);
    let (elements, end) = (f.variable(elements), f.variable(elements));
    for_each(f, of, list, &mut |f, number, entry| {
        let key = match entry {
            Entry::Null => return,
            Entry::Number(value) => scalar_order(f, of, value.fixed()),
            Entry::Bytes { start, len } => prefix(f, start, len),
        };
        let key = turned(f, key, order.descending);
        if size == PAIR { f.stp_x(key, number, end, 0) } else { f.str_x(key, end, 0) }
        advance(f, end, size);
    });
    let count = f.distance(end, elements);
    let bytes = f.variable(count);
    let spare = add_entries(f, elements.fixed(), list.count.fixed(), WORD);
    let spare = if size == PAIR { add_entries(f, spare, list.count.fixed(), WORD) } else { spare };
    let spare = f.add_p_imm(spare, FEW * size);
    let spare = f.variable(spare);

    if size == WORD {
        let sorted = sort_numbers(f, elements, bytes, spare);
        if order.is_distinct {
            drop_repeated(f, sorted, bytes, WORD, &|_, _, _, _| {});
        }
        return write_numbers(f, of, list, order, sorted, bytes, strings);
    }
    let texts = |f: &mut Builder, numbers: [Var<X>; 2]| numbers.map(|number| text_with(f, list, number));
    let sorted = sort_pairs(f, elements, bytes, spare, &|f, a, b, is_after| {
        // Numbers that are the same stay in their order.
        if of.is_text() {
            let [a, b] = texts(f, [a, b]);
            let (comparison, zero) = (compare_texts(f, a, b), f.constant::<X>(0));
            f.branch_x(comparison, if order.descending { Cond::Lt } else { Cond::Gt }, zero, is_after);
        }
    });
    if order.is_distinct {
        drop_repeated(f, sorted, bytes, PAIR, &|f, a, b, is_different| {
            if of.is_text() {
                let [a, b] = texts(f, [a, b]);
                f.branch_x(a[0], Cond::Ne, b[0], is_different);
                branch_if_different(f, a[0], [a[1], b[1]], false, is_different);
            }
        });
    }

    // Only the places are left, together with those of nulls.
    let (moved, zero) = (f.distance(sorted, elements), f.constant::<X>(0));
    let places = f.select_p(moved, Cond::Eq, zero, spare.fixed(), elements.fixed());
    let (places, to) = (f.variable(places), f.variable(places));
    let nulls = |f: &mut Builder| {
        let done = f.label();
        f.branch_zero(list.has_nulls, done);
        for_each(f, of, list, &mut |f, number, entry| if let Entry::Null = entry {
            f.str_x(number, to, 0);
            advance(f, to, WORD);
        });
        f.place(done);
    };
    if order.nulls_first && !order.is_distinct {
        nulls(f);
    }
    let end = f.add_p(sorted, bytes);
    let (at, end, done) = (f.get(sorted), f.variable(end), f.label());
    let at = f.variable(at);
    let next = f.place_here();
    f.branch_p(at, Cond::AboveEq, end, done);
    let place = f.ldr_x(at, WORD);
    f.str_x(place, to, 0);
    advance(f, to, WORD);
    advance(f, at, PAIR);
    f.jump(next);
    f.place(done);
    if !order.nulls_first && !order.is_distinct {
        nulls(f);
    }
    let count = f.distance(to, places);
    let count = f.lsr_x(count, WORD.ilog2() as usize);
    let count = f.variable(count);
    if !order.of_places {
        return pick(f, of, list, places, count, strings);
    }
    f.str_w(count, strings, 0);
    each(f, count, &mut |f, number| {
        let (place, to) = (f.ldr_x_at(places, number), f.add_p_imm(strings, START));
        let (place, to) = (f.add_x_imm(place, 1), add_entries(f, to, number.fixed(), WORD));
        f.str_x(place, to, 0);
    });
    let len = f.lsl_x(count, WORD.ilog2() as usize);
    let len = f.add_x_imm(len, START);
    finish(f, count.fixed(), len, strings)
}

/// The list with its last value first.
pub fn emit_turned(f: &mut Builder, of: Type, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let list = ListVars::new(f, text);
    let len = length(f, text.first);
    let places = f.add_p(strings, len);
    let places = f.add_p_imm(places, ROOM);
    let places = f.variable(places);
    each(f, list.count, &mut |f, number| {
        let last = f.sub_x_imm(list.count, 1);
        let (other, to) = (f.sub_x(last, number), add_entries(f, places.fixed(), number.fixed(), WORD));
        f.str_x(other, to, 0);
    });
    pick(f, of, list, places, list.count, strings)
}

/// Emits a loop over all numbers below another one. This starts new blocks.
fn each(f: &mut Builder, count: Var<X>, emit: &mut dyn FnMut(&mut Builder, Var<X>)) {
    let (zero, done) = (f.mov_x_imm(0), f.label());
    let number = f.variable(zero);
    f.branch_zero(count, done);
    let next = f.place_here();
    emit(f, number);
    let more = f.add_x_imm(number, 1);
    f.set(number, more);
    f.branch_x(number, Cond::Below, count, next);
    f.place(done);
}

fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let after = f.add_p_imm(pointer, by);
    f.set(pointer, after);
}

/// Numbers in the opposite order, if that's needed. That's also the way back.
fn turned(f: &mut Builder, key: Val<X>, descending: bool) -> Val<X> {
    let all = f.constant::<X>(u64::MAX);
    if descending { f.eor_x(key, all) } else { key }
}

/// The first 8 bytes of a text, as a number with the same order.
fn prefix(f: &mut Builder, start: Var<P>, len: Var<X>) -> Val<X> {
    let bytes = f.ldr_x(start, 0);
    let number = f.rev_x(bytes);
    // What comes after the text isn't part of it. Without any bytes, that's everything.
    let (eight, zero) = (f.constant::<X>(8), f.constant::<X>(0));
    let missing = f.sub_or_zero_x(eight, len);
    let bits = f.lsl_x(missing, 3);
    let all = f.constant::<X>(u64::MAX);
    let inside = f.lsl_x_by(all, bits);
    let number = f.and_x(number, inside);
    let number = f.select_x(len, Cond::Eq, zero, zero, number);
    let sign = f.constant::<X>(1 << 63);
    f.eor_x(number, sign)
}

/// Where a text of a list starts and ends, counted from the start of the list.
fn ends_of(f: &mut Builder, list: ListVars, number: Val<X>) -> [Val<X>; 2] {
    // Right before the first entry is how many there are, and right before all others where the text before ends.
    let entry = add_entries(f, list.start.fixed(), number, END_WIDTH);
    let (before, end) = (f.ldr_w(entry, 0), f.ldr_w(entry, END_WIDTH));
    let (first, zero) = (list.first_byte(f), f.constant::<X>(0));
    [f.select_x(number, Cond::Eq, zero, first, before), end]
}

/// A text by its number, counted from 0.
pub fn text_with(f: &mut Builder, list: ListVars, number: Var<X>) -> [Var<X>; 2] {
    let [start, end] = ends_of(f, list, number.fixed());
    let (len, start) = (f.sub_x(end, start), f.add_p(list.start, start));
    text_at(f, len, start).map(|number| f.variable(number))
}

/// Sorts numbers, given how many bytes they have, and returns where they are afterwards. `spare` has as much room as they need, and both have room for [`FEW`] more. This starts
/// new blocks.
fn sort_numbers(f: &mut Builder, numbers: Var<P>, bytes: Var<X>, spare: Var<P>) -> Var<P> {
    let (from, to, done) = (f.get(numbers), f.get(spare), f.label());
    let (from, to) = (f.variable(from), f.variable(to));
    f.branch_x_imm(bytes, Cond::BelowEq, WORD, done);
    let end = f.add_p(from, bytes);
    // The last few are filled up with the largest number, which stays at the end.
    let largest = f.constant::<X>(i64::MAX as u64);
    (0..FEW - 1).for_each(|i| f.str_x(largest, end, i * WORD));
    let (end, at) = (f.variable(end), f.get(from));
    let at = f.variable(at);
    let next = f.place_here();
    let mut few: [Val<X>; FEW] = from_fn(|i| f.ldr_x(at, i * WORD));
    for (low, high) in [(0, 1), (2, 3), (0, 2), (1, 3), (1, 2)] {
        let (a, b) = (few[low], few[high]);
        few[low] = f.select_x(a, Cond::Le, b, a, b);
        few[high] = f.select_x(a, Cond::Le, b, b, a);
    }
    few.into_iter().enumerate().for_each(|(i, number)| f.str_x(number, at, i * WORD));
    advance(f, at, FEW * WORD);
    f.branch_p(at, Cond::Below, end, next);

    let is_after = &mut |f: &mut Builder, [left, right]: [Var<P>; 2], from_right| {
        let (a, b) = (f.ldr_x(left, 0), f.ldr_x(right, 0));
        f.branch_x(a, Cond::Gt, b, from_right);
    };
    merge_runs(f, [from, to], bytes, [FEW, WORD], Some(&mut merge_same_lengths), is_after);
    f.place(done);
    from
}

/// Merges two runs with the same length. After as many steps as each of them has numbers, with one from the front and one from the back in each, everything is written, and
/// none of the four places can have gone too far.
fn merge_same_lengths(f: &mut Builder, [left, right]: [Var<P>; 2], run: Var<X>, out: Var<P>) {
    const SHIFT: usize = WORD.ilog2() as usize;
    let (left_last, right_last) = (f.sub_p_imm(right, WORD), f.add_p(right, run));
    let right_last = f.sub_p_imm(right_last, WORD);
    let out_last = f.add_p_scaled(out, run, 1);
    let out_last = f.sub_p_imm(out_last, WORD);
    let [left_last, right_last, out_last] = [left_last, right_last, out_last].map(|pointer| f.variable(pointer));
    let steps = f.lsr_x(run, SHIFT);
    let steps = f.variable(steps);

    let next = f.place_here();
    let one = f.constant::<X>(1);
    let (a, b) = (f.ldr_x(left, 0), f.ldr_x(right, 0));
    let (is_left, smaller) = (f.compare_x(a, Cond::Le, b), f.select_x(a, Cond::Le, b, a, b));
    f.str_x(smaller, out, 0);
    let is_right = f.eor_x(is_left, one);
    for (pointer, by) in [(left, is_left), (right, is_right)] {
        let after = f.add_p_scaled(pointer, by, SHIFT);
        f.set(pointer, after);
    }
    let (a, b) = (f.ldr_x(left_last, 0), f.ldr_x(right_last, 0));
    let (is_left, larger) = (f.compare_x(a, Cond::Gt, b), f.select_x(a, Cond::Gt, b, a, b));
    f.str_x(larger, out_last, 0);
    let is_right = f.eor_x(is_left, one);
    for (pointer, by) in [(left_last, is_left), (right_last, is_right)] {
        let by = f.lsl_x(by, SHIFT);
        let after = f.sub_p(pointer, by);
        f.set(pointer, after);
    }
    advance(f, out, WORD);
    let before = f.sub_p_imm(out_last, WORD);
    f.set(out_last, before);
    let fewer = f.sub_x_imm(steps, 1);
    f.set(steps, fewer);
    f.branch_not_zero(steps, next);
    let after = f.add_p(out, run);
    f.set(out, after);
}

/// The same for numbers that have something else next to them. If two of them are the same, `compare` gets what's next to both, and jumps if the first one belongs after the
/// second one.
fn sort_pairs(f: &mut Builder, pairs: Var<P>, bytes: Var<X>, spare: Var<P>, compare: &dyn Fn(&mut Builder, Var<X>, Var<X>, Label)) -> Var<P> {
    let (from, to, done) = (f.get(pairs), f.get(spare), f.label());
    let (from, to) = (f.variable(from), f.variable(to));
    f.branch_x_imm(bytes, Cond::BelowEq, PAIR, done);
    merge_runs(f, [from, to], bytes, [1, PAIR], None, &mut |f, [left, right], from_right| {
        let ((a, first), (b, second)) = (f.ldp_x(left, 0), f.ldp_x(right, 0));
        let [a, b, first, second] = [a, b, first, second].map(|number| f.variable(number));
        f.branch_x(a, Cond::Gt, b, from_right);
        let is_before = f.label();
        f.branch_x(a, Cond::Ne, b, is_before);
        compare(f, first, second, from_right);
        f.place(is_before);
    });
    f.place(done);
    from
}

/// Merges two runs that have this many bytes each, and moves the last pointer on by all of them.
type MergeSameLengths<'a> = &'a mut dyn FnMut(&mut Builder, [Var<P>; 2], Var<X>, Var<P>);

/// Merges runs that are sorted, until only one is left, which starts at the first pointer in the end. At first, each of them has `count` elements with this size. `is_after`
/// jumps if the first element of the left run belongs after the first one of the right run.
fn merge_runs(f: &mut Builder, [from, to]: [Var<P>; 2], bytes: Var<X>, [count, size]: [usize; 2], mut same_lengths: Option<MergeSameLengths>, is_after: &mut dyn FnMut(&mut Builder, [Var<P>; 2], Label)) {
    let run = f.mov_x_imm(count * size);
    let run = f.variable(run);
    let copy_element = |f: &mut Builder, from: Var<P>, to: Var<P>| {
        if size == PAIR {
            let pair = f.ldr_q(from, 0);
            f.str_q(pair, to, 0);
        } else {
            let number = f.ldr_x(from, 0);
            f.str_x(number, to, 0);
        }
        advance(f, from, size);
        advance(f, to, size);
    };
    let done = f.label();
    let next_round = f.place_here();
    f.branch_x(run, Cond::AboveEq, bytes, done);
    let (left, out, end) = (f.get(from), f.get(to), f.add_p(from, bytes));
    let [left, out, end] = [left, out, end].map(|pointer| f.variable(pointer));
    let [right, middle, stop] = from_fn(|_| f.uninitialized::<P>());

    let (last, by_one) = (f.label(), f.label());
    let next_pair = f.place_here();
    let rest = f.distance(end, left);
    f.branch_x(rest, Cond::BelowEq, run, last);
    let start = f.add_p(left, run);
    f.set(right, start);
    f.set(middle, start);
    let after = f.add_p(start, run);
    let (room, zero) = (f.distance(end, after), f.constant::<X>(0));
    let after = f.select_p(room, Cond::Gt, zero, after, end.fixed());
    f.set(stop, after);
    if let Some(merge) = &mut same_lengths {
        let len = f.distance(after, start);
        f.branch_x(len, Cond::Ne, run, by_one);
        merge(f, [left, right], run, out);
        let after = f.get(stop);
        f.set(left, after);
        f.jump(next_pair);
    }

    f.place(by_one);
    let (from_right, rest_of_left, rest_of_right, merged) = (f.label(), f.label(), f.label(), f.label());
    let next = f.place_here();
    is_after(f, [left, right], from_right);
    copy_element(f, left, out);
    f.branch_p(left, Cond::Below, middle, next);
    f.jump(rest_of_right);
    f.place(from_right);
    copy_element(f, right, out);
    f.branch_p(right, Cond::Below, stop, next);
    f.place(rest_of_left);
    copy_element(f, left, out);
    f.branch_p(left, Cond::Below, middle, rest_of_left);
    f.jump(merged);
    f.place(rest_of_right);
    copy_element(f, right, out);
    f.branch_p(right, Cond::Below, stop, rest_of_right);
    f.place(merged);
    let after = f.get(stop);
    f.set(left, after);
    f.jump(next_pair);

    // The last run has none to be merged with.
    f.place(last);
    let swap = f.label();
    f.branch_p(left, Cond::AboveEq, end, swap);
    copy_element(f, left, out);
    f.jump(last);
    f.place(swap);
    let (old_from, old_to) = (f.get(from), f.get(to));
    f.set(from, old_to);
    f.set(to, old_from);
    let twice = f.lsl_x(run, 1);
    f.set(run, twice);
    f.jump(next_round);
    f.place(done);
}

/// Leaves out elements that are the same as the one before. `compare` gets what's next to two numbers that are the same, and jumps if they are still different.
fn drop_repeated(f: &mut Builder, sorted: Var<P>, bytes: Var<X>, size: usize, compare: &dyn Fn(&mut Builder, Var<X>, Var<X>, Label)) {
    let done = f.label();
    f.branch_x_imm(bytes, Cond::BelowEq, size, done);
    let (end, last) = (f.add_p(sorted, bytes), f.get(sorted));
    let (end, last, at) = (f.variable(end), f.variable(last), f.add_p_imm(sorted, size));
    let at = f.variable(at);
    let (is_different, is_same) = (f.label(), f.label());
    let next = f.place_here();
    let (a, b) = (f.ldr_x(last, 0), f.ldr_x(at, 0));
    let next_to = (size == PAIR).then(|| [last, at].map(|element| {
        let number = f.ldr_x(element, WORD);
        f.variable(number)
    }));
    f.branch_x(a, Cond::Ne, b, is_different);
    if let Some([a, b]) = next_to {
        compare(f, a, b, is_different);
    }
    f.jump(is_same);
    f.place(is_different);
    advance(f, last, size);
    if size == PAIR {
        let element = f.ldr_q(at, 0);
        f.str_q(element, last, 0);
    } else {
        let element = f.ldr_x(at, 0);
        f.str_x(element, last, 0);
    }
    f.place(is_same);
    advance(f, at, size);
    f.branch_p(at, Cond::Below, end, next);
    let left = f.distance(last, sorted);
    let left = f.add_x_imm(left, size);
    f.set(bytes, left);
    f.place(done);
}

/// Writes a list of sorted numbers, and of the nulls that the old one had.
fn write_numbers(f: &mut Builder, of: Type, list: ListVars, order: ListOrder, sorted: Var<P>, bytes: Var<X>, strings: Var<P>) -> [Val<X>; 2] {
    let width = entry_width(of);
    let (count, zero) = (f.lsr_x(bytes, WORD.ilog2() as usize), f.constant::<X>(0));
    let count = f.variable(count);
    let nulls = if order.is_distinct { zero } else { f.sub_x(list.count, count) };
    let nulls = f.variable(nulls);
    let start = f.add_p_imm(strings, START);
    let start = f.variable(start);
    let entry = |f: &mut Builder, number: Val<X>, value: Val<X>| {
        let to = add_entries(f, start.fixed(), number, width);
        if width == WORD { f.str_x(value, to, 0) } else { f.str_w(value, to, 0) }
    };
    each(f, count, &mut |f, number| {
        let value = f.ldr_x_at(sorted, number);
        let value = turned(f, value, order.descending);
        let value = scalar_order(f, of, value);
        let number = if order.nulls_first { f.add_x(number, nulls) } else { number.fixed() };
        entry(f, number, value);
    });
    let done = f.label();
    let (total, has_nulls) = (f.add_x(count, nulls), f.compare_x_imm(nulls, Cond::Ne, 0));
    let (total, has_nulls) = (f.variable(total), f.variable(has_nulls));
    let entries = f.lsl_x(total, width.ilog2() as usize);
    let len = f.add_x_imm(entries, START);
    let len = f.variable(len);
    f.branch_zero(nulls, done);
    each(f, nulls, &mut |f, number| {
        let zero = f.constant::<X>(0);
        let number = if order.nulls_first { number.fixed() } else { f.add_x(number, count) };
        entry(f, number, zero);
    });
    let bits = add_entries(f, start.fixed(), total.fixed(), width);
    let (bits, zero) = (f.variable(bits), f.mov_x_imm(0));
    let (byte, number) = (f.variable(zero), f.variable(zero));
    let next = f.place_here();
    let is_there = if order.nulls_first { f.compare_x(number, Cond::AboveEq, nulls) } else { f.compare_x(number, Cond::Below, count) };
    add_bit(f, bits, byte, number, is_there);
    f.branch_x(number, Cond::Below, total, next);
    let more = f.add_x_imm(total, 7);
    let more = f.lsr_x(more, 3);
    let all = f.add_x(len, more);
    f.set(len, all);
    f.place(done);
    let header = header(f, total.fixed(), has_nulls.fixed());
    f.str_w(header, strings, 0);
    finish(f, header, len.fixed(), strings)
}

/// Writes a list with the values that have some numbers in another list, counted from 0. If there's none with a number, it's null. This starts new blocks.
pub fn pick(f: &mut Builder, of: Type, list: ListVars, numbers: Var<P>, count: Var<X>, strings: Var<P>) -> [Val<X>; 2] {
    let (width, is_text) = (entry_width(of), of.stored() == ColumnType::Text);
    let zero = f.mov_x_imm(0);
    let has_nulls = f.variable(zero);
    let bits = list.bits(f, of);
    let bits = f.variable(bits);
    // 1 if there's a value that isn't null. Numbers that are too large never look into the list.
    let is_there = |f: &mut Builder, number: Var<X>| {
        let number = f.ldr_x_at(numbers, number);
        let zero = f.constant::<X>(0);
        let (is_inside, inside) = (f.compare_x(number, Cond::Below, list.count), f.select_x(number, Cond::Below, list.count, number, zero));
        let (bit, one) = (bit(f, bits.fixed(), inside), f.constant::<X>(1));
        let bit = f.select_x(list.has_nulls, Cond::Ne, zero, bit, one);
        (f.and_x(bit, is_inside), inside)
    };
    let start = f.add_p_imm(strings, START);
    let new_bits = add_entries(f, start, count.fixed(), width);
    let (start, new_bits, known) = (f.variable(start), f.variable(new_bits), f.label());
    each(f, count, &mut |f, number| {
        let (is_there, _) = is_there(f, number);
        let one = f.constant::<X>(1);
        let is_null = f.eor_x(is_there, one);
        let any = f.orr_x(has_nulls, is_null);
        f.set(has_nulls, any);
    });
    f.branch_zero(has_nulls, known);
    let zero = f.mov_x_imm(0);
    let (byte, number) = (f.variable(zero), f.variable(zero));
    let next = f.place_here();
    let (bit, _) = is_there(f, number);
    add_bit(f, new_bits, byte, number, bit);
    f.branch_x(number, Cond::Below, count, next);
    f.place(known);

    let header = header(f, count.fixed(), has_nulls.fixed());
    f.str_w(header, strings, 0);
    let header = f.variable(header);
    let end = first_byte(f, count.fixed(), has_nulls.fixed());
    let end = if is_text { end } else {
        // That's about entries with 4 bytes.
        let more = f.lsl_x(count, width.ilog2() as usize);
        let less = f.lsl_x(count, END_WIDTH.ilog2() as usize);
        let more = f.sub_x(more, less);
        f.add_x(end, more)
    };
    let end = f.variable(end);
    each(f, count, &mut |f, number| {
        let (is_there, inside) = is_there(f, number);
        let (zero, to) = (f.constant::<X>(0), add_entries(f, start.fixed(), number.fixed(), width));
        if !is_text {
            let entries = list.entries(f);
            let entry = add_entries(f, entries, inside, width);
            let value = load(f, of, entry);
            let value = f.select_x(is_there, Cond::Ne, zero, value, zero);
            return if width == WORD { f.str_x(value, to, 0) } else { f.str_w(value, to, 0) };
        }
        let [from, old_end] = ends_of(f, list, inside);
        let len = f.sub_x(old_end, from);
        let len = f.select_x(is_there, Cond::Ne, zero, len, zero);
        let (from, there) = (f.add_p(list.start, from), f.add_p(strings, end));
        let after = f.add_x(end, len);
        f.set(end, after);
        f.str_w(after, to, 0);
        copy(f, from, there, len);
    });
    finish(f, header.fixed(), end.fixed(), strings)
}

/// The place of a value that comes most often, or 0 if there's none. The same values have to be next to each other. This starts new blocks.
pub fn longest_run(f: &mut Builder, of: Type, text: TextVars) -> Val<X> {
    let list = ListVars::new(f, text);
    let zero = f.mov_x_imm(0);
    // How many are the same as the last one so far, how many the best one has, its place, and the last value, or its number if it's a text.
    let [run, most, place, last] = from_fn(|_| f.variable(zero));
    for_each(f, of, list, &mut |f, number, entry| {
        let this = match entry {
            Entry::Null => return,
            Entry::Number(value) => value,
            Entry::Bytes { .. } => number,
        };
        let (is_other, is_same) = (f.label(), f.label());
        let before = f.get(last);
        let before = f.variable(before);
        let this = f.get(this);
        f.set(last, this);
        f.branch_zero(run, is_same);
        if let Entry::Bytes { start, len } = entry {
            let own = text_at(f, len.fixed(), start.fixed()).map(|half| f.variable(half));
            let before = text_with(f, list, before);
            f.branch_x(own[0], Cond::Ne, before[0], is_other);
            branch_if_different(f, own[0], [own[1], before[1]], false, is_other);
        } else {
            f.branch_x(last, Cond::Ne, before, is_other);
        }
        f.jump(is_same);
        f.place(is_other);
        let zero = f.mov_x_imm(0);
        f.set(run, zero);
        f.place(is_same);
        let more = f.add_x_imm(run, 1);
        f.set(run, more);
        let here = f.add_x_imm(number, 1);
        let better = f.select_x(run, Cond::Above, most, here, place.fixed());
        let best = f.select_x(run, Cond::Above, most, run, most);
        f.set(place, better);
        f.set(most, best);
    });
    f.get(place)
}

pub fn simple_longest_run(list: List) -> i64 {
    let (mut run, mut most, mut place, mut last) = (0, 0, 0, None);
    for (number, item) in list.iter().enumerate().filter(|(_, item)| item.is_some()) {
        run = if last == item { run + 1 } else { 1 };
        last = item;
        if run > most {
            (most, place) = (run, number as i64 + 1);
        }
    }
    place
}

/// The first values of a list, so that there are `count` of them. If there aren't enough, all others are null. If it `fills`, the last value isn't one of them, but takes the
/// place of those that are missing. The list goes to `strings`, which moves on.
pub fn resize(f: &mut Builder, of: Type, text: TextVars, count: Val<X>, fills: bool, strings: Var<P>) -> [Val<X>; 2] {
    let list = ListVars::new(f, text);
    let zero = f.constant::<X>(0);
    let count = f.select_x(count, Cond::Gt, zero, count, zero);
    let count = f.variable(count);
    // Each value takes at most 9 bytes, and those of a text.
    let entries = f.add_x_lsl(count, count, WORD.ilog2() as usize);
    let len = length(f, text.first);
    let bytes = if fills { f.madd_x(count, len, len) } else { len };
    let numbers = f.add_x(entries, bytes);
    let numbers = f.add_p(strings, numbers);
    let numbers = f.add_p_imm(numbers, ROOM);
    let numbers = f.variable(numbers);
    each(f, count, &mut |f, number| {
        let last = f.sub_x_imm(list.count, 1);
        let there = if fills { f.select_x(number, Cond::Below, last, number.fixed(), last) } else { number.fixed() };
        let to = add_entries(f, numbers.fixed(), number.fixed(), WORD);
        f.str_x(there, to, 0);
    });
    pick(f, of, list, numbers, count, strings)
}

/// The most bytes that this needs, from how many the list has.
pub fn longest_resized(len: usize, count: i64, fills: bool) -> usize {
    let count = count.max(0) as usize;
    let bytes = if fills { count.saturating_mul(len).saturating_add(len) } else { len };
    count.saturating_mul(1 + 2 * WORD).saturating_add(bytes).saturating_add(ROOM)
}

pub fn simple_resize(list: List, count: i64, fills: bool) -> Vec<u8> {
    let last = list.len() as i64;
    simple_pick(list, (1..=count.max(0)).map(|place| if fills { place.min(last) } else { place }))
}
