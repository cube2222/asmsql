//! Generates the kernels that find the strings of a Parquet page. Long ones stay where they are, unless they have to be
//! put together first.

use crate::text::{SHORT_TEXT, Text};
use backend::{B16, Builder, Cond, Function, P, Q, Val, Var, X};
use std::mem::offset_of;

/// How a page stores its strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextDecoder {
    /// Each one comes after its length, which has 32 bits.
    Plain,
    /// One comes right after the other, and their lengths are somewhere else.
    Lengths,
    /// Anywhere, and both their addresses and their lengths are known.
    Addresses,
    /// Like `Lengths`, but if a string starts like the one before, these bytes are left out. So all strings are put together in
    /// a buffer.
    Shared,
}

/// Where the strings are.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TextInput {
    /// The next string, or its length if that comes first, or its address. Kernels move it past what they've read.
    pub next: *const u8,
    /// The lengths of the strings, without the bytes that are left out. [`TextDecoder::Plain`] doesn't need them, and the
    /// others here are only for [`TextDecoder::Shared`].
    pub lengths: *const u32,
    /// How many bytes are left out of each string.
    pub shared: *const u32,
    /// The string before the first one.
    pub before: *const u8,
    /// Where to put the strings, one right after the other.
    pub buffer: *mut u8,
}

/// Takes the input, how many strings to read (at least one), and where to write them. Always returns 0.
///
/// May read up to [`TEXT_DECODE_SLACK`] bytes after the end of any string, and write as many after the last one in the
/// buffer.
pub type TextDecodeFn = unsafe extern "C" fn(*mut TextInput, usize, *mut Text) -> u64;

/// Strings are copied in steps of this size.
pub const TEXT_DECODE_SLACK: usize = 32;

impl TextDecoder {
    pub const ALL: [TextDecoder; 4] = [TextDecoder::Plain, TextDecoder::Lengths, TextDecoder::Addresses, TextDecoder::Shared];

    pub fn generate(self) -> Function {
        let mut f = Builder::new();
        let (input, left, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
        let mut pointer = |field: usize| {
            let pointer = f.ldr_p(input, field);
            f.variable(pointer)
        };
        let next = pointer(offset_of!(TextInput, next));
        let [lengths, shared, before, buffer] =
            [offset_of!(TextInput, lengths), offset_of!(TextInput, shared), offset_of!(TextInput, before), offset_of!(TextInput, buffer)].map(pointer);

        // The first bytes of the string before. They stay in a register, because loading what was just written in several
        // parts takes long.
        let starts_with = (self == TextDecoder::Shared).then(|| {
            let bytes = f.ldr_q(before, 0);
            f.variable::<B16>(bytes.cast())
        });
        let start = f.place_here();
        match self {
            TextDecoder::Plain => {
                // Where the next string is depends on this load, so it doesn't wait for anything else.
                let len = f.ldr_w(next, 0);
                let address = f.add_p_imm(next, 4);
                let (first, rest) = f.ldp_x(next, 0);
                write(&mut f, len, first, rest, address, out);
                let after = f.add_p(address, len);
                f.set(next, after);
            }
            TextDecoder::Lengths => {
                let len = load_next(&mut f, lengths);
                write_from(&mut f, len, next.fixed(), out);
                let after = f.add_p(next, len);
                f.set(next, after);
            }
            TextDecoder::Addresses => {
                let len = load_next(&mut f, lengths);
                let address = f.ldr_p(next, 0);
                write_from(&mut f, len, address, out);
                advance(&mut f, next, 8);
            }
            TextDecoder::Shared => {
                let [same, more] = [shared, lengths].map(|lengths| {
                    let len = load_next(&mut f, lengths);
                    f.variable(len)
                });
                let len = f.add_x(same, more);
                let len = f.variable(len);
                let (table, most) = (f.constant::<P>(AFTER.as_ptr() as u64), f.constant::<X>(16));
                let row = f.select_x(same, Cond::Above, most, most, same);
                let (new, places) = (f.ldr_q(next, 0), f.ldr_q_at(table, row));
                let bytes = starts_with.unwrap();
                let joined = f.tbx_16b(bytes, new.cast(), places.cast());
                f.set(bytes, joined);
                let (low, high) = (f.fmov_x_d(joined.cast()), f.ext_16b(joined, joined, 4));
                let (first, rest) = (f.add_x_lsl(len, low, 32), f.fmov_x_d(high.cast()));
                write(&mut f, len.fixed(), first, rest, buffer.fixed(), out);
                f.str_q(joined.cast::<Q>(), buffer, 0);

                let done = f.label();
                f.branch_x_imm(len, Cond::BelowEq, 16, done);
                let (from, to, left) = (f.add_p_imm(before, 16), f.add_p_imm(buffer, 16), f.sub_or_zero_x(same, most));
                copy(&mut f, from, to, left);
                let to = f.add_p(buffer, same);
                copy(&mut f, next.fixed(), to, more.fixed());
                f.place(done);
                f.set(before, buffer.fixed());
                let after = f.add_p(buffer, len);
                f.set(buffer, after);
                let after = f.add_p(next, more);
                f.set(next, after);
            }
        }
        advance(&mut f, out, size_of::<Text>());
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, start);

        f.str_p(next, input, offset_of!(TextInput, next));
        let ok = f.mov_x_imm(0);
        f.ret(ok);
        f.finish()
    }
}

fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let next = f.add_p_imm(pointer, by);
    f.set(pointer, next);
}

fn load_next(f: &mut Builder, lengths: Var<P>) -> Val<X> {
    let len = f.ldr_w(lengths, 0);
    advance(f, lengths, 4);
    len
}

/// Copies whole vectors. This starts new blocks.
fn copy(f: &mut Builder, from: Val<P>, to: Val<P>, len: Val<X>) {
    let (from, to, left) = (f.variable(from), f.variable(to), f.variable(len));
    let end = f.label();
    f.branch_zero(left, end);
    let start = f.place_here();
    let (a, b) = f.ldp_q(from, 0);
    f.stp_q(a, b, to, 0);
    advance(f, from, TEXT_DECODE_SLACK);
    advance(f, to, TEXT_DECODE_SLACK);
    let fewer = f.sub_x_imm(left, TEXT_DECODE_SLACK);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, start);
    f.place(end);
}

/// By how many bytes stay, which bytes of another vector come after them.
static AFTER: [[u8; 16]; 17] = {
    let mut table = [[0xff; 16]; 17];
    let mut stay = 0;
    while stay < 16 {
        let mut i = stay;
        while i < 16 {
            table[stay][i] = (i - stay) as u8;
            i += 1;
        }
        stay += 1;
    }
    table
};

/// The bits of a short string with each length. The others have to be 0.
static BITS: [[u64; 2]; SHORT_TEXT + 1] = {
    let mut bits = [[u64::MAX; 2]; SHORT_TEXT + 1];
    let mut len = 0;
    while len < SHORT_TEXT {
        let all = (1u128 << (32 + 8 * len)) - 1;
        bits[len] = [all as u64, (all >> 64) as u64];
        len += 1;
    }
    bits
};

/// Writes the string at an address.
fn write_from(f: &mut Builder, len: Val<X>, address: Val<P>, out: Var<P>) {
    let (start, rest) = (f.ldr_x(address, 0), f.ldur_x(address, 4));
    let first = f.add_x_lsl(len, start, 32);
    write(f, len, first, rest, address, out);
}

/// Writes a string, given its length together with its first 4 bytes, and the 8 bytes after them. There's no branch for
/// short ones, because they are often mixed with others.
fn write(f: &mut Builder, len: Val<X>, first: Val<X>, rest: Val<X>, address: Val<P>, out: Var<P>) {
    let (bits, longest) = (f.constant::<P>(BITS.as_ptr() as u64), f.constant::<X>(SHORT_TEXT as u64));
    let row = f.select_x(len, Cond::Above, longest, longest, len);
    let bits = f.add_p_scaled(bits, row, 4);
    let (first_bits, rest_bits) = f.ldp_x(bits, 0);
    let (first, rest) = (f.and_x(first, first_bits), f.and_x(rest, rest_bits));
    let zero = f.constant::<P>(0);
    let address = f.distance(address, zero);
    let rest = f.select_x(len, Cond::Above, longest, address, rest);
    f.stp_x(first, rest, out, 0);
}
