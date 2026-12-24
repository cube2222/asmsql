//! Kernels that only JSON needs.

mod finder;
mod nested;

pub use finder::{JsonFindFn, JsonFinder, JsonLines, JsonSearch};

use super::{Rows, Search};
use backend::{B16, Cond, Function};

/// See [`Converter::JsonText`](super::Converter::JsonText).
pub fn texts() -> Function {
    let (mut rows, at) = Rows::new();
    let f = &mut rows.f;
    let unusual = f.label();
    let wanted = [b'"', b'\\'].map(|byte| f.constant::<B16>([byte; 16]));
    let first = f.ldrb(at, 0);
    let from = f.add_p_imm(at, 1);
    let (from, to) = (f.variable(from), f.variable(from));
    f.branch_x_imm(first, Cond::Ne, b'"' as usize, unusual);
    Search { wanted: &wanted, end: rows.end, none: unusual }.run(f, to);
    let last = f.ldrb(to, 0);
    f.branch_x_imm(last, Cond::Ne, b'"' as usize, unusual);
    rows.finish_text(from..to, unusual)
}
