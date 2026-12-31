//! Puts moments together from their days, seconds, and the rest of a second.

use super::generate::{advance, repeat};
use backend::{Builder, Function, P, X};

/// How many moments are made at once.
pub const AT_ONCE: usize = 4;

/// Takes where the days, seconds and rests are, how many units of the result the last two have, how many times there are [`AT_ONCE`] moments, and where they go. The days are in units of the result
/// already, because that way, most writers only have a few different ones. All numbers have 64 bits and a sign, and what doesn't fit is cut off.
///
/// No vector instruction multiplies 64 bits, and doing it in halves took 12% longer than these.
pub fn generate(has_same_unit: bool) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let [days, seconds, rest] = [0; 3].map(|_| f.parameter::<P>());
    let (units, times, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let [second, unit] = [0, 8].map(|at| {
        let unit = f.ldr_x(units, at);
        f.variable(unit)
    });
    repeat(f, times, |f| {
        for at in (0..8 * AT_ONCE).step_by(16) {
            let (days, seconds, rest) = (f.ldp_x(days, at), f.ldp_x(seconds, at), f.ldp_x(rest, at));
            let [a, b] = [(days.0, seconds.0, rest.0), (days.1, seconds.1, rest.1)].map(|(day, seconds, rest)| {
                let until_second = f.madd_x(seconds, second, day);
                if has_same_unit { f.add_x(until_second, rest) } else { f.madd_x(rest, unit, until_second) }
            });
            f.stp_x(a, b, out, at);
        }
        [days, seconds, rest, out].into_iter().for_each(|pointer| advance(f, pointer, 8 * AT_ONCE));
    });
    let nothing = f.mov_x_imm(0);
    f.ret(nothing);
    builder.finish()
}
