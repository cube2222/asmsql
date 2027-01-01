//! Looks up how far the local time of a zone is from UTC in its [table](OffsetTable), for the values of a pipeline.

use super::{lanes::{Calculator, Lanes}, rows::Scalar};
use backend::{Builder, D2, Val};
use kernels::generate::zones::OffsetTable;

/// Emits the lookup for four times. Whether one is null makes no difference.
pub fn lanes(c: &mut Calculator, of: &OffsetTable, times: Lanes) -> [Val<D2>; 2] {
    c.wide(times).map(|times| {
        let f = &mut *c.f;
        let [low, high] = [f.fmov_x_d(times.cast()), f.umov_x_high(times)].map(|time| of.found(f, time));
        let low: Val<D2> = f.fmov_d_x(low).cast();
        f.ins_high(low, high)
    })
}

pub fn scalar(f: &mut Builder, of: &OffsetTable, time: Scalar) -> Scalar {
    Scalar { number: of.found(f, time.number), ..time }
}
