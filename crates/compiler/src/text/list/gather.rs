//! Makes lists of a column: the values of the first list come first, then those of the second one, and so on.
//!
//! ```text
//! values 7 8 9, ends 2 2 3  →  [7, 8], [], [9]
//! ```

use super::TextVars;
use crate::{Bytes, ColumnType, Type, generate::first_bytes, text::length};
use backend::{B16, Builder, Cond, Function, P, Q, S4, Val, Var, X};
use kernels::generate::{copy::copy, lists::{START, add_entries, entry_width, finish, first_byte, header}};
use std::mem::offset_of;

const WORD: usize = 8;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GatherState {
    /// Numbers with 64 bits, or [`Bytes`]s. It must be possible to read 32 bytes after them.
    pub values: *const u8,
    /// A byte for each value, which is 1 if it isn't null, and 0 if it is. Null if all of them are there. It must be possible to read 16 bytes after them.
    pub present: *const u8,
    /// Where each list ends, as a number of values.
    pub ends: *const u64,
    pub lists: usize,
    pub results: *mut Bytes,
    /// Room for the bytes of all lists, see [`gathered_size`].
    pub strings: *mut u8,
}

pub type GatherFn = unsafe extern "C" fn(*mut GatherState);

/// How many bytes the lists need together. `bytes` is about the texts.
pub fn gathered_size(of: Type, lists: usize, values: usize, bytes: usize) -> usize {
    /// The most that's written after the end.
    const SLACK: usize = 64;
    lists * (START + 1) + values * (entry_width(of) + 1) + bytes + SLACK
}

pub fn gather(of: Type) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (width, is_text) = (entry_width(of), of.stored() == ColumnType::Text);
    let state = f.parameter::<P>();
    let pointer = |f: &mut Builder, field: usize| {
        let pointer = f.ldr_p(state, field);
        f.variable(pointer)
    };
    let [values, ends, results, strings] = [offset_of!(GatherState, values), offset_of!(GatherState, ends), offset_of!(GatherState, results), offset_of!(GatherState, strings)].map(|field| pointer(f, field));
    let (present, left) = (f.ldr_x(state, offset_of!(GatherState, present)), f.ldr_x(state, offset_of!(GatherState, lists)));
    let (present, left, zero, done) = (f.variable(present), f.variable(left), f.mov_x_imm(0), f.label());
    let start = f.variable(zero);
    f.branch_zero(left, done);

    let next = f.place_here();
    let end = f.ldr_x(ends, 0);
    let count = f.sub_x(end, start);
    let (count, zero) = (f.variable(count), f.mov_x_imm(0));
    let (has_nulls, known) = (f.variable(zero), f.label());
    f.set(start, end);
    f.branch_zero(present, known);
    let there = count_there(f, present, count);
    let any = f.compare_x(there, Cond::Ne, count);
    f.set(has_nulls, any);
    f.place(known);

    let header = header(f, count.fixed(), has_nulls.fixed());
    f.str_w(header, strings, 0);
    let header = f.variable(header);
    let entries = f.add_p_imm(strings, START);
    let entries = f.variable(entries);
    let first = first_byte(f, count.fixed(), has_nulls.fixed());
    let len = f.variable(first);
    let texts = f.get(values);
    let texts = f.variable(texts);
    if is_text {
        write_ends(f, values, entries, count, len);
    } else {
        write_numbers(f, values, entries, count, width);
        // That's about entries with 4 bytes.
        if width == WORD {
            let all = f.add_x_lsl(len, count, 2);
            f.set(len, all);
        }
    }
    let has_bits = f.label();
    f.branch_zero(has_nulls, has_bits);
    let to = add_entries(f, entries.fixed(), count.fixed(), width);
    write_bits(f, present, to, count);
    f.place(has_bits);
    // They write some more than their bytes, so they come last.
    if is_text {
        let to = first_byte(f, count.fixed(), has_nulls.fixed());
        let to = f.add_p(strings, to);
        copy_texts(f, texts, to, count);
    }
    let moved = f.label();
    f.branch_zero(present, moved);
    let after = f.add_x(present, count);
    f.set(present, after);
    f.place(moved);

    let numbers = finish(f, header.fixed(), len.fixed(), strings);
    f.stp_x(numbers[0], numbers[1], results, 0);
    for (pointer, by) in [(ends, WORD), (results, size_of::<Bytes>())] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(done);
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    builder.finish()
}

/// Moves both on until all values are done. This starts new blocks.
fn each_step(f: &mut Builder, count: Var<X>, values: usize, pointers: [(Var<P>, usize); 2], emit: &mut dyn FnMut(&mut Builder)) {
    let (left, done) = (f.get(count), f.label());
    let left = f.variable(left);
    f.branch_zero(left, done);
    let next = f.place_here();
    emit(f);
    for (pointer, by) in pointers {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, values);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
    f.place(done);
}

/// How many of the next bytes are 1.
fn count_there(f: &mut Builder, present: Var<X>, count: Var<X>) -> Val<X> {
    let zero = f.constant::<P>(0);
    let (start, none) = (f.add_p(zero, present), f.mov_x_imm(0));
    let (at, sum, left) = (f.variable(start), f.variable(none), f.get(count));
    let (left, last) = (f.variable(left), f.label());
    let add = |f: &mut Builder, bytes: Val<B16>| {
        let more = f.uaddlv_16b(bytes);
        let more = f.fmov_x_d(more);
        let all = f.add_x(sum, more);
        f.set(sum, all);
    };
    let next = f.place_here();
    f.branch_x_imm(left, Cond::Below, 16, last);
    let bytes = f.ldr_q(at, 0);
    add(f, bytes.cast());
    let after = f.add_p_imm(at, 16);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.jump(next);
    f.place(last);
    let bytes = f.ldr_q(at, 0);
    let [inside] = first_bytes(f, left);
    let bytes = f.and::<Q>(bytes, inside);
    add(f, bytes.cast());
    f.get(sum)
}

/// Writes the numbers of a list, 4 at a time. What's written after them is replaced later.
fn write_numbers(f: &mut Builder, values: Var<P>, entries: Var<P>, count: Var<X>, width: usize) {
    const EACH: usize = 4;
    let (from, to) = (f.get(values), f.get(entries));
    let (from, to) = (f.variable(from), f.variable(to));
    each_step(f, count, EACH, [(from, EACH * WORD), (to, EACH * width)], &mut |f| {
        let (a, b) = f.ldp_q(from, 0);
        if width == WORD {
            f.stp_q(a, b, to, 0);
        } else {
            let narrow = f.uzp1_4s(a.cast::<S4>(), b.cast::<S4>());
            f.str_q(narrow.cast::<Q>(), to, 0);
        }
    });
    let after = add_entries(f, values.fixed(), count.fixed(), WORD);
    f.set(values, after);
}

/// Writes where each text ends. `end` is where the first one starts, and then where the last one ends.
fn write_ends(f: &mut Builder, texts: Var<P>, entries: Var<P>, count: Var<X>, end: Var<X>) {
    let to = f.get(entries);
    let to = f.variable(to);
    each_step(f, count, 1, [(texts, size_of::<Bytes>()), (to, super::END_WIDTH)], &mut |f| {
        let len = f.ldr_w(texts, 0);
        let after = f.add_x(end, len);
        f.set(end, after);
        f.str_w(after, to, 0);
    });
}

fn copy_texts(f: &mut Builder, texts: Var<P>, to: Val<P>, count: Var<X>) {
    let to = f.variable(to);
    // The other pointer already moves by the length of each text.
    each_step(f, count, 1, [(texts, size_of::<Bytes>()), (to, 0)], &mut |f| {
        let (first, rest) = f.ldp_x(texts, 0);
        let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: texts };
        let (from, len) = (text.start(f), length(f, text.first));
        let len = f.variable(len);
        copy(f, from, to.fixed(), len.fixed());
        let after = f.add_p(to, len);
        f.set(to, after);
    });
}

/// Packs the bytes that say which values aren't null, 8 at a time.
fn write_bits(f: &mut Builder, present: Var<X>, to: Val<P>, count: Var<X>) {
    const EACH: usize = 8;
    let zero = f.constant::<P>(0);
    let from = f.add_p(zero, present);
    let (from, to, left) = (f.variable(from), f.variable(to), f.get(count));
    let left = f.variable(left);
    let next = f.place_here();
    let bytes = f.ldr_x(from, 0);
    // Each byte has a single bit, and this moves all of them next to each other into the highest one.
    let places = f.constant::<X>(0x0102_0408_1020_4080);
    let bits = f.mul_x(bytes, places);
    let bits = f.lsr_x(bits, 56);
    // The last ones can be about the next list.
    let (one, all, most) = (f.constant::<X>(1), f.constant::<X>(0xff), f.constant::<X>(EACH as u64));
    let inside = f.lsl_x_by(one, left);
    let inside = f.sub_x_imm(inside, 1);
    let inside = f.select_x(left, Cond::AboveEq, most, all, inside);
    let bits = f.and_x(bits, inside);
    f.strb(bits, to, 0);
    for (pointer, by) in [(from, EACH), (to, 1)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, EACH);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, next);
}
