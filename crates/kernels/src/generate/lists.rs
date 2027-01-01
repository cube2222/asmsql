//! Makes lists from the values of a column that come right after each other, as they do in Parquet files:
//!
//! ```text
//! values: 7 8 9 .     from: 0 2 3     to: 2 3 4     →     [7, 8]   [9]   []
//! ```
//!
//! An empty list and one that's null have a place among the values as well, with a [level](crate::levels) that says so.

//! How lists are stored is in `compiler/src/text/list.rs`.

use super::texts::{NEW_TEXT_SLACK, NewString, TextVars, numbers_at};
use backend::{BitRange, Builder, Cond, D2, Function, Mask, P, Q, S4, Val, Var, X};
use extension::{Bytes, ColumnType, SHORT_TEXT, Type};
use std::{array::from_fn, mem::offset_of};

/// If it's set, there are nulls.
pub const HAS_NULLS: u32 = 1 << 31;

/// What kernels can write after the last list.
pub const NEW_LIST_SLACK: usize = NEW_TEXT_SLACK;

/// Before the entries.
pub const START: usize = 4;

/// Of the entry of a text or a list.
pub const END_WIDTH: usize = 4;

/// The type of the values if it's a list.
pub fn values_of(ty: Type) -> Option<Type> {
    if let Type::List(of) = ty { Some(*of) } else { None }
}

/// How many values a list has, or 0 for an empty text.
pub fn count_of(list: &Bytes) -> u32 {
    (list.first >> 32) as u32 & !HAS_NULLS
}

pub fn entry_width(of: Type) -> usize {
    if of.is_text() { END_WIDTH } else { of.stored().width() }
}

/// The two numbers of a list that was written to `strings`, given how many bytes it has. If they are all that's needed of it, the next one takes its place.
pub fn finish(f: &mut Builder, header: Val<X>, len: Val<X>, strings: Var<P>) -> [Val<X>; 2] {
    let (first, rest) = (f.add_x_lsl(len, header, 32), f.ldur_x(strings, START));
    let numbers = numbers_at(f, len, first, rest, strings.fixed());
    let (after, longest) = (f.add_p(strings, len), f.constant::<X>(SHORT_TEXT as u64));
    let next = f.select_p(len, Cond::Above, longest, after, strings.fixed());
    f.set(strings, next);
    numbers
}

pub fn header(f: &mut Builder, count: Val<X>, has_nulls: Val<X>) -> Val<X> {
    f.add_x_lsl(count, has_nulls, HAS_NULLS.trailing_zeros() as usize)
}

/// Where the bytes of the first value start, given how many values there are, and whether any of them is null.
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

const WORD: usize = 8;

/// May be read after the last value.
pub const RANGES_SLACK: usize = 16;

/// Where the kernels are, and what they write.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RangesState {
    /// As in any column, with 0 or an empty text for null.
    pub values: *const u8,
    /// A bit for each of them, which is set if it isn't null, and at least 8 more bytes. Only for the kernels about nulls.
    pub valid: *const u8,
    /// The level of each value.
    pub levels: *const u8,
    /// Where each list starts, and where it ends.
    pub from: *const u32,
    pub to: *const u32,
    pub count: usize,
    /// If the level at its start is lower than these, the list is null, or has no values.
    pub present: usize,
    pub filled: usize,
    /// Where the lists go that aren't null, and the levels of all of them.
    pub lists: *mut Bytes,
    pub list_levels: *mut u8,
    /// Memory for them, see [`ranges_size`].
    pub strings: *mut u8,
}

/// Returns how many lists aren't null.
pub type RangesFn = unsafe extern "C" fn(*mut RangesState) -> usize;

/// The most memory that some lists can need, given how many values and how many bytes of texts they have together.
pub fn ranges_size(of: Type, lists: usize, values: usize, bytes: usize) -> usize {
    lists * (START + 1) + values * entry_width(of) + values / 8 + bytes + NEW_TEXT_SLACK
}

/// What the kernels do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RangesKind {
    /// Makes lists with values of this type. There are fewer instructions if none of them can be null.
    Lists { of: Type, can_have_nulls: bool },
    /// For functions that only need to know how many values there are. The lists don't have any then, and nothing looks at the ones of the column.
    Counts,
}

pub fn ranges(kind: RangesKind) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let state = f.parameter::<P>();
    let load_p = |f: &mut Builder, offset: usize| {
        let pointer = f.ldr_p(state, offset);
        f.variable(pointer)
    };
    let load_x = |f: &mut Builder, offset: usize| {
        let number = f.ldr_x(state, offset);
        f.variable(number)
    };
    let (values, valid, levels) = (load_p(f, offset_of!(RangesState, values)), load_p(f, offset_of!(RangesState, valid)), load_p(f, offset_of!(RangesState, levels)));
    let (from, to, left) = (load_p(f, offset_of!(RangesState, from)), load_p(f, offset_of!(RangesState, to)), load_x(f, offset_of!(RangesState, count)));
    let (present, filled) = (load_x(f, offset_of!(RangesState, present)), load_x(f, offset_of!(RangesState, filled)));
    let (lists, list_levels, strings) = (load_p(f, offset_of!(RangesState, lists)), load_p(f, offset_of!(RangesState, list_levels)), load_p(f, offset_of!(RangesState, strings)));
    let done = f.label();
    f.branch_zero(left, done);

    let next = f.place_here();
    let (start, end, zero) = (f.ldr_w(from, 0), f.ldr_w(to, 0), f.constant::<X>(0));
    let level = f.ldrb_at(levels, start);
    f.strb(level, list_levels, 0);
    let all = f.sub_x(end, start);
    let count = f.select_x(level, Cond::AboveEq, filled, all, zero);
    let (start, count, level) = (f.variable(start), f.variable(count), f.variable(level));
    let numbers = match kind {
        RangesKind::Lists { of, can_have_nulls } => list(f, of, values, can_have_nulls.then_some(valid), start, count, strings),
        RangesKind::Counts => {
            let len = f.constant::<X>(START as u64);
            [f.add_x_lsl(len, count, 32), f.constant::<X>(0)]
        }
    };
    f.stp_x(numbers[0], numbers[1], lists, 0);
    let after = f.add_p_imm(lists, size_of::<Bytes>());
    let after = f.select_p(level, Cond::AboveEq, present, after, lists.fixed());
    f.set(lists, after);
    for (pointer, by) in [(from, 4), (to, 4), (list_levels, 1)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);

    f.place(done);
    let first = f.ldr_p(state, offset_of!(RangesState, lists));
    let bytes = f.distance(lists, first);
    let written = f.lsr_x(bytes, size_of::<Bytes>().ilog2() as usize);
    f.ret(written);
    builder.finish()
}

/// Finds out which numbers are the same as the third argument, as a bit for each of them. The others are the numbers, how many there are, which has to be at least one,
/// and where the bits go. It looks at 8 numbers at once, and so can write that many bits. Always returns 0.
pub type SameFn = unsafe extern "C" fn(*const u8, usize, u64, *mut u8) -> u64;

/// The kernel for numbers of this type.
pub fn same(of: Type) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (numbers, left, wanted, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<X>(), f.parameter::<P>());
    let is_narrow = of.stored() == ColumnType::Int32;
    let wanted: Val<Q> = if is_narrow { f.dup_4s(wanted).cast() } else { f.dup_2d(wanted).cast() };
    let wanted = f.variable(wanted);
    let next = f.place_here();
    let lanes = if is_narrow { 4 } else { 2 };
    // Each lane keeps a bit of its own.
    let parts: Vec<Val<Q>> = (0..8 / lanes).map(|number| {
        let numbers = f.ldr_q(numbers, number * 16);
        let bit = |lane: usize| 1 << (number * lanes + lane);
        if is_narrow {
            let is_same = if of.is_float() { f.fcmeq_4s(numbers.cast(), wanted.fixed().cast()) } else { f.cmeq_4s(numbers.cast(), wanted.fixed().cast()) };
            let bits = f.constant::<S4>(from_fn(|lane| bit(lane) as u32));
            f.and::<S4>(is_same, bits).cast()
        } else {
            let is_same = if of.is_float() { f.fcmeq_2d(numbers.cast(), wanted.fixed().cast()) } else { f.cmeq_2d(numbers.cast(), wanted.fixed().cast()) };
            let bits = f.constant::<D2>(from_fn(|lane| bit(lane) as u64));
            f.and::<D2>(is_same, bits).cast()
        }
    }).collect();
    let all = parts.into_iter().reduce(|a, b| f.orr_q(a, b)).expect("there are several");
    let byte = f.uaddlv_4s(all.cast());
    let byte = f.fmov_x_d(byte);
    f.strb(byte, out, 0);
    for (pointer, by) in [(numbers, 8 * entry_width(of)), (out, 1)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 8);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
    let zero = f.mov_x_imm(0);
    f.ret(zero);
    builder.finish()
}

/// A list with some of the values. This starts new blocks. `valid` is only there if any of them can be null.
fn list(f: &mut Builder, of: Type, values: Var<P>, valid: Option<Var<P>>, start: Var<X>, count: Var<X>, strings: Var<P>) -> [Val<X>; 2] {
    let width = entry_width(of);
    if !of.is_text() {
        let (first, entries) = (add_entries(f, values.fixed(), start.fixed(), width), f.add_p_imm(strings, START));
        copy_numbers(f, of, first, entries, count);
    }
    let has_nulls = if let Some(valid) = valid { copy_bits(f, valid, start, count, strings, width) } else { let zero = f.mov_x_imm(0); f.variable(zero) };
    let header = header(f, count.fixed(), has_nulls.fixed());
    f.str_w(header, strings, 0);
    let (header, first) = (f.variable(header), first_byte(f, count.fixed(), has_nulls.fixed()));
    let len = match width {
        _ if of.is_text() => copy_texts(f, values, start, count, strings, first),
        // `first_byte` is about entries with 4 bytes.
        WORD => f.add_x_lsl(first, count, END_WIDTH.ilog2() as usize),
        _ => first,
    };
    finish(f, header.fixed(), len, strings)
}

/// Copies whole vectors, of which there's always one, because most lists are short. This starts new blocks.
fn copy_numbers(f: &mut Builder, of: Type, from: Val<P>, to: Val<P>, count: Var<X>) {
    let (in_vector, done) = (16 / entry_width(of), f.label());
    let (from, to, left) = (f.variable(from), f.variable(to), f.get(count));
    let left = f.variable(left);
    let next = f.place_here();
    let mut numbers = f.ldr_q(from, 0);
    if of.is_float() {
        // As in `same_float`: adding 0 to -0 makes it 0.
        let nan = of.stored().infinity() + 1;
        numbers = if of.stored() == ColumnType::Int32 {
            let (zero, nan) = (f.constant::<S4>([0; 4]), f.constant::<S4>([nan as u32; 4]));
            let is_number: Val<S4> = f.fcmeq_4s(numbers.cast(), numbers.cast());
            let same = f.fadd_4s(numbers.cast(), zero);
            f.select::<S4>(is_number, same, nan).cast()
        } else {
            let (zero, nan) = (f.constant::<D2>([0; 2]), f.constant::<D2>([nan as u64; 2]));
            let is_number: Val<D2> = f.fcmeq_2d(numbers.cast(), numbers.cast());
            let same = f.fadd_2d(numbers.cast(), zero);
            f.select::<D2>(is_number, same, nan).cast()
        };
    }
    f.str_q(numbers, to, 0);
    f.branch_x_imm(left, Cond::BelowEq, in_vector, done);
    for pointer in [from, to] {
        let after = f.add_p_imm(pointer, 16);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, in_vector);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
}

/// Writes the bits that say which values aren't null to their place after the entries. Returns 1 if any of them is null, and otherwise, something else can take that
/// place. This starts new blocks.
fn copy_bits(f: &mut Builder, valid: Var<P>, start: Var<X>, count: Var<X>, strings: Var<P>, width: usize) -> Var<X> {
    /// So many of them fit into 64 bits, wherever they start in a byte, and they are whole bytes.
    const AT_ONCE: usize = 56;
    let entries = f.add_p_imm(strings, START);
    let to = add_entries(f, entries, count.fixed(), width);
    let (to, at, left, zero) = (f.variable(to), f.get(start), f.get(count), f.mov_x_imm(0));
    let (at, left, missing, done) = (f.variable(at), f.variable(left), f.variable(zero), f.label());
    f.branch_zero(left, done);
    let next = f.place_here();
    let byte = f.lsr_x(at, 3);
    let word = f.ldr_x_byte(valid, byte);
    let in_byte = f.and_x_imm(at, Mask(BitRange { start: 0, len: 3 }));
    let bits = f.lsr_x_by(word, in_byte);
    let (most, one) = (f.constant::<X>(AT_ONCE as u64), f.constant::<X>(1));
    let now = f.select_x(left, Cond::Below, most, left.fixed(), most);
    let after = f.lsl_x_by(one, now);
    let mask = f.sub_x_imm(after, 1);
    let bits = f.and_x(bits, mask);
    f.str_x(bits, to, 0);
    let nulls = f.eor_x(bits, mask);
    let any = f.orr_x(missing, nulls);
    f.set(missing, any);
    let after = f.add_p_imm(to, AT_ONCE / 8);
    f.set(to, after);
    let after = f.add_x(at, now);
    f.set(at, after);
    let fewer = f.sub_x(left, now);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(done);
    let has_nulls = f.compare_x_imm(missing, Cond::Ne, 0);
    f.variable(has_nulls)
}

/// Copies the bytes of each value, and writes where they end. The first ones start at `first`. Returns how many bytes the list has. This starts new blocks.
fn copy_texts(f: &mut Builder, values: Var<P>, start: Var<X>, count: Var<X>, strings: Var<P>, first: Val<X>) -> Val<X> {
    let new = NewString::new(f, strings);
    new.skip(f, first);
    let (from, entry, left) = (f.add_p_scaled(values, start, size_of::<Bytes>().ilog2() as usize), f.add_p_imm(strings, START), f.get(count));
    let (from, entry, left, done) = (f.variable(from), f.variable(entry), f.variable(left), f.label());
    f.branch_zero(left, done);
    let next = f.place_here();
    let (first, rest) = f.ldp_x(from, 0);
    let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: from };
    new.append_text(f, text);
    let end = f.distance(new.end, strings);
    f.str_w(end, entry, 0);
    for (pointer, by) in [(from, size_of::<Bytes>()), (entry, END_WIDTH)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(done);
    f.distance(new.end, strings)
}
