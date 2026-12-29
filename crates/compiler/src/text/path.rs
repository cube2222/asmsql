//! Values in the names of folders, such as `city=S%C3%A3o%20Paulo`: everything but letters, digits and `-._~` is written as a percent sign and two hexadecimal digits, as in
//! [RFC 3986](https://www.rfc-editor.org/rfc/rfc3986#section-2.1).

use super::{TextVars, length, new::NewString};
use backend::{BitRange, Builder, P, Val, Var, X};
use std::ops::Range;

fn stays(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)
}

/// What's written for each byte in the low 24 bits, and how many bytes that is in the highest 8.
static WRITTEN: [u32; 256] = {
    let digits = b"0123456789ABCDEF";
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let this = byte as u8;
        table[byte] = if this.is_ascii_alphanumeric() || matches!(this, b'-' | b'.' | b'_' | b'~') {
            1 << 24 | this as u32
        } else {
            3 << 24 | (digits[byte & 15] as u32) << 16 | (digits[byte >> 4] as u32) << 8 | b'%' as u32
        };
        byte += 1;
    }
    table
};

/// The memory that the code reads.
pub fn memory() -> Range<usize> {
    let range = WRITTEN.as_ptr_range();
    range.start as usize..range.end as usize
}

/// A simple version.
pub fn simple(text: &[u8]) -> Vec<u8> {
    text.iter().flat_map(|byte| if stays(*byte) { vec![*byte] } else { format!("%{byte:02X}").into_bytes() }).collect()
}

/// The most bytes, from how many the text has.
pub fn longest(len: usize) -> usize {
    3 * len
}

/// Emits it for a single text. This starts new blocks. The new one goes to `strings`, which moves on.
pub fn emit(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let (at, left) = (f.variable(start), f.variable(len));
    let new = NewString::new(f, strings);
    let end = f.label();
    f.branch_zero(left, end);
    let next = f.place_here();
    let byte = f.ldrb(at, 0);
    let table = f.constant::<P>(WRITTEN.as_ptr() as u64);
    let written = f.ldr_w_at(table, byte);
    f.str_w(written, new.end, 0);
    let count = f.ubfx_x(written, BitRange { start: 24, len: 8 });
    new.skip(f, count);
    let after = f.add_p_imm(at, 1);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(end);
    new.finish(f)
}
