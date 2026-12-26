//! Writes new strings, one right after the other.

use super::{ConstantText, SHORT_TEXT, TextVars, length, text_at};
use crate::decode_text::copy;
use backend::{B16, Builder, Cond, P, Val, Var, X};
use std::array::from_fn;

/// How much can be written after the last one.
pub const NEW_TEXT_SLACK: usize = 64;

/// One that isn't finished yet.
#[derive(Clone, Copy)]
pub struct NewString {
    /// Where it starts. The next one comes after it.
    strings: Var<P>,
    /// Where it goes on.
    pub end: Var<P>,
}

impl NewString {
    pub fn new(f: &mut Builder, strings: Var<P>) -> NewString {
        let end = f.get(strings);
        NewString { strings, end: f.variable(end) }
    }

    /// Copies some bytes, which are mostly few. This starts new blocks.
    pub fn append(self, f: &mut Builder, from: Val<P>, len: Val<X>) {
        let done = f.label();
        let bytes = f.ldr_q(from, 0);
        f.str_q(bytes, self.end, 0);
        let (from, len, to) = (f.variable(from), f.variable(len), f.get(self.end));
        let to = f.variable(to);
        let after = f.add_p(self.end, len);
        f.set(self.end, after);
        f.branch_x_imm(len, Cond::BelowEq, 16, done);
        let (from, to, left) = (f.add_p_imm(from, 16), f.add_p_imm(to, 16), f.sub_x_imm(len, 16));
        copy(f, from, to, left);
        f.place(done);
    }

    pub fn append_text(self, f: &mut Builder, text: TextVars) {
        let (start, len) = (text.start(f), length(f, text.first));
        self.append(f, start, len);
    }

    pub fn append_constant(self, f: &mut Builder, text: &ConstantText) {
        let bytes = text.bytes();
        if bytes.len() > 4 * 16 {
            let (from, len) = (f.constant::<P>(bytes.as_ptr() as u64), f.constant::<X>(bytes.len() as u64));
            return self.append(f, from, len);
        }
        for (number, chunk) in bytes.chunks(16).enumerate() {
            let chunk = f.constant::<B16>(from_fn(|i| chunk.get(i).copied().unwrap_or(0)));
            f.str_q(chunk, self.end, number * 16);
        }
        let len = f.constant::<X>(bytes.len() as u64);
        self.skip(f, len);
    }

    /// Goes on after some bytes that were written already.
    pub fn skip(self, f: &mut Builder, bytes: Val<X>) {
        let after = f.add_p(self.end, bytes);
        f.set(self.end, after);
    }

    /// Its two numbers. If it's short, the next one takes its place.
    pub fn finish(self, f: &mut Builder) -> [Val<X>; 2] {
        let len = f.distance(self.end, self.strings);
        let numbers = text_at(f, len, self.strings.fixed());
        let longest = f.constant::<X>(SHORT_TEXT as u64);
        let next = f.select_p(len, Cond::Above, longest, self.end.fixed(), self.strings.fixed());
        f.set(self.strings, next);
        numbers
    }
}
