//! Kernels that only CSV needs.

mod columns;
mod marks;
mod values;

pub use columns::{ColumnFinder, ColumnSearch, ColumnsFn, LineSearch, LinesFn, MOST_COLUMNS, lines, numbers_after_end};
pub use marks::{Before, MARKED_AT_ONCE, MarkFn, Marked, Marker, UnquoteFn, Unquoted, unquote};
pub use values::{NullsFn, nulls, texts};

use backend::{Builder, P, Val, Var, X};

/// The marks of the 64 bytes that start at this place.
fn marks_from(f: &mut Builder, marks: Var<P>, place: Var<X>) -> Val<X> {
    let number = f.lsr_x(place, 6);
    let from = f.add_p_scaled(marks, number, 3);
    let (low, high) = f.ldp_x(from, 0);
    // Shifts by 64 minus the place in the first number. As that can be 64, it's done in two steps.
    let low = f.lsr_x_by(low, place);
    let high = f.lsl_x(high, 1);
    let ones = f.constant::<X>(u64::MAX);
    let rest = f.eor_x(place, ones);
    let high = f.lsl_x_by(high, rest);
    f.orr_x(low, high)
}

/// How far the next mark is from this place, which can be the place itself. There has to be one. This starts new blocks.
fn mark_after(f: &mut Builder, marks: Var<P>, place: Var<X>) -> Val<X> {
    let (from, found) = (f.variable(place.fixed()), f.label());
    let bits = marks_from(f, marks, from);
    let bits = f.variable(bits);
    f.branch_not_zero(bits, found);
    let more = f.place_here();
    let after = f.add_x_imm(from, 64);
    f.set(from, after);
    let next = marks_from(f, marks, from);
    f.set(bits, next);
    f.branch_zero(next, more);
    f.place(found);
    let distance = f.trailing_zeros_x(bits);
    let distance = f.add_x(from, distance);
    f.sub_x(distance, place)
}
