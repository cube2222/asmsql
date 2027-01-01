//! The order of lists. Their bytes don't have it, because numbers start with their last byte, and the number of values comes first. So sorting and comparing go by a
//! text that's made from the list, whose bytes are in the same order as the lists:
//!
//! ```text
//! 1 and the value    for each value. Numbers start with their first byte, without a sign. Texts and lists end with 0
//! 2                  for each null, so they come after all others
//! 0                  at the end, so a list comes before all others that start with it
//! ```
//!
//! ```text
//! ['ab', NULL]  →  01 61 62 00 | 02 | 00
//! [[7], []]     →  01 01 80000007 00 | 01 00 | 00
//! ```
//!
//! In texts, the bytes 0 and 1 are written as 1 1 and 1 2, so that 0 is always the end. No key is the start of another one, so anything can come after it, such as
//! the list itself for `min` and `max`.

use super::{Item, List, TextVars, look::{Entry, ListVars, for_each}};
use crate::{ColumnType, Type, float_order, text::{NewString, length, text_at}};
use backend::{B16, BitRange, Builder, Cond, Mask, P, Val, Var, X};
use kernels::generate::lists::{END_WIDTH, START, entry_width};

const END: u8 = 0;
const VALUE: u8 = 1;
const NULL: u8 = 2;

/// The last byte that has to be written in another way.
const LAST_ESCAPED: u8 = 1;

/// The most bytes that the key of a list can have, from its own length.
pub fn longest(len: usize, with_list: bool) -> usize {
    2 * len.max(START) + if with_list { len + END_WIDTH } else { 0 }
}

/// A simple version.
pub fn write_simple(list: List, key: &mut Vec<u8>) {
    for item in list.iter() {
        key.push(if item.is_some() { VALUE } else { NULL });
        match (item, list.of) {
            (None, _) => {}
            (Some(Item::Bytes(bytes)), Type::List(of)) => write_simple(List::new(*of, bytes), key),
            (Some(Item::Bytes(bytes)), _) => {
                bytes.iter().for_each(|byte| if *byte <= LAST_ESCAPED { key.extend([LAST_ESCAPED, byte + 1]) } else { key.push(*byte) });
                key.push(END);
            }
            (Some(Item::Number(number)), of) => {
                let order = if of.is_float() { float_order(number, of.stored()) } else { number };
                match of.stored() {
                    ColumnType::Int32 => key.extend((order as i32 ^ i32::MIN).to_be_bytes()),
                    _ => key.extend((order ^ i64::MIN).to_be_bytes()),
                }
            }
        }
    }
    key.push(END);
}

/// Writes the key of a list to `strings`, which moves on. This starts new blocks.
pub fn emit(f: &mut Builder, of: Type, text: TextVars, with_list: bool, strings: Var<P>) -> [Val<X>; 2] {
    let new = NewString::new(f, strings);
    let list = ListVars::new(f, text);
    write(f, of, list, new.end);
    if with_list {
        new.append_text(f, text);
        let len = length(f, text.first);
        f.str_w(len, new.end, 0);
        advance(f, new.end, END_WIDTH);
    }
    new.finish(f)
}

/// The list at the end of its key.
pub fn emit_list(f: &mut Builder, key: TextVars) -> [Val<X>; 2] {
    let (start, len) = (key.start(f), length(f, key.first));
    let end = f.add_p(start, len);
    let end = f.sub_p_imm(end, END_WIDTH);
    let len = f.ldr_w(end, 0);
    let start = f.sub_p(end, len);
    text_at(f, len, start)
}

fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let after = f.add_p_imm(pointer, by);
    f.set(pointer, after);
}

fn write_byte(f: &mut Builder, byte: u8, to: Var<P>) {
    let byte = f.constant::<X>(byte as u64);
    f.strb(byte, to, 0);
    advance(f, to, 1);
}

/// Goes through the values, and does the same for those that are lists.
fn write(f: &mut Builder, of: Type, list: ListVars, to: Var<P>) {
    for_each(f, of, list, &mut |f, _, entry| match entry {
        Entry::Null => write_byte(f, NULL, to),
        Entry::Number(number) => write_number(f, of, number, to),
        Entry::Bytes { start, len } => {
            write_byte(f, VALUE, to);
            if let Type::List(of) = of {
                let list = ListVars::at(f, start);
                write(f, *of, list, to);
            } else {
                write_text(f, start, len, to);
                write_byte(f, END, to);
            }
        }
    });
    write_byte(f, END, to);
}

fn write_number(f: &mut Builder, of: Type, number: Var<X>, to: Var<P>) {
    let bits = entry_width(of) as u32 * 8;
    let mut order = f.get(number);
    if of.is_float() {
        // Lists only have a single NaN, which is already the largest number.
        let size = f.and_x_imm(number, Mask(BitRange { start: 0, len: bits - 1 }));
        let zero = f.constant::<X>(0);
        let negative = f.sub_x(zero, size);
        order = f.select_x(number, Cond::Lt, zero, negative, size);
    }
    let sign = f.constant::<X>(1 << (bits - 1));
    let order = f.eor_x(order, sign);
    if bits == 64 {
        write_byte(f, VALUE, to);
        let bytes = f.rev_x(order);
        f.str_x(bytes, to, 0);
        return advance(f, to, 8);
    }
    let order = f.and_x_imm(order, Mask(BitRange { start: 0, len: 32 }));
    let value = f.constant::<X>((VALUE as u64) << 32);
    let all = f.orr_x(order, value);
    let all = f.lsl_x(all, 24);
    let bytes = f.rev_x(all);
    f.str_x(bytes, to, 0);
    advance(f, to, 5);
}

/// Copies the bytes of a text, and writes some of them in another way.
fn write_text(f: &mut Builder, from: Var<P>, left: Var<X>, to: Var<P>) {
    let done = f.label();
    let next = f.place_here();
    f.branch_zero(left, done);
    let bytes = f.ldr_q(from, 0);
    f.str_q(bytes, to, 0);
    let first_plain = f.constant::<B16>([LAST_ESCAPED + 1; 16]);
    let others = f.cmhi_16b(first_plain, bytes.cast::<B16>());
    let others = f.nibbles_16b(others);
    let others = f.fmov_x_d(others);
    // If there's none, that's all 16 bytes.
    let zeros = f.trailing_zeros_x(others);
    let plain = f.lsr_x(zeros, 2);
    let sixteen = f.constant::<X>(16);
    let size = f.select_x(left, Cond::Below, sixteen, left.fixed(), sixteen);
    let plain = f.select_x(plain, Cond::Below, size, plain, size);
    let is_all = f.compare_x(plain, Cond::Eq, size);
    for pointer in [from, to] {
        let after = f.add_p(pointer, plain);
        f.set(pointer, after);
    }
    let fewer = f.sub_x(left, plain);
    f.set(left, fewer);
    f.branch_not_zero(is_all, next);

    let byte = f.ldrb(from, 0);
    let byte = f.add_x_imm(byte, 1);
    let escape = f.constant::<X>(LAST_ESCAPED as u64);
    f.strb(escape, to, 0);
    f.strb(byte, to, 1);
    advance(f, from, 1);
    advance(f, to, 2);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
}
