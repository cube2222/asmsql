//! About how many different values something can have. That's only good for estimates, because a broken file can have others than it says.

use crate::{Bounds, DateFunction, Expr, ExprKind, ZoneKind};

impl Expr {
    /// At most how many there are, with null as one of them, given what's known about the columns of its input.
    ///
    /// For a column, that's how many numbers there are between its smallest and its largest one. What's calculated can't have more of them than what it's made from, such as a date that
    /// becomes a timestamp. And `date_trunc('month', d)` has at most one for each month.
    pub fn most_different(&self, input: &dyn Fn(usize) -> Bounds) -> usize {
        let Bounds { min, max, nullable } = self.bounds(input);
        // If it's never twice within so many numbers.
        let each = |distance: i64| usize::try_from((max as i128 - min as i128).max(0) / distance as i128 + 1 + nullable as i128).unwrap_or(usize::MAX);
        let own = match &self.kind {
            ExprKind::Text(_) | ExprKind::LargeConstant(_) | ExprKind::Null => 1,
            _ if self.ty.is_text() => usize::MAX,
            ExprKind::OfDate { function: DateFunction::StartOfYear, .. } => each(365),
            ExprKind::OfDate { function: DateFunction::StartOfQuarter, .. } => each(90),
            ExprKind::OfDate { function: DateFunction::StartOfMonth, .. } => each(28),
            ExprKind::InZone { function, .. } if let ZoneKind::StartOf(unit) = function.kind => each(unit),
            _ => each(1),
        };
        let parts = self.parts();
        if parts.is_empty() {
            return own;
        }
        parts.into_iter().map(|part| part.most_different(input)).fold(1, usize::saturating_mul).min(own)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, DAY, Facts, Plan, Schema, Statement, Type, Zone, days};

    /// How many a column of a query can have, over a table with the dates from 1992 to 1998, and some numbers.
    fn different(sql: &str) -> usize {
        let dates = Bounds::new(days(1992, 1, 1), days(1998, 12, 31));
        let columns = [(Type::Date, dates), (Type::Timestamp, Bounds::new(dates.min * DAY, dates.max * DAY + 5)), (Type::Int64, Bounds::new(1, 1000)), (Type::Int64, Bounds { nullable: true, ..Bounds::new(0, 1) }), (Type::Text, Type::Text.limits())];
        let schema = Schema::new(["d", "t", "n", "b", "s"], Facts::exact(1_000_000, columns.map(|(ty, bounds)| Column::new(ty, bounds)).to_vec()));
        let statement = Statement::new(&format!("SELECT {sql} AS x FROM a"), Zone::named("Europe/Warsaw").unwrap(), &[]).unwrap();
        let program = statement.program(&[schema], &Default::default()).unwrap();
        let plan = &program.queries[program.root].plan;
        let known = plan.tables()[0].1.columns.clone();
        let Plan::Project { columns, .. } = plan else { unreachable!("every plan ends like this") };
        columns[0].most_different(&|number| known[number].bounds)
    }

    #[test]
    fn different_values() {
        let (all_days, months) = (2557, 84);
        assert_eq!(different("n"), 1000);
        assert_eq!(different("b"), 3);
        assert_eq!(different("d"), all_days);
        // As timestamps, these are far apart.
        assert_eq!(different("d::TIMESTAMP"), all_days);
        assert_eq!(different("n * 1000 + 7"), 1000);
        assert_eq!(different("n // 100"), 11);
        assert_eq!(different("year(d)"), 7);
        assert_eq!(different("month(d)"), 12);
        assert_eq!(different("year(d) * 100 + month(d)"), 7 * 12);
        // Months don't all have the same length, so there can be a few less.
        for month in ["date_trunc('month', d)", "date_trunc('month', t)", "date_trunc('month', t) + INTERVAL '1 day'"] {
            assert!((months..months + 10).contains(&different(month)), "{month}: {}", different(month));
        }
        assert!((366..370).contains(&different("date_trunc('week', d)")), "{}", different("date_trunc('week', d)"));
        assert_eq!(different("date_trunc('year', t)"), 7);
        assert!((all_days..all_days + 3).contains(&different("date_trunc('day', t)")), "{}", different("date_trunc('day', t)"));
        assert_eq!(different("n > 5"), 2);
        assert_eq!(different("CASE WHEN b = 1 THEN 'yes' ELSE 'no' END"), 3);
        assert_eq!(different("s"), usize::MAX);
        assert_eq!(different("'in ' || year(d)"), 7);
    }
}
