//! Kernels for `string_agg`, which put the texts of sorted rows together. Each row comes as a pair of any number and its address, and all rows of a group
//! are next to each other.
//!
//! ```text
//! a, "x"   a, "y"   b, "z"   b, "x"   b, "y"    →    a, "x, y"   b, "z, x, y"
//! ```
//!
//! First, [`TextGroups::Measure`] says how long all of this can get. So nothing ever has to grow, and the new texts come right after each other. The first row of
//! each group then gets the new text in place of its own.

use super::{Bytes, ConstantText, TextVars, new::NewString};
use crate::{KeyEnd, generate::branch_if_different};
use backend::{Builder, Cond, Function, P, Var, X};
use std::mem::offset_of;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TextGroups {
    /// Returns how many bytes the texts of all rows have together. `at` is the word of a row where its text is.
    Measure { at: usize },
    /// Puts them together. A row belongs to the same group as the one before if their first keys are the same, of which some can be `texts`, given by where
    /// they are in a row. There's a separator between any two texts of a group.
    Join { at: usize, group: KeyEnd, texts: Vec<usize>, separator: ConstantText },
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TextGroupState {
    /// Where the pairs of the groups go, which are those of their first rows. There has to be room for all rows.
    pub output: *mut i64,
    /// Where the new texts go. There has to be room for all texts, for a separator after each of them, and for [`TEXT_SLACK`](crate::TEXT_SLACK) bytes more.
    pub strings: *mut u8,
}

/// Takes pairs, how many there are, and everything else. There's at least one.
pub type TextGroupsFn = unsafe extern "C" fn(pairs: *const i64, count: usize, state: *mut TextGroupState) -> usize;

/// How many rows ahead it fetches a text, because it's rarely in the cache.
const AHEAD: usize = 12;

const PAIR: usize = 16;

impl TextGroups {
    pub fn generate(&self) -> Function {
        match self {
            TextGroups::Measure { at } => measure(*at),
            TextGroups::Join { at, group, texts, separator } => join(*at, *group, texts, separator),
        }
    }
}

fn measure(at: usize) -> Function {
    let mut f = Builder::new();
    let (pairs, left) = (f.parameter::<P>(), f.parameter::<X>());
    let zero = f.mov_x_imm(0);
    let all = f.variable(zero);
    let next = f.place_here();
    let row = f.ldr_p(pairs, 8);
    let len = f.ldr_w(row, at * 8);
    let more = f.add_x(all, len);
    f.set(all, more);
    let after = f.add_p_imm(pairs, PAIR);
    f.set(pairs, after);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    let all = f.get(all);
    f.ret(all);
    f.finish()
}

fn join(at: usize, group: KeyEnd, texts: &[usize], separator: &ConstantText) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (pairs, left, state) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let (output, strings) = (f.ldr_p(state, offset_of!(TextGroupState, output)), f.ldr_p(state, offset_of!(TextGroupState, strings)));
    let (output, strings) = (f.variable(output), f.variable(strings));
    let new = NewString::new(f, strings);
    let last = f.sub_x_imm(left, 1);
    let last = f.lsl_x(last, 4);
    let last = f.add_p(pairs, last);
    let last = f.variable(last);
    // The first row of the group, the one before the current one, and that one.
    let row = f.ldr_p(pairs, 8);
    let [first, before, row] = [row; 3].map(|row| f.variable(row));

    let (same, different, next) = (f.label(), f.label(), f.label());
    f.jump(same);

    f.place(next);
    let address = f.ldr_p(pairs, 8);
    f.set(row, address);
    // Only the first bits of the last word belong to the key.
    let ignored = 64 * group.bits.div_ceil(64) - group.bits;
    for number in 0..group.bits.div_ceil(64) {
        // The words of the pairs can be about something else after sorting.
        let [a, b] = [row, before].map(|row| f.ldr_x(row, number * 8));
        let bits = f.eor_x(a, b);
        let bits = if (number + 1) * 64 > group.bits { f.lsr_x(bits, ignored) } else { bits };
        f.branch_not_zero(bits, different);
    }
    for text in texts {
        let [(a, a_rest), (b, b_rest)] = [row, before].map(|row| {
            let place = f.add_bytes(row, text * 8);
            f.ldp_x(place, 0)
        });
        let (a, a_rest, b_rest) = (f.variable(a), f.variable(a_rest), f.variable(b_rest));
        f.branch_x(a, Cond::Ne, b, different);
        branch_if_different(f, a, [a_rest, b_rest], false, different);
    }
    f.jump(same);

    f.place(different);
    finish_group(f, at, separator, new, [first, output]);
    let address = f.get(row);
    f.set(first, address);
    let start = f.get(strings);
    f.set(new.end, start);

    f.place(same);
    // The text of a later row.
    let zero = f.constant::<P>(0);
    let ahead = f.add_p_imm(pairs, AHEAD * PAIR);
    let [distance, most] = [ahead, last.fixed()].map(|place| f.distance(place, zero));
    let ahead = f.select_p(distance, Cond::Below, most, ahead, last.fixed());
    let later = f.ldr_p(ahead, 8);
    let place = f.add_bytes(later, at * 8);
    let later = f.ldr_p(place, 8);
    f.prefetch(later, 0);

    let place = f.add_bytes(row, at * 8);
    let (text_first, text_rest) = f.ldp_x(place, 0);
    let text = TextVars { first: f.variable(text_first), rest: f.variable(text_rest), place: f.variable(place) };
    new.append_text(f, text);
    new.append_constant(f, separator);
    let here = f.get(row);
    f.set(before, here);
    let after = f.add_p_imm(pairs, PAIR);
    f.set(pairs, after);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    finish_group(f, at, separator, new, [first, output]);
    f.str_p(output, state, offset_of!(TextGroupState, output));
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    builder.finish()
}

/// Puts the new text into the first row of the group, and appends that to the output. The separator after the last text doesn't count.
fn finish_group(f: &mut Builder, at: usize, separator: &ConstantText, new: NewString, [first, output]: [Var<P>; 2]) {
    let end = f.sub_p_imm(new.end, separator.bytes().len());
    f.set(new.end, end);
    let [text_first, text_rest] = new.finish(f);
    let place = f.add_bytes(first, at * 8);
    f.stp_x(text_first, text_rest, place, 0);
    let word = f.ldr_x(first, 0);
    f.str_x(word, output, 0);
    f.str_p(first, output, 8);
    let after = f.add_p_imm(output, PAIR);
    f.set(output, after);
}

/// Where the text of a row is, given the address of the row.
///
/// # Safety
/// There has to be one, and only this can use it at the time.
pub unsafe fn text_of<'a>(row: *mut i64, at: usize) -> &'a mut Bytes {
    unsafe { &mut *row.add(at).cast() }
}
