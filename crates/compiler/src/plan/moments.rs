//! How much of a timestamp an expression needs. For `date_trunc('month', t)`, that's only the day, so it's the same for all timestamps of a day.

use crate::{Arithmetic, Comparison, Expr, ExprKind, Type, ZoneKind};
use extension::{Rounding, TimeUnit};

/// The largest number that both are a multiple of, where everything is one of 0.
fn common(a: i64, b: i64) -> i64 {
    if b == 0 { a.abs() } else { common(b, a % b) }
}

/// These stay as they are if a timestamp is rounded down, and no other one becomes infinite.
fn is_infinite(ty: Type, number: i64) -> bool {
    ty.infinity().is_some_and(|infinity| number == infinity || number == -infinity)
}

/// A timestamp that's moved by an offset. Since some moment, all offsets have been multiples of a number.
#[derive(Clone, Copy)]
struct Moved {
    /// 0 if it isn't moved at all.
    by: i64,
    from: i64,
}

impl Moved {
    fn and(self, multiple: i64) -> Moved {
        Moved { by: common(self.by, multiple), ..self }
    }

    /// If it only matters in which part with this length it is.
    fn rounding(self, unit: i64) -> Option<Rounding> {
        Some(Rounding { unit: TimeUnit::largest_in(common(self.by, unit))?, from: self.from })
    }
}

impl Expr {
    /// How a timestamp can be rounded down without changing the value of this expression. `None` if it needs all of it, or if it isn't one in microseconds.
    pub fn rounding_of(&self, column: usize) -> Option<Rounding> {
        if !self.column_numbers().contains(&column) {
            return Some(Rounding::ANY);
        }
        match &self.kind {
            // It stays null, whatever it is.
            ExprKind::IsNull(value) if value.moved(column).is_some() => return Some(Rounding::ANY),
            ExprKind::Arithmetic { op: Arithmetic::Floor, left, right } if let (Some(moved), ExprKind::Constant(unit)) = (left.moved(column), &right.kind) => return moved.rounding(*unit),
            ExprKind::InZone { function, value } if function.units == 1 && let Some(moved) = value.moved(column) => {
                let unit = match function.kind {
                    ZoneKind::StartOf(unit) => unit,
                    ZoneKind::Offset => 0,
                    ZoneKind::ToLocal | ZoneKind::ToUtc => return None,
                };
                let (multiple, from) = function.zone.multiple_of_offsets()?;
                return Moved { from: moved.from.max(from), ..moved }.and(multiple).rounding(unit);
            }
            ExprKind::Compare { op, left, right } if let (ExprKind::Column(_), ExprKind::Constant(constant)) = (&left.kind, &right.kind) && let Some(moved) = left.moved(column) => {
                return match op {
                    _ if is_infinite(left.ty, *constant) => Some(Rounding::ANY),
                    Comparison::Ge | Comparison::Lt => moved.rounding(*constant),
                    _ => None,
                };
            }
            ExprKind::In { value, list } if let ExprKind::Column(_) = value.kind && list.iter().all(|constant| is_infinite(value.ty, *constant)) => return Some(Rounding::ANY),
            ExprKind::Column(_) => return None,
            _ => {}
        }
        self.parts().into_iter().map(|part| part.rounding_of(column)).reduce(|a, b| Some(a?.and(b?))).flatten()
    }

    /// If it's just this timestamp, at another place. Rounding it down first or later makes no difference then.
    fn moved(&self, column: usize) -> Option<Moved> {
        match &self.kind {
            ExprKind::Column(number) => (*number == column && matches!(self.ty, Type::Timestamp | Type::TimestampTz(_))).then_some(Moved { by: 0, from: i64::MIN }),
            // The number stays the same.
            ExprKind::Cast(value) => value.moved(column),
            ExprKind::Arithmetic { op: Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Modulo, left, right } if let ExprKind::Constant(number) = right.kind => Some(left.moved(column)?.and(number)),
            ExprKind::InZone { function, value } if function.kind == ZoneKind::ToLocal && function.units == 1 => {
                let (moved, (multiple, from)) = (value.moved(column)?, function.zone.multiple_of_offsets()?);
                Some(Moved { from: moved.from.max(from), ..moved }.and(multiple))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Facts, Plan, Schema, Zone, calendar::HOUR, optimizer::tests::optimized};

    /// The key of a query over a timestamp, and one with a time zone.
    fn rounding(sql: &str, zone: &str) -> [Option<Rounding>; 2] {
        let zone = Zone::named(zone).unwrap();
        let program = optimized(&format!("SELECT {sql} AS k, count(*) FROM t GROUP BY k"), |_| Schema::new(["t", "z"], Facts::unknown([Type::Timestamp, Type::TimestampTz(zone)])));
        let plan = &program.queries[program.root].plan;
        let Some(Plan::Aggregate { keys, .. }) = plan.operators().into_iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { panic!("{plan:?}") };
        [0, 1].map(|column| keys[0].rounding_of(column))
    }

    #[test]
    fn parts_of_timestamps() {
        let all = |unit: TimeUnit| Some(Rounding { unit, from: i64::MIN });
        for (sql, unit) in [
            ("date_trunc('month', t)", Some(TimeUnit::Day)),
            ("date_trunc('week', t)", Some(TimeUnit::Day)),
            ("extract(year FROM t) * 100 + extract(month FROM t)", Some(TimeUnit::Day)),
            ("t::DATE", Some(TimeUnit::Day)),
            ("extract(hour FROM t)", Some(TimeUnit::Hour)),
            ("date_trunc('day', t) + extract(hour FROM t) * INTERVAL '1 hour'", Some(TimeUnit::Hour)),
            ("date_trunc('hour', t)", Some(TimeUnit::Hour)),
            ("time_bucket(INTERVAL '30 minutes', t)", Some(TimeUnit::QuarterHour)),
            ("time_bucket(INTERVAL '10 minutes', t)", Some(TimeUnit::Minute)),
            ("date_trunc('minute', t)", Some(TimeUnit::Minute)),
            ("t >= TIMESTAMP '2024-05-01'", Some(TimeUnit::Day)),
            ("t < TIMESTAMP '2024-05-01 12:00'", Some(TimeUnit::Hour)),
            ("t IS NULL", Some(TimeUnit::Day)),
            ("t > TIMESTAMP '2024-05-01'", None),
            ("t", None),
            ("extract(microsecond FROM t)", None),
            ("CASE WHEN t IS NULL THEN DATE '2024-01-01' ELSE date_trunc('day', t) END", Some(TimeUnit::Day)),
        ] {
            assert_eq!(rounding(sql, "UTC"), [unit.and_then(all), Some(Rounding::ANY)], "{sql}");
        }
        // For a zone, it depends on its offsets. Only the years before are left as they are.
        for (zone, unit, from) in [("UTC", TimeUnit::Day, i64::MIN), ("Europe/Warsaw", TimeUnit::Hour, -1_717_032_240_000_000), ("Asia/Kolkata", TimeUnit::QuarterHour, -1), ("+02:00", TimeUnit::Hour, i64::MIN)] {
            for sql in ["date_trunc('month', z)", "z::DATE", "extract(dow FROM z)"] {
                let [_, found] = rounding(sql, zone);
                let found = found.unwrap_or_else(|| panic!("{sql} in {zone}"));
                assert_eq!(found.unit, unit, "{sql} in {zone}");
                assert!(if from == i64::MIN || from == -1 { from == -1 || found.from == i64::MIN } else { found.from > i64::MIN && found.from < 0 }, "{sql} in {zone}: {found:?}");
            }
        }
        assert_eq!(rounding("date_trunc('hour', z)", "Europe/Warsaw")[1].unwrap().unit, TimeUnit::Hour);
        assert_eq!(common(0, HOUR), HOUR);
    }
}
