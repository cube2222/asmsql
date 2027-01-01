//! Goes through the values of an array, and looks for keys in each one. The kernels for [rows](super::items) and for [lists](super::collect) only differ in what they do with them.
//!
//! It stays in the same 64 bytes from one object to the next, see [`find`](super::find): a few numbers say where all brackets, quotes and keys are, and those of the next object are
//! among them.

use super::{
    Form,
    find::{Level, Node, Texts},
};
use kernels::generate::lines::json::tokens::BLOCK;
use backend::{Cond, Label, X};
use std::array::from_fn;

impl Texts {
    /// Goes to the first value of an array, or on if there's none.
    pub fn enter_items(&mut self) {
        self.enter(b'[');
        self.skip_spaces();
        let byte = self.f.ldrb(self.at, 0);
        self.f.branch_x_imm(byte, Cond::Eq, b']' as usize, self.missing);
    }

    /// Does everything with the keys of each value of an array, of which the first one starts here. `at_start` comes first for each value, and `at_end` last, when it's right behind the
    /// value. After the last one, it goes on as if there was nothing.
    pub fn each_item(&mut self, node: &Node, mut at_start: impl FnMut(&mut Texts), mut at_end: impl FnMut(&mut Texts)) {
        let done = self.missing;
        let mut start = |texts: &mut Texts| {
            at_start(texts);
            texts.check_here(node);
        };
        let [item, begun, other] = from_fn(|_| self.f.label());
        self.f.place(item);
        start(self);
        self.f.place(begun);
        if !node.keys.is_empty() {
            let [ended, is_complete] = from_fn(|_| self.f.label());
            let byte = self.f.ldrb(self.at, 0);
            self.f.branch_x_imm(byte, Cond::Ne, b'{' as usize, other);
            self.go_on(1);
            let level = Level::new(&mut self.f);
            self.start_object(&level, node.keys.len());
            let next_place = self.each_key(&level, &node.keys, ended, None);

            self.f.place(ended);
            let after = self.f.add_p_imm(level.place, 1);
            self.f.set(self.at, after);
            self.f.branch_zero(level.remaining, is_complete);
            self.missing = is_complete;
            self.look_for_escaped_keys(&level, &node.keys);
            self.missing = done;
            self.f.place(is_complete);
            at_end(self);
            self.to_next();
            start(self);
            self.next_object(&level, node.keys.len(), next_place, begun);
        }
        self.f.place(other);
        if node.unwraps {
            self.leave_out_arrays();
        }
        let [_, end] = self.range(Form::Json);
        self.f.set(self.at, end.fixed());
        at_end(self);
        self.to_next();
        self.f.jump(item);
    }

    /// If another object starts here, and still in the current block, everything about it is known already. For all others, this goes to `begun`.
    fn next_object(&mut self, level: &Level, keys: usize, next_place: Label, begun: Label) {
        let f = &mut self.f;
        let byte = f.ldrb(self.at, 0);
        f.branch_x_imm(byte, Cond::Ne, b'{' as usize, begun);
        let place = f.distance(self.at, level.at);
        f.branch_x_imm(place, Cond::AboveEq, BLOCK, begun);
        // Behind the bracket. The places before it are done.
        let before = f.constant::<X>(u64::MAX - 1);
        let after = f.lsl_x_by(before, place);
        let places = f.orr_x(level.opening, level.closing);
        let places = f.orr_x(places, level.others);
        let places = f.and_x(places, after);
        f.set(level.places, places);
        let (one, all) = (f.mov_x_imm(1), f.constant::<X>((1 << keys) - 1));
        f.set(level.depth, one);
        f.set(level.remaining, all);
        f.set(level.start, self.at.fixed());
        f.jump(next_place);
    }

    /// Goes from the end of a value to the start of the next one.
    pub fn to_next(&mut self) {
        self.skip_spaces();
        let byte = self.f.ldrb(self.at, 0);
        self.f.branch_x_imm(byte, Cond::Ne, b',' as usize, self.missing);
        self.go_on(1);
        self.skip_spaces();
    }
}
