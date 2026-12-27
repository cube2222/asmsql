//! Gets values out of lists, and goes through all of them.

use super::{END_WIDTH, START, TextVars, entry_width};
use crate::{ColumnType, Type, text::text_at};
use backend::{BitRange, Builder, Cond, Mask, P, Val, Var, X};

/// How many values a list has, from the first number of its text.
pub fn count(f: &mut Builder, first: Var<X>) -> Val<X> {
    f.ubfx_x(first, BitRange { start: 32, len: 31 })
}

/// A list in generated code.
#[derive(Clone, Copy)]
pub struct ListVars {
    pub start: Var<P>,
    pub count: Var<X>,
    /// 1 if it does, and 0 otherwise.
    pub has_nulls: Var<X>,
}

impl ListVars {
    /// This is about the memory of the list, and doesn't copy anything.
    pub fn new(f: &mut Builder, list: TextVars) -> ListVars {
        let (start, count, has_nulls) = (list.start(f), count(f, list.first), f.lsr_x(list.first, 63));
        ListVars { start: f.variable(start), count: f.variable(count), has_nulls: f.variable(has_nulls) }
    }

    /// One that's inside of another one.
    pub fn at(f: &mut Builder, start: Var<P>) -> ListVars {
        let header = f.ldr_w(start, 0);
        let count = f.and_x_imm(header, Mask(BitRange { start: 0, len: 31 }));
        let has_nulls = f.lsr_x(header, 31);
        ListVars { start, count: f.variable(count), has_nulls: f.variable(has_nulls) }
    }

    /// Where the entries of its values start.
    pub fn entries(self, f: &mut Builder) -> Val<P> {
        f.add_p_imm(self.start, START)
    }

    /// Where the bits are that say which values aren't null.
    pub(super) fn bits(self, f: &mut Builder, of: Type) -> Val<P> {
        let entries = self.entries(f);
        add_entries(f, entries, self.count.fixed(), entry_width(of))
    }

    /// Where the bytes of its first text start, counted from the start of the list.
    pub fn first_byte(self, f: &mut Builder) -> Val<X> {
        first_byte(f, self.count.fixed(), self.has_nulls.fixed())
    }
}

/// The same, given how many values it has.
pub fn first_byte(f: &mut Builder, count: Val<X>, has_nulls: Val<X>) -> Val<X> {
    let after = f.add_x_imm(count, 7);
    let bytes = f.lsr_x(after, 3);
    let bytes = f.mul_x(bytes, has_nulls);
    let start = f.add_x_imm(bytes, START);
    f.add_x_lsl(start, count, END_WIDTH.ilog2() as usize)
}

/// Moves an address on by some entries.
pub fn add_entries(f: &mut Builder, start: Val<P>, count: Val<X>, width: usize) -> Val<P> {
    f.add_p_scaled(start, count, width.ilog2() as usize)
}

/// A single bit, by its number.
pub fn bit(f: &mut Builder, bits: Val<P>, number: Val<X>) -> Val<X> {
    let byte = f.lsr_x(number, 3);
    let byte = f.ldrb_at(bits, byte);
    let in_byte = f.and_x_imm(number, Mask(BitRange { start: 0, len: 3 }));
    let byte = f.lsr_x_by(byte, in_byte);
    f.and_x_imm(byte, Mask(BitRange { start: 0, len: 1 }))
}

/// The number of a value from its place, both counted from 0 here, and 1 if there's something at this place, or 0. The number is 0 if there isn't.
fn number_of(f: &mut Builder, count: Val<X>, place: Val<X>) -> [Val<X>; 2] {
    let zero = f.constant::<X>(0);
    // Place 0 becomes -1, which is a very large number without a sign, and so is everything before the start.
    let (from_start, from_end) = (f.sub_x_imm(place, 1), f.add_x(count, place));
    let number = f.select_x(place, Cond::Lt, zero, from_end, from_start);
    let is_there = f.compare_x(number, Cond::Below, count);
    [f.select_x(number, Cond::Below, count, number, zero), is_there]
}

/// 1 if there's a value at a place that isn't null, and 0 otherwise.
pub fn has(f: &mut Builder, of: Type, list: TextVars, place: Val<X>) -> Val<X> {
    let count = count(f, list.first);
    let [number, is_there] = number_of(f, count, place);
    let (result, done) = (f.variable(is_there), f.label());
    let has_nulls = f.lsr_x(list.first, 63);
    f.branch_zero(has_nulls, done);
    let start = list.start(f);
    let entries = f.add_p_imm(start, START);
    let bits = add_entries(f, entries, count, entry_width(of));
    let bit = bit(f, bits, number);
    let is_there = f.and_x(result, bit);
    f.set(result, is_there);
    f.place(done);
    f.get(result)
}

/// The number at a place, or 0 if there's none.
pub fn number(f: &mut Builder, of: Type, list: TextVars, place: Val<X>) -> Val<X> {
    let (start, count) = (list.start(f), count(f, list.first));
    let [number, is_there] = number_of(f, count, place);
    // An empty list has 0 after it.
    let entries = f.add_p_imm(start, START);
    let entry = add_entries(f, entries, number, entry_width(of));
    let value = load(f, of, entry);
    let zero = f.constant::<X>(0);
    f.select_x(is_there, Cond::Ne, zero, value, zero)
}

/// The number of an entry.
pub fn load(f: &mut Builder, of: Type, entry: Val<P>) -> Val<X> {
    match of.stored() {
        ColumnType::Int32 => f.ldrsw(entry, 0),
        ColumnType::Int64 => f.ldr_x(entry, 0),
        ColumnType::Text => f.ldr_w(entry, 0),
    }
}

/// The text at a place, or the list. It's empty if there's none. This is a part of the list itself.
pub fn text(f: &mut Builder, list: TextVars, place: Val<X>) -> [Val<X>; 2] {
    let (start, count) = (list.start(f), count(f, list.first));
    let [number, is_there] = number_of(f, count, place);
    let zero = f.constant::<X>(0);
    // Right before the first entry is how many there are, and right before all others where the text before ends.
    let entry = add_entries(f, start, number, END_WIDTH);
    let (before, end) = (f.ldr_w(entry, 0), f.ldr_w(entry, END_WIDTH));
    let has_nulls = f.lsr_x(list.first, 63);
    let first = first_byte(f, count, has_nulls);
    let from = f.select_x(number, Cond::Eq, zero, first, before);
    let from = f.select_x(is_there, Cond::Ne, zero, from, zero);
    let end = f.select_x(is_there, Cond::Ne, zero, end, zero);
    let len = f.sub_x(end, from);
    let address = f.add_p(start, from);
    text_at(f, len, address)
}

/// A value of a list that generated code goes through.
#[derive(Clone, Copy)]
pub enum Entry {
    Null,
    Number(Var<X>),
    /// Of a text, or of a list.
    Bytes { start: Var<P>, len: Var<X> },
}

/// Goes through the values of a list. `emit` is called twice: for what happens with a null, and with any other value. It also gets the number of the value, and
/// may jump out of the loop. This starts new blocks.
pub fn for_each(f: &mut Builder, of: Type, list: ListVars, emit: &mut dyn FnMut(&mut Builder, Var<X>, Entry)) {
    let is_text = of.stored() == ColumnType::Text;
    let (zero, entries, bits) = (f.mov_x_imm(0), list.entries(f), list.bits(f, of));
    let (number, entry, bits, end) = (f.variable(zero), f.variable(entries), f.variable(bits), f.uninitialized::<X>());
    let before = is_text.then(|| {
        let first = list.first_byte(f);
        f.variable(first)
    });
    let (is_there, after, done) = (f.label(), f.label(), f.label());
    f.branch_zero(list.count, done);

    let next = f.place_here();
    let value = load(f, of, entry.fixed());
    f.set(end, value);
    f.branch_zero(list.has_nulls, is_there);
    let bit = bit(f, bits.fixed(), number.fixed());
    f.branch_not_zero(bit, is_there);
    emit(f, number, Entry::Null);
    f.jump(after);

    f.place(is_there);
    if let Some(before) = before {
        let (start, len) = (f.add_p(list.start, before), f.sub_x(end, before));
        let (start, len) = (f.variable(start), f.variable(len));
        emit(f, number, Entry::Bytes { start, len });
    } else {
        emit(f, number, Entry::Number(end));
    }

    f.place(after);
    if let Some(before) = before {
        let end = f.get(end);
        f.set(before, end);
    }
    let following = f.add_p_imm(entry, entry_width(of));
    f.set(entry, following);
    let more = f.add_x_imm(number, 1);
    f.set(number, more);
    f.branch_x(number, Cond::Below, list.count, next);
    f.place(done);
}

/// The two numbers of a text in a list.
pub fn text_of(f: &mut Builder, start: Var<P>, len: Var<X>) -> [Var<X>; 2] {
    let numbers = text_at(f, len.fixed(), start.fixed());
    numbers.map(|number| f.variable(number))
}
