//! Kernels for columns with lists in Parquet files. Next to their values, files have two small numbers for each of them, the levels: how deep in
//! its list it goes on with what came before, and how much of what's around it isn't null. What they mean is up to the
//! [reader](../../runtime/src/parquet/lists.rs).

use backend::{B16, Builder, Cond, D2, Function, H8, P, Val, Var, X};
use std::array::from_fn;

/// Levels are at most this wide, so each of them fits in a byte.
pub const MOST_LEVEL_BITS: usize = 8;

/// Kernels look at this many levels at once. So there have to be some more after the last one, which don't count.
pub const LEVELS_AT_ONCE: usize = 64;

/// How many positions can be written after the last one.
pub const POSITIONS_SLACK: usize = 4;

/// May be read after packed levels.
pub const PACKED_SLACK: usize = 16;

/// Unpacks levels, eight at a time. Takes where they are, how many groups of 8 there are, which has to be at least one, and where they go. Always
/// returns 0.
pub type UnpackFn = unsafe extern "C" fn(*const u8, usize, *mut u8) -> u64;

pub fn unpack(width: usize) -> Function {
    assert!((1..=MOST_LEVEL_BITS).contains(&width));
    let mut builder = Builder::new();
    let f = &mut builder;
    let (from, groups, to) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    // The two bytes that a level can be in, as a number of 16 bits. Multiplying moves the level to its top.
    let start = |level: usize| level * width;
    let places = f.constant::<B16>(from_fn(|i| (start(i / 2) / 8 + i % 2) as u8));
    let shifts = f.constant::<H8>(from_fn(|level| 1 << (16 - width - start(level) % 8)));
    let (places, shifts) = (f.variable(places), f.variable(shifts));
    let next = f.place_here();
    let bytes = f.ldr_q(from, 0);
    let pairs = f.tbl_16b(bytes.cast(), places);
    let moved = f.mul_8h(pairs.cast(), shifts);
    let high = f.shrn_8b(moved, 8);
    let levels = if width == 8 { high } else { let levels: Val<B16> = f.ushr_16b(high.cast(), 8 - width); levels.cast() };
    f.str_d(levels, to, 0);
    advance(f, from, width);
    advance(f, to, 8);
    count_down(f, groups, 1, Cond::Ne, next);
    let zero = f.mov_x_imm(0);
    f.ret(zero);
    builder.finish()
}

/// Finds out which levels are at least as large as the third argument, which isn't 0, as a bit for each of them. The others are the levels, how many there are, which has
/// to be at least one, and where the bits go, in whole numbers of 64 bits. Returns how many are set. After the levels come zeros.
pub type ReachedFn = unsafe extern "C" fn(*const u8, usize, usize, *mut u64) -> usize;

pub fn reached() -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (levels, left, least, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<X>(), f.parameter::<P>());
    let below = f.sub_x_imm(least, 1);
    let below = f.dup_16b(below);
    let (below, zero) = (f.variable(below), f.mov_x_imm(0));
    let count = f.variable(zero);
    let next = f.place_here();
    let bits = bits_of_64(f, levels, |f, levels| f.cmhi_16b(levels, below));
    f.str_d(bits, out, 0);
    let ones = f.cnt_8b(bits);
    let ones = f.uaddlv_16b(ones.cast());
    let ones = f.fmov_x_d(ones);
    let more = f.add_x(count, ones);
    f.set(count, more);
    advance(f, levels, LEVELS_AT_ONCE);
    advance(f, out, 8);
    count_down(f, left, LEVELS_AT_ONCE, Cond::Gt, next);
    f.ret(count);
    builder.finish()
}

/// Writes the positions of all levels that are smaller than the third argument, which isn't 0. The others are the levels, how many there are, which has to be at least
/// one, and where the positions go. Returns how many it found. After the levels come larger ones.
pub type StartsFn = unsafe extern "C" fn(*const u8, usize, usize, *mut u32) -> usize;

pub fn starts() -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (levels, left, limit, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<X>(), f.parameter::<P>());
    let limit = f.dup_16b(limit);
    let (limit, zero, first) = (f.variable(limit), f.mov_x_imm(0), f.get(out));
    let (position, first) = (f.variable(zero), f.variable(first));
    let (next, none) = (f.place_here(), f.label());
    let bits = bits_of_64(f, levels, |f, levels| f.cmhi_16b(limit, levels));
    let ones = f.cnt_8b(bits);
    let ones = f.uaddlv_16b(ones.cast());
    let (ones, bits) = (f.fmov_x_d(ones), f.fmov_x_d(bits));
    let (ones, bits) = (f.variable(ones), f.variable(bits));
    f.branch_zero(ones, none);
    // Some at once, because the CPU can't predict when it was the last one.
    let after = f.add_p_scaled(out, ones, 2);
    let after = f.variable(after);
    let more = f.place_here();
    for number in 0..POSITIONS_SLACK {
        let place = f.trailing_zeros_x(bits);
        let place = f.add_x(place, position);
        f.str_w(place, out, number * 4);
        let without = f.sub_x_imm(bits, 1);
        let rest = f.and_x(bits, without);
        f.set(bits, rest);
    }
    advance(f, out, POSITIONS_SLACK * 4);
    f.branch_not_zero(bits, more);
    f.set(out, after.fixed());
    f.place(none);
    let after = f.add_x_imm(position, LEVELS_AT_ONCE);
    f.set(position, after);
    advance(f, levels, LEVELS_AT_ONCE);
    count_down(f, left, LEVELS_AT_ONCE, Cond::Gt, next);
    let bytes = f.distance(out, first);
    let count = f.lsr_x(bytes, 2);
    f.ret(count);
    builder.finish()
}

/// For values without the lists around them: writes the row of each value, and its position. Takes the repetition and definition levels, and how many there are, which has
/// to be at least one. A row starts where the first ones are 0, and there's only a value where the others are at least as large as the next argument. Then the number of the
/// row that goes on, and where the rows and the positions go. Returns how many values there are. Something else can be written after the last one.
pub type RowsFn = unsafe extern "C" fn(*const u8, *const u8, usize, usize, usize, *mut u32, *mut u32) -> usize;

pub fn rows() -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (repetition, definition, count) = (f.parameter::<P>(), f.parameter::<P>(), f.parameter::<X>());
    let (least, row, rows, positions) = (f.parameter::<X>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let zero = f.mov_x_imm(0);
    let (at, written) = (f.variable(zero), f.variable(zero));
    let next = f.place_here();
    let (goes_on, defined) = (f.ldrb_at(repetition, at), f.ldrb_at(definition, at));
    let starts = f.compare_x_imm(goes_on, Cond::Eq, 0);
    let number = f.add_x(row, starts);
    f.set(row, number);
    f.str_w_at(row, rows, written);
    f.str_w_at(at, positions, written);
    let is_there = f.compare_x(defined, Cond::AboveEq, least);
    let more = f.add_x(written, is_there);
    f.set(written, more);
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::Below, count, next);
    f.ret(written);
    builder.finish()
}

/// A bit for each of the next 64 levels, where the comparison sets all bits of a byte or none.
fn bits_of_64(f: &mut Builder, levels: Var<P>, compare: impl Fn(&mut Builder, Val<B16>) -> Val<B16>) -> Val<backend::D> {
    let weights = f.constant::<B16>(from_fn(|i| 1 << (i % 8)));
    let vectors: [Val<B16>; 4] = from_fn(|number| {
        let levels = f.ldr_q(levels, number * 16);
        let is_true = compare(f, levels.cast());
        f.and(is_true, weights)
    });
    let pairs = [f.addp_16b(vectors[0], vectors[1]), f.addp_16b(vectors[2], vectors[3])];
    let fours = f.addp_16b(pairs[0], pairs[1]);
    let bytes: Val<D2> = f.addp_16b(fours, fours).cast();
    bytes.cast()
}

fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let after = f.add_p_imm(pointer, by);
    f.set(pointer, after);
}

fn count_down(f: &mut Builder, left: Var<X>, by: usize, cond: Cond, next: backend::Label) {
    let fewer = f.sub_x_imm(left, by);
    f.set(left, fewer);
    f.branch_x_imm(left, cond, 0, next);
}
