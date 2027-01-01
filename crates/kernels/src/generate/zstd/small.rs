//! Copies what was prepared. Everything is decided and checked already, so it's the same few instructions every time.

use super::bits;
use backend::{Builder, Cond, Function, P, Val, Var, X};

/// Up to 32 literals, and after them, up to 32 bytes of earlier output. None of these are bytes that this copy writes itself.
///
/// | Bits | |
/// |---|---|
/// | 0-7 | how many literals |
/// | 8-15 | how many bytes of earlier output |
/// | 32-63 | how far these are away |
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(transparent)]
pub struct SmallCopy(pub u64);

/// The most bytes of both kinds. With 16, copying takes about 0.3 ns less. But then there are so many longer ones that nobody can guess where they are, and preparing them takes twice as long.
pub const MOST_IN_COPY: usize = 32;

/// Nothing can be closer if it has 32 bytes, because all of them are loaded at once.
pub const LEAST_DISTANCE: usize = MOST_IN_COPY;

/// How many bytes after the literals are read, and after the output written.
pub const SMALL_SLACK: usize = MOST_IN_COPY;

impl SmallCopy {
    #[inline(always)]
    pub const fn new(literals: u32, len: u32, distance: u32) -> Self {
        SmallCopy(literals as u64 | (len as u64) << 8 | (distance as u64) << 32)
    }
}

/// Makes `count` copies, which isn't 0. [`SMALL_SLACK`] bytes after the last literals must be readable, and as many after the output writable.
pub type SmallCopiesFn = unsafe extern "C" fn(copies: *const SmallCopy, count: usize, literals: *const u8, output: *mut u8);

/// How far ahead it's worth it on Graviton5, for files with a window of more than 2 MB. From 32 to 128, it hardly makes a difference.
pub const AHEAD: usize = 64;

/// With `ahead`, earlier output is fetched that many copies before it's needed. That pays off if it's often so far away that it isn't in the cache.
pub fn small_copies(ahead: usize) -> Function {
    let mut f = Builder::new();
    let (copies, count, literals, output) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let state = State { copies, literals, output };
    if ahead > 0 {
        let few = f.label();
        // Where the output is that many copies later.
        let then = f.get(output);
        let then = f.variable(then);
        let (at, left) = (f.get(copies), f.mov_x_imm(ahead));
        let (at, left) = (f.variable(at), f.variable(left));
        let more = f.sub_x_imm(count, ahead);
        let more = f.variable(more);
        f.branch_x_imm(count, Cond::BelowEq, ahead, few);
        let sum = f.place_here();
        let copy = f.ldr_x(at, 0);
        let [literals, len] = counts(&mut f, copy);
        let both = f.add_x(literals, len);
        let next = f.add_p(then, both);
        f.set(then, next);
        let next = f.add_p_imm(at, 8);
        f.set(at, next);
        let one_less = f.sub_x_imm(left, 1);
        f.set(left, one_less);
        f.branch_not_zero(left, sum);

        let main = f.place_here();
        let later = f.ldr_x(copies, 8 * ahead);
        let [literals, len] = counts(&mut f, later);
        let to = f.add_p(then, literals);
        let from = f.sub_p_lsr(to, later, 32);
        f.prefetch(from, 0);
        let next = f.add_p(to, len);
        f.set(then, next);
        state.one(&mut f);
        let one_less = f.sub_x_imm(more, 1);
        f.set(more, one_less);
        f.branch_not_zero(more, main);
        let rest = f.mov_x_imm(ahead);
        f.set(count, rest);
        f.place(few);
    }
    let start = f.place_here();
    state.one(&mut f);
    let left = f.sub_x_imm(count, 1);
    f.set(count, left);
    f.branch_not_zero(count, start);
    let zero = f.mov_x_imm(0);
    f.ret(zero);
    f.finish()
}

struct State {
    copies: Var<P>,
    literals: Var<P>,
    output: Var<P>,
}

fn counts(f: &mut Builder, copy: Val<X>) -> [Val<X>; 2] {
    [f.ubfx_x(copy, bits(0, 8)), f.ubfx_x(copy, bits(8, 8))]
}

impl State {
    fn one(&self, f: &mut Builder) {
        let copy = f.ldr_x(self.copies, 0);
        let next = f.add_p_imm(self.copies, 8);
        f.set(self.copies, next);
        let [literals, len] = counts(f, copy);
        let (a, b) = f.ldp_q(self.literals, 0);
        f.stp_q(a, b, self.output, 0);
        let next = f.add_p(self.literals, literals);
        f.set(self.literals, next);
        let to = f.add_p(self.output, literals);
        let from = f.sub_p_lsr(to, copy, 32);
        let (a, b) = f.ldp_q(from, 0);
        f.stp_q(a, b, to, 0);
        let next = f.add_p(to, len);
        f.set(self.output, next);
    }
}
