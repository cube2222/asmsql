//! Copies what sequences refer to: literals, and earlier output.

use super::sequences::Sequence;
use backend::{B16, Builder, Cond, Function, Label, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// They all do the same, but differ in what they are fast for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Copier {
    /// Up to 16 bytes of both.
    Short,
    /// Up to 32 bytes of both.
    Medium,
    /// Up to 7 bytes of both, or any number of bytes from 8 bytes back. That's common for sorted numbers, which have most of their bytes
    /// from the one before. The last 8 bytes stay in a register, so that they don't have to be loaded right after storing them, which takes
    /// a lot longer than usual.
    Near,
}

/// Where copying is.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CopyState {
    pub sequence: *const Sequence,
    /// 32 bytes after the last one must be readable.
    pub literals: *const u8,
    /// Where all of the output starts. Sequences can't refer to anything before that.
    pub output_start: *mut u8,
    /// For [`Copier::Near`], there must be 8 bytes of output already.
    pub output: *mut u8,
    /// [`COPY_SLACK`] more bytes have to be writable.
    pub output_end: *mut u8,
    /// The last three distances, starting with the last one.
    pub recent: [u32; 3],
}

/// Copies what the next `count` sequences say, which isn't 0. Returns 0, or 1 if that's impossible, because there isn't enough room, or a
/// distance is too large. The number of literals isn't checked, but it can't be more than there's room for.
pub type CopyFn = unsafe extern "C" fn(*mut CopyState, count: usize) -> u64;

pub const COPY_SLACK: usize = 64;

/// For each distance below 16, the positions that repeat that many bytes.
pub static REPEAT: [[u8; 32]; 16] = {
    let mut table = [[0; 32]; 16];
    let mut distance = 1;
    while distance < 16 {
        let mut i = 0;
        while i < 32 {
            table[distance][i] = (i % distance) as u8;
            i += 1;
        }
        distance += 1;
    }
    table
};

/// How many of these 32 bytes to use, so that the next ones start at the first position again. There's no distance of 0.
pub static STEP: [u64; 16] = {
    let mut table = [32; 16];
    let mut distance = 1;
    while distance < 16 {
        table[distance] = (32 / distance * distance) as u64;
        distance += 1;
    }
    table
};

struct Generator {
    f: Builder,
    count: Var<X>,
    sequence: Var<P>,
    literals: Var<P>,
    output_start: Var<P>,
    output: Var<P>,
    output_end: Var<P>,
    recent: [Var<X>; 3],
    /// The last 8 bytes of output, if the variant needs them.
    last: Option<Var<X>>,
}

struct Element {
    literals: Val<X>,
    len: Val<X>,
    distance: Val<X>,
    /// What `recent` is after it.
    recent: [Val<X>; 3],
}

impl Copier {
    pub const ALL: [Copier; 3] = [Copier::Short, Copier::Medium, Copier::Near];

    pub fn generate(self) -> Function {
        let mut f = Builder::new();
        let (state, count) = (f.parameter::<P>(), f.parameter::<X>());
        let mut pointer = |offset: usize| {
            let pointer = f.ldr_p(state, offset);
            f.variable(pointer)
        };
        let sequence = pointer(offset_of!(CopyState, sequence));
        let literals = pointer(offset_of!(CopyState, literals));
        let output_start = pointer(offset_of!(CopyState, output_start));
        let output = pointer(offset_of!(CopyState, output));
        let output_end = pointer(offset_of!(CopyState, output_end));
        let recent_at = |i: usize| offset_of!(CopyState, recent) + i * 4;
        let recent = from_fn(|i| {
            let distance = f.ldr_w(state, recent_at(i));
            f.variable(distance)
        });
        let last = (self == Copier::Near).then(|| f.uninitialized());
        let mut g = Generator { f, count, sequence, literals, output_start, output, output_end, recent, last };
        let [slow, done, full] = from_fn(|_| g.f.label());

        g.load_last();
        let start = g.f.place_here();
        match self {
            Copier::Short => g.short(16, slow),
            Copier::Medium => g.short(32, slow),
            Copier::Near => g.near(slow),
        }
        let left = g.f.distance(output_end, output);
        g.f.branch_x_imm(left, Cond::Lt, 0, full);
        g.f.branch_not_zero(g.count, start);
        g.f.jump(done);
        g.any(slow, start, done, full);

        let mut f = g.f;
        f.place(done);
        f.str_p(sequence, state, offset_of!(CopyState, sequence));
        f.str_p(literals, state, offset_of!(CopyState, literals));
        f.str_p(output, state, offset_of!(CopyState, output));
        for (i, distance) in recent.iter().enumerate() {
            f.str_w(*distance, state, recent_at(i));
        }
        let result = f.mov_x_imm(0);
        f.ret(result);
        f.place(full);
        let result = f.mov_x_imm(1);
        f.ret(result);
        f.finish()
    }
}

impl Generator {
    /// Reads the current sequence. Its distance is 0 if it has to be the last one minus 1.
    fn element(&mut self) -> Element {
        let f = &mut self.f;
        let [one, two, three] = [1, 2, 3].map(|n| f.constant::<X>(n));
        let literals = f.ldr_w(self.sequence, offset_of!(Sequence, literals));
        let len = f.ldr_w(self.sequence, offset_of!(Sequence, len));
        let offset = f.ldr_w(self.sequence, offset_of!(Sequence, offset));
        // Which of the last ones it is, or at least 3 if it's a new one. Without literals, they are counted from the second one, because
        // otherwise this would just continue the sequence before.
        let which = f.sub_one_unless_zero_x(offset, literals);
        let new = f.sub_x_imm(offset, 3);
        let [first, second, third] = self.recent;
        let near = f.select_x(which, Cond::Below, one, first, second);
        let far = f.select_x(which, Cond::Below, three, third, new);
        let distance = f.select_x(which, Cond::Below, two, near, far);
        let next_third = f.select_x(which, Cond::Below, two, third, second);
        let next_second = f.select_x(which, Cond::Below, one, second, first);
        Element { literals, len, distance, recent: [distance, next_second, next_third] }
    }

    fn set_recent(&mut self, recent: [Val<X>; 3]) {
        for (variable, value) in self.recent.into_iter().zip(recent) {
            self.f.set(variable, value);
        }
    }

    /// Moves on to the next sequence.
    fn advance(&mut self) {
        let next = self.f.add_p_imm(self.sequence, size_of::<Sequence>());
        self.f.set(self.sequence, next);
        let left = self.f.sub_x_imm(self.count, 1);
        self.f.set(self.count, left);
    }

    /// Has to happen before the first sequence, and after those that don't keep it up to date.
    fn load_last(&mut self) {
        if let Some(last) = self.last {
            let from = self.f.sub_p_imm(self.output, 8);
            let bytes = self.f.ldr_x(from, 0);
            self.f.set(last, bytes);
        }
    }

    /// Copies a fixed number of bytes, and only goes on if that was enough.
    fn short(&mut self, most: usize, slow: Label) {
        let e = self.element();
        let f = &mut self.f;
        // One vector after the other, so that a copy can continue into its own output.
        let copy = |f: &mut Builder, from: Val<P>, to: Val<P>| {
            for i in (0..most).step_by(16) {
                let bytes = f.ldr_q(from, i);
                f.str_q(bytes, to, i);
            }
        };
        copy(f, self.literals.fixed(), self.output.fixed());
        let to = f.add_p(self.output, e.literals);
        let from = f.sub_p(to, e.distance);
        f.branch_x_imm(e.distance, Cond::Below, 16, slow);
        f.branch_p(from, Cond::Below, self.output_start, slow);
        let either = f.orr_x(e.literals, e.len);
        f.branch_x_imm(either, Cond::AboveEq, most, slow);
        copy(f, from, to);

        let literals = f.add_p(self.literals, e.literals);
        f.set(self.literals, literals);
        let output = f.add_p(to, e.len);
        f.set(self.output, output);
        self.set_recent(e.recent);
        self.advance();
    }

    /// See [`Copier::Near`].
    fn near(&mut self, slow: Label) {
        let e = self.element();
        let f = &mut self.f;
        let last = self.last.expect("this variant has it");
        let ones = f.constant::<X>(u64::MAX);
        let eight = f.constant::<X>(8);
        // The last 8 bytes after adding up to 7 others. They replace the first ones, and then everything is rotated.
        let append = |f: &mut Builder, last: Val<X>, bytes: Val<X>, count: Val<X>| {
            let bits = f.lsl_x(count, 3);
            let mask = f.lsl_x_by(ones, bits);
            let new = f.bic_x(bytes, mask);
            let old = f.and_x(last, mask);
            let both = f.orr_x(old, new);
            f.ror_x_by(both, bits)
        };
        let bytes = f.ldr_x(self.literals, 0);
        f.str_x(bytes, self.output, 0);
        f.branch_x_imm(e.literals, Cond::Above, 7, slow);
        f.branch_x_imm(e.distance, Cond::Below, 8, slow);
        let most = {
            let [any, few] = [32, 7].map(|n| f.constant::<X>(n));
            f.select_x(e.distance, Cond::Eq, eight, any, few)
        };
        f.branch_x(e.len, Cond::Above, most, slow);
        let before = append(f, last.fixed(), bytes, e.literals);

        let to = f.add_p(self.output, e.literals);
        let from = f.sub_p(to, e.distance);
        f.branch_p(from, Cond::Below, self.output_start, slow);
        // If the loaded bytes aren't needed, take some that nothing has to wait for.
        let from = f.select_p(e.distance, Cond::Eq, eight, self.literals, from);
        let far = f.ldr_x(from, 0);
        let bytes = f.select_x(e.distance, Cond::Eq, eight, before, far);
        for i in [0, 16] {
            f.stp_x(bytes, bytes, to, i);
        }
        // From 8 bytes back, the same bytes come again and again.
        let bits = f.lsl_x(e.len, 3);
        let repeated = f.ror_x_by(before, bits);
        let after = append(f, before, far, e.len);
        let after = f.select_x(e.distance, Cond::Eq, eight, repeated, after);
        f.set(last, after);

        let literals = f.add_p(self.literals, e.literals);
        f.set(self.literals, literals);
        let output = f.add_p(to, e.len);
        f.set(self.output, output);
        self.set_recent(e.recent);
        self.advance();
    }

    /// Copies any number of bytes, from any distance.
    fn any(&mut self, here: Label, start: Label, done: Label, full: Label) {
        let [near, repeat, special, next] = from_fn(|_| self.f.label());
        self.f.place(here);
        let e = self.element();
        let f = &mut self.f;
        let room = f.distance(self.output_end, self.output);
        let both = f.add_x(e.literals, e.len);
        f.branch_x(both, Cond::Above, room, full);
        self.set_recent(e.recent);
        let f = &mut self.f;
        let (left, len, distance) = (f.variable(e.literals), f.variable(e.len), f.variable(e.distance));
        let (from, to) = (another(f, self.literals), another(f, self.output));
        step(f, self.literals, left);
        step(f, self.output, left);
        let again = f.place_here();
        let (a, b) = f.ldp_q(from, 0);
        f.stp_q(a, b, to, 0);
        step_imm(f, from, 32);
        step_imm(f, to, 32);
        until_done(f, left, 32, again);

        let start_of_match = f.get(self.output);
        f.set(to, start_of_match);
        let source = f.sub_p(self.output, distance);
        f.set(from, source);
        f.branch_p(from, Cond::Below, self.output_start, full);
        step(f, self.output, len);
        f.branch_x_imm(distance, Cond::Below, 16, near);
        let far = f.place_here();
        for i in [0, 16] {
            let bytes = f.ldr_q(from, i);
            f.str_q(bytes, to, i);
        }
        step_imm(f, from, 32);
        step_imm(f, to, 32);
        until_done(f, len, 32, far);
        f.jump(next);

        // Repeats the last few bytes.
        f.place(near);
        f.branch_zero(distance, special);
        f.place(repeat);
        let bytes = f.ldr_q(from, 0);
        let positions = f.constant::<P>(REPEAT.as_ptr() as u64);
        let steps = f.constant::<P>(STEP.as_ptr() as u64);
        let row = f.lsl_x(distance, size_of_val(&REPEAT[0]).ilog2() as usize);
        let row = f.add_p(positions, row);
        let (a, b) = f.ldp_q(row, 0);
        let [a, b] = [a, b].map(|positions| f.tbl_16b(bytes.cast(), positions.cast()));
        let (a, b) = (f.variable::<B16>(a), f.variable::<B16>(b));
        let by = f.ldr_x_at(steps, distance);
        let by = f.variable(by);
        let again = f.place_here();
        f.stp_q(a.fixed(), b.fixed(), to, 0);
        step(f, to, by);
        let left = f.sub_x(len, by);
        f.set(len, left);
        f.branch_x_imm(len, Cond::Gt, 0, again);

        f.place(next);
        self.advance();
        self.load_last();
        self.f.branch_not_zero(self.count, start);
        self.f.jump(done);

        // The last distance minus 1, which can't be 0. What was the last one is the second one now.
        let f = &mut self.f;
        f.place(special);
        let one_less = f.sub_x_imm(self.recent[1], 1);
        f.branch_zero(one_less, full);
        f.set(distance, one_less);
        let last = f.get(distance);
        f.set(self.recent[0], last);
        let source = f.sub_p(to, distance);
        f.set(from, source);
        f.branch_p(from, Cond::Below, self.output_start, full);
        f.branch_x_imm(distance, Cond::Below, 16, repeat);
        f.jump(far);
    }
}

fn another<T: backend::Type>(f: &mut Builder, of: Var<T>) -> Var<T> {
    let v = f.get(of);
    f.variable(v)
}

fn step(f: &mut Builder, pointer: Var<P>, by: Var<X>) {
    let v = f.add_p(pointer, by);
    f.set(pointer, v);
}

fn step_imm(f: &mut Builder, pointer: Var<P>, by: usize) {
    let v = f.add_p_imm(pointer, by);
    f.set(pointer, v);
}

fn until_done(f: &mut Builder, left: Var<X>, by: usize, again: Label) {
    let v = f.sub_x_imm(left, by);
    f.set(left, v);
    f.branch_x_imm(left, Cond::Gt, 0, again);
}
