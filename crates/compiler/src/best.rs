//! Generates the kernel that only keeps the best rows of each group, while more of them are still coming. That's for the first rows of each
//! partition, such as those with `rank() OVER (PARTITION BY a ORDER BY b) <= 3`:
//!
//! ```text
//! hash of a → slot → group: how many rows it has, and where these are
//!                             ↓
//!                           the worst of them
//!                           ╱               ╲
//!                      another one       another one         as a heap, so that every row is better than the one above it
//! ```
//!
//! Most rows are only compared with the worst one, and then left out. A better one takes its place in memory, so that the others stay where they
//! are.

use crate::{
    KeyText,
    generate::branch_if_different,
    hash::TextHash,
    text::compare_texts,
    windows::KeyEnd,
};
use backend::{BitRange, Builder, Cond, Function, Label, P, Val, Var, X};
use std::mem::offset_of;

/// Which rows are kept. Rows that are compared have all of their keys at the start, see [`Order`](crate::Order).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BestOfGroups {
    /// The size of a row, in 64-bit integers.
    pub words: usize,
    /// Which rows are in the same group.
    pub group: KeyEnd,
    /// Up to where the keys say which ones of these are better.
    pub order: KeyEnd,
    /// All keys that are text.
    pub texts: Vec<KeyText>,
    /// How many are needed of each group.
    pub rows: usize,
    pub ties: Ties,
    /// The word where each row gets its place in the table, which comes after all keys.
    pub position: usize,
    /// Which bits of a hash count. Anything but all of them is for tests, so that different groups have the same one.
    pub hash_mask: u64,
}

/// What rows count as where all keys of the order are the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ties {
    /// The one that comes first in the table is better, as for `row_number`.
    InOrder,
    /// All of them are as good as the first one, and each of them counts, as for `rank`.
    Same,
    /// The same, but all together only count as one, as for `dense_rank`.
    One,
}

/// The groups that a thread has.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct BestState {
    /// A hash table. Each slot is 0, or the number of a group plus 1, with the last bits of its hash above that.
    pub slots: *mut u64,
    /// How many slots there are, minus 1, and how many bits of a hash don't say which one it is.
    pub mask: u64,
    pub shift: u64,
    /// For each group its hash, how many rows it has, and pointers to these. They have [a fixed size](BestOfGroups::group_size).
    pub groups: *mut u64,
    pub used: u64,
    pub most: u64,
    /// Where rows go that are kept. That can be where they come from.
    pub output: *mut i64,
    /// The place of the first row in the table.
    pub position: u64,
    /// A list of all rows that were replaced by others. It needs room for as many as there are in the input.
    pub replaced: *mut *mut i64,
}

/// Takes rows, and how many there are. Returns how many of them are left if there's no more room for groups, and otherwise 0.
pub type BestFn = unsafe extern "C" fn(rows: *mut i64, count: usize, state: *mut BestState) -> u64;

/// Where a group has its hash, the number of its rows, and pointers to them, in bytes.
const HASH: usize = 0;
const COUNT: usize = 8;
const ROWS: usize = 16;

/// The first digits of pi, and a multiplier that's also used for the [keys of joins](crate::finder).
const SEED: u64 = 0x243f_6a88_85a3_08d3;
const MULTIPLIER: u64 = 0x2545_f491_4f6c_dd1d;

/// Which one of two rows is better.
#[derive(Clone, Copy)]
struct Outcomes {
    better: Label,
    worse: Label,
}

impl BestOfGroups {
    /// How many 64-bit numbers there are for each group.
    pub fn group_size(&self) -> usize {
        ROWS / 8 + self.rows
    }

    pub fn generate(&self) -> Function {
        let mut f = Builder::new();
        let (row, left, state) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
        let done = f.label();
        f.branch_zero(left, done);
        let number = |f: &mut Builder, offset: usize| {
            let number = f.ldr_x(state, offset);
            f.variable(number)
        };
        let pointer = |f: &mut Builder, offset: usize| {
            let pointer = f.ldr_p(state, offset);
            f.variable(pointer)
        };
        let [mask, shift, used, most, position] = [
            offset_of!(BestState, mask),
            offset_of!(BestState, shift),
            offset_of!(BestState, used),
            offset_of!(BestState, most),
            offset_of!(BestState, position),
        ].map(|offset| number(&mut f, offset));
        let [slots, groups, output, replaced] =
            [offset_of!(BestState, slots), offset_of!(BestState, groups), offset_of!(BestState, output), offset_of!(BestState, replaced)].map(|offset| pointer(&mut f, offset));
        let hashes = (self.group.texts > 0).then(|| TextHash::new(&mut f));
        let mut long_texts = vec![];

        let start = f.place_here();
        f.str_x(position.fixed(), row, self.position * 8);
        let (next, append, full) = (f.label(), f.label(), f.label());

        // ---- Finding the group ----
        let mut hash = f.constant::<X>(SEED);
        let mix = |f: &mut Builder, hash: Val<X>, number: Val<X>| {
            let (multiplier, combined) = (f.constant::<X>(MULTIPLIER), f.eor_x(hash, number));
            let (low, high) = (f.mul_x(combined, multiplier), f.umulh_x(combined, multiplier));
            f.eor_x(low, high)
        };
        for (word, shift) in key_words(self.group.bits) {
            let number = f.ldr_x(row, word * 8);
            let number = if shift > 0 { f.lsr_x(number, shift) } else { number };
            hash = mix(&mut f, hash, number);
        }
        let hash = f.variable(hash);
        if let Some(hashes) = &hashes {
            for text in &self.texts[..self.group.texts] {
                let at = f.add_bytes(row, text.at * 8);
                let at = f.variable(at);
                let (number, long) = hashes.hash_at(&mut f, at);
                long_texts.push(long);
                let mixed = mix(&mut f, hash.fixed(), number);
                f.set(hash, mixed);
            }
        }
        if self.hash_mask != u64::MAX {
            let mask = f.constant::<X>(self.hash_mask);
            let some = f.and_x(hash, mask);
            f.set(hash, some);
        }
        let slot = f.lsr_x_by(hash, shift);
        let slot = f.variable(slot);
        let (found, new, probe, other) = (f.label(), f.label(), f.place_here(), f.label());
        let entry = f.ldr_x_at(slots, slot);
        let entry = f.variable(entry);
        f.branch_zero(entry, new);
        let known = f.lsr_x(entry, 32);
        let known = f.variable(known);
        let low_half = BitRange { start: 0, len: 32 };
        let last_bits = f.ubfx_x(hash, low_half);
        f.branch_x(known, Cond::Ne, last_bits, other);
        let size = f.constant::<X>(self.group_size() as u64 * 8);
        let number = f.ubfx_x(entry, low_half);
        let number = f.sub_x_imm(number, 1);
        let group = f.madd_p(groups, number, size);
        let group = f.variable(group);
        let worst = f.ldr_p(group, ROWS);
        let worst = f.variable(worst);
        self.branch_if_other_group(&mut f, row, worst, other);
        f.jump(found);
        f.place(other);
        let after = f.add_x_imm(slot, 1);
        let after = f.and_x(after, mask);
        f.set(slot, after);
        f.jump(probe);

        // ---- Whether it's good enough ----
        f.place(found);
        let count = f.ldr_x(group, COUNT);
        let count = f.variable(count);
        // Without a second one, a group is always full.
        let has_room = (self.rows > 1).then(|| f.label());
        if let Some(has_room) = has_room {
            f.branch_x_imm(count, Cond::Below, self.rows, has_room);
        }
        let better = f.label();
        self.compare(&mut f, row, worst, Outcomes { better, worse: next });
        f.jump(if self.ties == Ties::InOrder { next } else { append });

        // ---- In place of the worst one ----
        f.place(better);
        if self.ties == Ties::One {
            self.branch_if_known(&mut f, row, group, count, append);
        }
        let place = self.move_down(&mut f, row, group);
        if self.ties == Ties::Same && self.rows > 1 {
            // If another one that stays is as bad, so does this one.
            let replace = f.label();
            let new_worst = f.ldr_p(group, ROWS);
            let new_worst = f.variable(new_worst);
            f.branch_zero(place, replace);
            self.compare(&mut f, new_worst, worst, Outcomes { better: replace, worse: replace });
            self.set_row(&mut f, group, place, output.fixed());
            f.jump(append);
            f.place(replace);
        }
        self.set_row(&mut f, group, place, worst.fixed());
        copy(&mut f, self.words, row, worst);
        f.str_p(worst.fixed(), replaced, 0);
        let after = f.add_bytes(replaced, 8);
        f.set(replaced, after);
        f.jump(next);

        // ---- As one more ----
        if let Some(has_room) = has_room {
            f.place(has_room);
            if self.ties == Ties::One {
                self.branch_if_known(&mut f, row, group, count, append);
            }
            let place = self.move_up(&mut f, row, group, count);
            self.set_row(&mut f, group, place, output.fixed());
            let more = f.add_x_imm(count, 1);
            f.str_x(more, group, COUNT);
        }
        f.place(append);
        copy(&mut f, self.words, row, output);
        let after = f.add_bytes(output, self.words * 8);
        f.set(output, after);

        f.place(next);
        let after = f.add_x_imm(position, 1);
        f.set(position, after);
        let after = f.add_bytes(row, self.words * 8);
        f.set(row, after);
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, start);
        f.jump(full);

        // ---- The first one of a group ----
        f.place(new);
        f.branch_x(used, Cond::Eq, most, full);
        let size = f.constant::<X>(self.group_size() as u64 * 8);
        let group = f.madd_p(groups, used, size);
        let group = f.variable(group);
        let one = f.constant::<X>(1);
        f.str_x(hash.fixed(), group, HASH);
        f.str_x(one, group, COUNT);
        f.str_p(output.fixed(), group, ROWS);
        let more = f.add_x_imm(used, 1);
        f.set(used, more);
        let entry = f.lsl_x(hash, 32);
        let entry = f.orr_x(entry, used);
        f.str_x_at(entry, slots, slot);
        f.jump(append);

        if let Some(hashes) = &hashes {
            long_texts.into_iter().for_each(|long| hashes.place(&mut f, long));
        }

        f.place(full);
        f.str_x(used.fixed(), state, offset_of!(BestState, used));
        f.str_x(position.fixed(), state, offset_of!(BestState, position));
        f.str_p(output.fixed(), state, offset_of!(BestState, output));
        f.str_p(replaced.fixed(), state, offset_of!(BestState, replaced));
        f.place(done);
        f.ret(left.fixed());
        f.finish()
    }

    /// Whether two rows with the same hash have different groups.
    fn branch_if_other_group(&self, f: &mut Builder, a: Var<P>, b: Var<P>, other: Label) {
        for (word, shift) in key_words(self.group.bits) {
            let [a, b] = [a, b].map(|row| f.ldr_x(row, word * 8));
            let difference = f.eor_x(a, b);
            let difference = if shift > 0 { f.lsr_x(difference, shift) } else { difference };
            f.branch_not_zero(difference, other);
        }
        for text in &self.texts[..self.group.texts] {
            let [a, b] = [a, b].map(|row| [0, 1].map(|half| load(f, row, text.at + half)));
            f.branch_x(a[0], Cond::Ne, b[0], other);
            branch_if_different(f, a[0], [a[1], b[1]], false, other);
        }
    }

    /// Goes on after this if both rows of a group are equally good.
    fn compare(&self, f: &mut Builder, a: Var<P>, b: Var<P>, Outcomes { better, worse }: Outcomes) {
        // The texts of the group are the same, and so is everything before them.
        let before = self.texts[..self.group.texts].last().map_or(0, |text| text.after);
        let first = before.max(self.group.bits / 64);
        let compare_words = |f: &mut Builder, words: std::ops::Range<usize>, shift: usize| {
            for word in words.clone() {
                let [mut a, mut b] = [a, b].map(|row| f.ldr_x(row, word * 8));
                if word + 1 == words.end && shift > 0 {
                    [a, b] = [a, b].map(|number| f.lsr_x(number, shift));
                }
                let [a, b] = [a, b].map(|number| f.variable(number));
                f.branch_x(a, Cond::Below, b, better);
                f.branch_x(a, Cond::Above, b, worse);
            }
        };
        let mut from = first;
        for text in &self.texts[self.group.texts..self.order.texts] {
            compare_words(f, from..text.after, 0);
            let [a, b] = [a, b].map(|row| [0, 1].map(|half| load(f, row, text.at + half)));
            let order = if text.descending { compare_texts(f, b, a) } else { compare_texts(f, a, b) };
            let (order, zero) = (f.variable(order), f.constant::<X>(0));
            f.branch_x(order, Cond::Lt, zero, better);
            f.branch_x(order, Cond::Gt, zero, worse);
            from = from.max(text.after);
        }
        compare_words(f, from..self.order.bits.div_ceil(64), (64 - self.order.bits % 64) % 64);
        if self.ties == Ties::InOrder {
            compare_words(f, self.position..self.position + 1, 0);
        }
    }

    /// Whether a group already has a row that's as good.
    fn branch_if_known(&self, f: &mut Builder, row: Var<P>, group: Var<P>, count: Var<X>, known: Label) {
        let (next, done) = (f.label(), f.label());
        let (number, zero) = (f.constant::<X>(0), f.constant::<X>(0));
        let number = f.variable(number);
        f.branch_x(count, Cond::Eq, zero, done);
        let start = f.place_here();
        let other = self.row(f, group, number);
        self.compare(f, row, other, Outcomes { better: next, worse: next });
        f.jump(known);
        f.place(next);
        let after = f.add_x_imm(number, 1);
        f.set(number, after);
        f.branch_x(number, Cond::Below, count, start);
        f.place(done);
    }

    fn row(&self, f: &mut Builder, group: Var<P>, number: impl backend::Argument<X>) -> Var<P> {
        let at = f.add_x_imm(number, ROWS / 8);
        let row = f.ldr_p_at(group, at);
        f.variable(row)
    }

    fn set_row(&self, f: &mut Builder, group: Var<P>, number: Var<X>, row: Val<P>) {
        let at = f.add_x_imm(number, ROWS / 8);
        f.str_p_at(row, group, at);
    }

    /// Finds the place of a row in a full heap without the first one, and moves the others up. Returns its number.
    fn move_down(&self, f: &mut Builder, row: Var<P>, group: Var<P>) -> Var<X> {
        let place = f.constant::<X>(0);
        let place = f.variable(place);
        if self.rows == 1 {
            return place;
        }
        let done = f.label();
        let start = f.place_here();
        let twice = f.lsl_x(place, 1);
        let below = f.add_x_imm(twice, 1);
        let below = f.variable(below);
        f.branch_x_imm(below, Cond::AboveEq, self.rows, done);
        let first = self.row(f, group, below);
        let second = f.add_x_imm(below, 1);
        let second = f.variable(second);
        let is_chosen = f.label();
        if self.rows > 2 {
            f.branch_x_imm(second, Cond::AboveEq, self.rows, is_chosen);
            let other = self.row(f, group, second);
            let is_worse = f.label();
            self.compare(f, other, first, Outcomes { better: is_chosen, worse: is_worse });
            f.jump(is_chosen);
            f.place(is_worse);
            f.set(first, other.fixed());
            f.set(below, second.fixed());
        }
        f.place(is_chosen);
        let is_worse = f.label();
        self.compare(f, first, row, Outcomes { better: done, worse: is_worse });
        f.jump(done);
        f.place(is_worse);
        self.set_row(f, group, place, first.fixed());
        f.set(place, below.fixed());
        f.jump(start);
        f.place(done);
        place
    }

    /// Finds the place of one more row, and moves the others down.
    fn move_up(&self, f: &mut Builder, row: Var<P>, group: Var<P>, count: Var<X>) -> Var<X> {
        let place = f.get(count);
        let place = f.variable(place);
        let done = f.label();
        let start = f.place_here();
        f.branch_zero(place, done);
        let above = f.sub_x_imm(place, 1);
        let above = f.lsr_x(above, 1);
        let above = f.variable(above);
        let other = self.row(f, group, above);
        let is_better = f.label();
        self.compare(f, other, row, Outcomes { better: is_better, worse: done });
        f.jump(done);
        f.place(is_better);
        self.set_row(f, group, place, other.fixed());
        f.set(place, above.fixed());
        f.jump(start);
        f.place(done);
        place
    }
}

/// The words with these first bits, and by how much to shift each one so that only those are left.
fn key_words(bits: usize) -> impl Iterator<Item = (usize, usize)> {
    (0..bits.div_ceil(64)).map(move |word| (word, (64 * (word + 1)).saturating_sub(bits)))
}

fn load(f: &mut Builder, row: Var<P>, word: usize) -> Var<X> {
    let number = f.ldr_x(row, word * 8);
    f.variable(number)
}

/// Copies a row, which can be to the same place.
fn copy(f: &mut Builder, words: usize, from: Var<P>, to: Var<P>) {
    for word in 0..words {
        let number = f.ldr_x(from, word * 8);
        f.str_x(number, to, word * 8);
    }
}
