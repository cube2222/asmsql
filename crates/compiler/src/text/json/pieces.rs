//! Puts a new value together from pieces of others, without any spaces between its values. That's what all [changes](super::change) have in common:
//!
//! ```text
//! {"a": 1, "b": 2, "c": 3}    without `b`
//! {"a": 1,|       |"c": 3}    two pieces
//! {"a":1,"c":3}
//! ```
//!
//! It copies 64 bytes at a time, and one bit for each of them says whether it's a space outside of strings. Mostly there are none. If there are some, a table closes the gaps, for 8
//! bytes at a time.
//!
//! Where two pieces meet, a comma can be missing or left over. So whoever finds the pieces doesn't have to know whether a value is the first or the last one:
//!
//! - One at the start of a piece is left out after a bracket that opens something, and after another comma.
//! - One at the end is left out before a bracket that closes something.

use super::find::first_bits;
use crate::{
    lines::json::tokens::{BLOCK, any, bits, is, load, without_escaped},
    text::new::NewString,
};
use backend::{B16, BitRange, Builder, Cond, D, P, Val, Var, X};
use std::{array::from_fn, ops::Range};

/// For each byte with a bit for 8 others, the places of those whose bit is set. After them, there are places that don't exist.
static KEPT: [[u8; 8]; 256] = {
    let mut table = [[0x80; 8]; 256];
    let mut bits = 0;
    while bits < 256 {
        let (mut place, mut count) = (0, 0);
        while place < 8 {
            if bits >> place & 1 == 1 {
                table[bits][count] = place;
                count += 1;
            }
            place += 1;
        }
        bits += 1;
    }
    table
};

/// What comes between pieces of the texts. All of them have enough bytes after them, as a [text](super::super::TEXT_SLACK) has.
static SIGNS: [[u8; 2 * BLOCK]; 5] = {
    let mut all = [[b' '; 2 * BLOCK]; 5];
    (all[0][0], all[1][0], all[2][0], all[3][0], all[3][1], all[4][0]) = (b',', b'[', b']', b'"', b':', b'"');
    all
};

#[derive(Clone, Copy)]
pub enum Sign {
    Comma,
    OpensArray,
    ClosesArray,
    /// The end of a key, with the colon.
    EndsKey,
    Quote,
}

pub fn memory() -> Vec<Range<usize>> {
    let (kept, signs) = (KEPT.as_ptr_range(), SIGNS.as_ptr_range());
    vec![kept.start as usize..kept.end as usize, signs.start as usize..signs.end as usize]
}

/// Where the pieces are, each with its start and its end.
#[derive(Clone, Copy)]
pub struct Pieces {
    first: Var<P>,
    next: Var<P>,
}

/// What it takes to note a piece.
const PIECE: usize = 16;

/// Of a string without its quotes.
pub const LONGEST_PART: usize = 60;

/// No address has this bit, so it can say something else in the end of a piece.
const IS_TEXT: u64 = 1 << 63;

impl Pieces {
    /// The most that a value can have. There's always room for a few more at the end.
    pub const MOST: usize = 256;

    /// The memory for them.
    pub const BYTES: usize = (Pieces::MOST + 16) * PIECE;

    /// `first` is where they can be.
    pub fn new(f: &mut Builder, first: Val<P>) -> Pieces {
        Pieces { first: f.variable(first), next: f.uninitialized() }
    }

    pub fn start(self, f: &mut Builder) {
        f.set(self.next, self.first.fixed());
    }

    /// Adds what's between these places, which can be nothing.
    pub fn add(self, f: &mut Builder, from: Val<P>, to: Val<P>) {
        f.stp_p(from, to, self.next, 0);
        let next = f.add_p_imm(self.next, PIECE);
        f.set(self.next, next);
    }

    /// Adds a part of a string, which keeps its spaces. It has at most [`LONGEST_PART`] bytes.
    pub fn add_text(self, f: &mut Builder, from: Val<P>, to: Val<P>) {
        let is_text = f.constant::<X>(IS_TEXT);
        let to = f.add_p(to, is_text);
        self.add(f, from, to);
    }

    pub fn add_sign(self, f: &mut Builder, sign: Sign) {
        let len = if let Sign::EndsKey = sign { 2 } else { 1 };
        let from = SIGNS[sign as usize].as_ptr() as u64;
        let [from, to] = [from, from + len].map(|place| f.constant::<P>(place));
        self.add(f, from, to);
    }

    /// How many bytes of [`Pieces::BYTES`] are used.
    pub fn len(self, f: &mut Builder) -> Val<X> {
        f.distance(self.next, self.first)
    }

    /// Writes all pieces.
    pub fn put_together(self, f: &mut Builder, new: NewString) {
        let out = new.end;
        let (start, piece) = (f.variable(out.fixed()), f.variable(self.first.fixed()));
        let [next, others, done] = from_fn(|_| f.label());
        f.place(next);
        f.branch_p(piece, Cond::Eq, self.next, done);
        let (from, to) = f.ldp_p(piece, 0);
        let (from, to) = (f.variable(from), f.variable(to));
        let after = f.add_p_imm(piece, PIECE);
        f.set(piece, after);
        let len = f.distance(to, from);
        f.branch_x_imm(len, Cond::Ge, 0, others);
        let is_text = f.constant::<X>(IS_TEXT);
        let len = f.eor_x(len, is_text);
        // In a broken text, a piece can also end before it starts.
        f.branch_x_imm(len, Cond::Above, LONGEST_PART, next);
        new.append(f, from.fixed(), len);
        f.jump(next);

        f.place(others);
        let len = f.distance(to, from);
        f.branch_zero(len, next);
        meet(f, start, from, out);
        copy(f, from, to, out);
        f.jump(next);
        f.place(done);
    }
}

/// Leaves out a comma where the next piece meets the one before.
fn meet(f: &mut Builder, start: Var<P>, from: Var<P>, out: Var<P>) {
    let [starts_with_comma, met] = from_fn(|_| f.label());
    f.branch_p(out, Cond::Eq, start, met);
    let last = f.sub_p_imm(out, 1);
    let last = f.variable(last);
    let first = f.ldrb(from, 0);
    f.branch_x_imm(first, Cond::Eq, b',' as usize, starts_with_comma);
    // The brackets of both kinds only differ in this bit.
    let bit = f.constant::<X>((b'[' ^ b'{') as u64);
    let folded = f.orr_x(first, bit);
    f.branch_x_imm(folded, Cond::Ne, b'}' as usize, met);
    let before = f.ldrb(last, 0);
    f.branch_x_imm(before, Cond::Ne, b',' as usize, met);
    f.set(out, last.fixed());
    f.jump(met);

    f.place(starts_with_comma);
    let before = f.ldrb(last, 0);
    let bit = f.constant::<X>((b'[' ^ b'{') as u64);
    let folded = f.orr_x(before, bit);
    let is_open = f.compare_x_imm(folded, Cond::Eq, b'{' as usize);
    let is_comma = f.compare_x_imm(before, Cond::Eq, b',' as usize);
    let left_out = f.orr_x(is_open, is_comma);
    let after = f.add_p(from, left_out);
    f.set(from, after);
    f.place(met);
}

/// Copies what's between two places, which starts outside of any string. This writes up to 64 bytes more.
fn copy(f: &mut Builder, from: Var<P>, to: Var<P>, out: Var<P>) {
    let [has_slashes, known, has_gaps, next_block, done] = from_fn(|_| f.label());
    let zero = f.mov_x_imm(0);
    let (in_string, is_escaped) = (f.variable(zero), f.variable(zero));
    let block = f.place_here();
    let left = f.distance(to, from);
    f.branch_x_imm(left, Cond::Le, 0, done);
    let bytes = load(f, from.fixed());
    let visible = f.constant::<B16>([b' ' + 1; 16]);
    let spaces = bytes.map(|bytes| f.cmhi_16b(visible, bytes));
    let quotes = is(f, bytes, b'"');
    let [spaces, quotes] = [spaces, quotes].map(|hits| {
        let hits = bits(f, hits);
        f.variable(hits)
    });
    let slashes = is(f, bytes, b'\\');
    let bytes = bytes.map(|bytes| f.variable(bytes));
    let slashes = any(f, slashes);
    let slashes = f.orr_x(slashes, is_escaped);
    f.branch_not_zero(slashes, has_slashes);

    f.place(known);
    // An odd number of quotes up to here means that it's in a string.
    let ones = f.constant::<D>(u64::MAX);
    let odd = f.fmov_d_x(quotes);
    let odd = f.pmull_1q(odd, ones);
    let odd = f.fmov_x_d(odd.cast());
    let in_strings = f.eor_x(odd, in_string);
    let last = f.asr_x(in_strings, 63);
    f.set(in_string, last);
    let gaps = f.bic_x(spaces, in_strings);
    let left = f.distance(to, from);
    let inside = first_bits(f, left);
    let kept = f.bic_x(inside, gaps);
    let kept = f.variable(kept);
    let gaps = f.and_x(gaps, inside);
    f.branch_not_zero(gaps, has_gaps);
    for (number, half) in [0, 2].into_iter().enumerate() {
        f.stp_q(bytes[half].fixed(), bytes[half + 1].fixed(), out, number * 32);
    }
    let (left, most) = (f.distance(to, from), f.constant::<X>(BLOCK as u64));
    let written = f.select_x(left, Cond::Lt, most, left, most);
    let after = f.add_p(out, written);
    f.set(out, after);
    f.place(next_block);
    let after = f.add_p_imm(from, BLOCK);
    f.set(from, after);
    f.jump(block);

    // Where each 8 bytes go only depends on how many stay before them.
    f.place(has_gaps);
    let kept_bytes = f.fmov_d_x(kept);
    let counts = f.cnt_8b(kept_bytes);
    let counts = f.fmov_x_d(counts);
    let ones = f.constant::<X>(0x0101_0101_0101_0101);
    let ends = f.mul_x(counts, ones);
    let ends = f.variable(ends);
    let starts = f.lsl_x(ends, 8);
    let (table, second_half) = (f.constant::<P>(KEPT.as_ptr() as u64), f.constant::<B16>([8; 16]));
    for number in 0..8 {
        let bits = f.ubfx_x(kept, BitRange { start: 8 * number, len: 8 });
        let places = f.ldr_d_at(table, bits).cast::<B16>();
        let places = if number % 2 == 1 { f.orr(places, second_half) } else { places };
        let moved = f.tbl_16b(bytes[number as usize / 2].fixed(), places);
        let start = f.ubfx_x(starts, BitRange { start: 8 * number, len: 8 });
        let place = f.add_p(out, start);
        f.str_d(moved.cast(), place, 0);
    }
    let all = f.lsr_x(ends, 56);
    let after = f.add_p(out, all);
    f.set(out, after);
    f.jump(next_block);

    let was_rare = f.set_rare(true);
    f.place(has_slashes);
    let slashes = is(f, bytes.map(|bytes| bytes.fixed()), b'\\');
    let slashes = bits(f, slashes);
    let outer = without_escaped(f, quotes.fixed(), slashes, is_escaped);
    f.set(quotes, outer);
    f.jump(known);
    f.set_rare(was_rare);
    f.place(done);
}
