//! Kernels that only CSV needs.

mod columns;
mod marks;

pub use columns::{ColumnFinder, ColumnSearch, ColumnsFn, LineSearch, LinesFn, MOST_COLUMNS, lines, numbers_after_end};
pub use marks::{Before, MARKED_AT_ONCE, MarkFn, Marked, Marker, UnquoteFn, Unquoted, unquote};

use super::{Rows, Search};
use backend::{B16, Cond, Function};

/// See [`Converter::CsvText`](super::Converter::CsvText).
pub fn texts(delimiter: u8) -> Function {
    let (mut rows, at) = Rows::new();
    let f = &mut rows.f;
    let (unusual, quoted, write) = (f.label(), f.label(), f.label());
    let (from, to) = (f.variable(at), f.variable(at));
    let ends = [delimiter, b'\n', b'\r'].map(|byte| f.constant::<B16>([byte; 16]));
    let quote = f.constant::<B16>([b'"'; 16]);

    let first = f.ldrb(at, 0);
    f.branch_x_imm(first, Cond::Eq, b'"' as usize, quoted);
    Search { wanted: &ends, end: rows.end, none: unusual }.run(f, to);
    let len = f.distance(to, from);
    f.branch_zero(len, unusual);
    f.jump(write);

    f.place(quoted);
    let start = f.add_p_imm(from, 1);
    f.set(from, start);
    f.set(to, start);
    Search { wanted: &[quote], end: rows.end, none: unusual }.run(f, to);
    // Two of them are one in the text.
    let after = f.ldrb(to, 1);
    f.branch_x_imm(after, Cond::Eq, b'"' as usize, unusual);
    let len = f.distance(to, from);
    f.branch_zero(len, unusual);

    f.place(write);
    rows.finish_text(from..to, unusual)
}
