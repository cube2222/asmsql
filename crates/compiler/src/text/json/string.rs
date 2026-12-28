//! Writes a text as a string in JSON: with quotes, and with escapes for what can't be in there.
//!
//! ```text
//! a "b"⏎   →   "a \"b\"\n"
//! ```
//!
//! The kernel copies 16 bytes at a time, up to the next one that needs an escape. That one is looked up in a table.

use crate::text::{TextVars, length, new::NewString};
use backend::{B16, Builder, Cond, P, Val, Var, X};
use std::{ops::Range, sync::LazyLock};

/// A simple version.
pub fn simple(text: &[u8]) -> Vec<u8> {
    [b"\"", &escaped(text)[..], b"\""].concat()
}

/// Without the quotes.
pub fn escaped(text: &[u8]) -> Vec<u8> {
    text.iter().flat_map(|byte| escape(*byte).unwrap_or_else(|| vec![*byte])).collect()
}

/// `None` if the byte stays as it is.
fn escape(byte: u8) -> Option<Vec<u8>> {
    let short = match byte {
        b'"' | b'\\' => byte,
        b'\n' => b'n',
        b'\r' => b'r',
        b'\t' => b't',
        8 => b'b',
        12 => b'f',
        ..b' ' => return Some(format!("\\u{byte:04x}").into_bytes()),
        _ => return None,
    };
    Some(vec![b'\\', short])
}

/// The most bytes, from how many the text has.
pub fn longest(len: usize) -> usize {
    6 * len + 2
}

/// For each byte that needs one, the escape in the first bytes, and how long it is in the last one.
static ESCAPES: LazyLock<[[u8; 8]; b'\\' as usize + 1]> = LazyLock::new(|| {
    std::array::from_fn(|byte| {
        let (mut entry, escape) = ([0; 8], escape(byte as u8).unwrap_or_default());
        entry[..escape.len()].copy_from_slice(&escape);
        entry[7] = escape.len() as u8;
        entry
    })
});

/// The memory that the kernel reads apart from its input.
pub fn memory() -> Range<usize> {
    let range = ESCAPES.as_ptr_range();
    range.start as usize..range.end as usize
}

/// Emits it for a single text, whose new version goes to `strings`, which moves on. This starts new blocks.
pub fn emit(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let (at, left) = (f.variable(start), f.variable(len));
    let new = NewString::new(f, strings);
    let quote = |f: &mut Builder| {
        let quote = f.constant::<X>(b'"' as u64);
        f.strb(quote, new.end, 0);
        let one = f.constant::<X>(1);
        new.skip(f, one);
    };
    quote(f);
    let done = f.label();
    f.branch_zero(left, done);

    let next = f.place_here();
    let bytes = f.ldr_q(at, 0);
    f.str_q(bytes, new.end, 0);
    let bytes: Val<B16> = bytes.cast();
    let [quotes, slashes, spaces] = [b'"', b'\\', b' '].map(|byte| f.constant::<B16>([byte; 16]));
    let (quotes, slashes, below) = (f.cmeq_16b(bytes, quotes), f.cmeq_16b(bytes, slashes), f.cmhi_16b(spaces, bytes));
    let special: Val<B16> = f.orr(quotes, slashes);
    let special: Val<B16> = f.orr(special, below);
    let special = f.shrn_8b(special.cast(), 4);
    let special = f.fmov_x_d(special);
    // Without any, that's 16.
    let first = f.trailing_zeros_x(special);
    let first = f.lsr_x(first, 2);
    let count = f.select_x(first, Cond::Below, left, first, left.fixed());
    new.skip(f, count);
    let after = f.add_p(at, count);
    f.set(at, after);
    let fewer = f.sub_x(left, count);
    f.set(left, fewer);
    f.branch_zero(fewer, done);
    f.branch_x_imm(count, Cond::Eq, 16, next);

    let (byte, escapes) = (f.ldrb(at, 0), f.constant::<P>(ESCAPES.as_ptr() as u64));
    let entry = f.add_p_scaled(escapes, byte, 3);
    let entry = f.ldr_x(entry, 0);
    f.str_x(entry, new.end, 0);
    let len = f.lsr_x(entry, 56);
    new.skip(f, len);
    let after = f.add_p_imm(at, 1);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(fewer, next);

    f.place(done);
    quote(f);
    new.finish(f)
}
