//! Splits rows into their bytes, for writing them to disk.
//!
//! All first bytes of a number come first, then all second ones, and so on. Each of these planes usually has bytes that are similar to each other, and many have only a single one, such
//! as the high bytes of small numbers. So those can be left out, and the others compress better.
//!
//! ```text
//! rows:    01 00 00 00  02 00 00 00  03 00 00 00
//! planes:  01 02 03     00 00 00     00 00 00     00 00 00
//! ```
//!
//! That's a matrix with a row for each number, and it's turned around for 16 of them at a time. If the 128 bytes are numbered, that moves the three lowest bits of a number to the
//! front. Taking the even and the odd bytes of all registers apart moves one bit, and putting them together again moves it back.

use backend::{B16, Builder, D2, Function, P, Val, Var, X};
use std::mem::offset_of;

/// How many rows are split at once.
pub const PLANE_ROWS: usize = 16;

/// The bytes of a 64-bit number.
pub const PLANES: usize = 8;

/// A number in each row, and where its planes are.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Planes {
    /// The first number, and how many bytes later the next one is.
    pub rows: *mut u8,
    pub step: usize,
    /// How many times [`PLANE_ROWS`] there are, which can't be 0.
    pub count: usize,
    pub planes: [*mut u8; PLANES],
    /// How many bytes later the next ones of each plane are. That's 0 for those that are left out: then their bytes always go to the same place, or come from there.
    pub steps: [usize; PLANES],
}

pub type PlanesFn = unsafe extern "C" fn(*const Planes);

/// Which bits aren't the same in all numbers, given the first one, by how many bytes they are apart, and how many there are, which can't be 0.
pub type DifferencesFn = unsafe extern "C" fn(first: *const u64, step: usize, count: usize) -> u64;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PlaneKernel {
    /// Writes the planes of some rows.
    Split,
    /// The other way round.
    Join,
}

impl PlaneKernel {
    pub fn generate(self) -> Function {
        let mut f = Builder::new();
        let state = f.parameter::<P>();
        let rows = f.ldr_p(state, offset_of!(Planes, rows));
        let step = f.ldr_x(state, offset_of!(Planes, step));
        let count = f.ldr_x(state, offset_of!(Planes, count));
        let (row, step, left) = (f.variable(rows), f.variable(step), f.variable(count));
        let planes: Vec<(Var<P>, Var<X>)> = (0..PLANES).map(|plane| {
            let start = f.ldr_p(state, offset_of!(Planes, planes) + plane * 8);
            let step = f.ldr_x(state, offset_of!(Planes, steps) + plane * 8);
            (f.variable(start), f.variable(step))
        }).collect();
        let next = f.place_here();
        match self {
            PlaneKernel::Split => {
                let numbers = (0..PLANES).map(|_| {
                    let low = f.ldr_x(row, 0);
                    move_on(&mut f, row, step);
                    let high = f.ldr_x(row, 0);
                    move_on(&mut f, row, step);
                    let pair = f.dup_2d(low);
                    f.ins_high(pair, high).cast()
                }).collect();
                let bytes = (0..3).fold(numbers, |numbers, _| apart(&mut f, numbers));
                for (bytes, (plane, _)) in bytes.into_iter().zip(&planes) {
                    f.str_q(bytes, *plane, 0);
                }
            }
            PlaneKernel::Join => {
                let bytes = planes.iter().map(|(plane, _)| f.ldr_q(*plane, 0).cast()).collect();
                let numbers = (0..3).fold(bytes, |bytes, _| together(&mut f, bytes));
                for pair in numbers {
                    let pair: Val<D2> = pair.cast();
                    let low = f.fmov_x_d(pair.cast());
                    f.str_x(low, row, 0);
                    move_on(&mut f, row, step);
                    let high = f.umov_x_high(pair);
                    f.str_x(high, row, 0);
                    move_on(&mut f, row, step);
                }
            }
        }
        for (plane, step) in planes {
            move_on(&mut f, plane, step);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, next);
        // Nobody looks at that.
        let nothing = f.mov_x_imm(0);
        f.ret(nothing);
        f.finish()
    }
}

fn move_on(f: &mut Builder, pointer: Var<P>, step: Var<X>) {
    let after = f.add_p(pointer, step);
    f.set(pointer, after);
}

/// The even bytes of all registers, and then the odd ones.
fn apart(f: &mut Builder, all: Vec<Val<B16>>) -> Vec<Val<B16>> {
    let even: Vec<_> = all.chunks(2).map(|pair| f.uzp1_16b(pair[0], pair[1])).collect();
    even.into_iter().chain(all.chunks(2).map(|pair| f.uzp2_16b(pair[0], pair[1])).collect::<Vec<_>>()).collect()
}

/// The bytes of the first and the second half, taking turns.
fn together(f: &mut Builder, all: Vec<Val<B16>>) -> Vec<Val<B16>> {
    let (first, second) = all.split_at(all.len() / 2);
    first.iter().zip(second).flat_map(|(a, b)| [f.zip1_16b(*a, *b), f.zip2_16b(*a, *b)]).collect()
}

pub fn differences() -> Function {
    let mut f = Builder::new();
    let (row, step, left) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<X>());
    let expected = f.ldr_x(row, 0);
    let none = f.mov_x_imm(0);
    let (expected, all) = (f.variable(expected), f.variable(none));
    let next = f.place_here();
    let number = f.ldr_x(row, 0);
    let different = f.eor_x(number, expected);
    let more = f.orr_x(all, different);
    f.set(all, more);
    move_on(&mut f, row, step);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    let all = f.get(all);
    f.ret(all);
    f.finish()
}
