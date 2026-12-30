//! `generate_series` and `range`, in `FROM` or as a list.
//!
//! ```text
//! FROM generate_series(1, 10, 3) AS t (x)                                  1 4 7 10
//! FROM range(1, 10, 3) AS t (x)                                            1 4 7       without the end
//! FROM generate_series(DATE '2024-01-31', DATE '2024-04-30', INTERVAL '1 month')       2024-01-31, 02-29, 03-29 and 04-29, as timestamps
//! ```
//!
//! If all three are constants, that's a table without any memory, see [`Progression`]. Subqueries count as well, because their values are known before that's needed.
//! Only steps with months, and with days in a time zone, have to be added one after the other, because each value depends on the one before. If something depends on a row, that's an
//! [`Unnested`](crate::Unnested) without lists.

use super::{
    expression::{Scope, alternatives, constant_text, expression, is_null, unnamed_arguments},
    intervals::{self, Timed},
    lists,
    types::{self, length_of_day, limited_sum, long},
    unsupported, zones,
};
use crate::{
    Added, Arithmetic, Bounds, Column, Comparison, Constants, Error, Expr, ExprKind, Facts, Line, Origin, Progression, Result, RowFunction, Type,
    calendar::DAY,
    lists::{Item, ListRow},
    unnest::MonthStep,
};
use sqlparser::ast;
use std::sync::Arc;

/// With such a step, a table with constant ends has all of its values in memory. If there are more, they are calculated while the query runs, but then nobody knows
/// how many there are.
const MOST_STEPS: usize = 100_000;

pub struct Series {
    /// Of its values: whole numbers with 64 bits, or timestamps without a time zone. If there is one, they are in UTC.
    ty: Type,
    /// What these become in the end.
    finish: Finish,
    start: Expr,
    stop: Expr,
    step: Step,
    /// Whether it can end with `stop` itself.
    has_stop: bool,
}

#[derive(Clone, Copy)]
enum Finish {
    Same,
    /// The numbers are moments already, which get this type.
    FromUtc(Type),
}

enum Step {
    /// In the units of the type.
    Fixed(Expr),
    /// With months, or with days in a time zone. Each value depends on the one before.
    Calendar(MonthStep),
}

/// The name of the function, if it's one of these.
pub fn name_of(expr: &ast::Expr) -> Option<&'static str> {
    let ast::Expr::Function(function) = expr else { return None };
    let name = function.name.to_string();
    ["generate_series", "range"].into_iter().find(|other| function.over.is_none() && name.eq_ignore_ascii_case(other))
}

impl Series {
    pub fn new(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Series> {
        let (Some(name), ast::Expr::Function(function)) = (name_of(expr), expr) else { unreachable!("it's one of the two") };
        let (start, stop, step) = match unnamed_arguments(expr, function)?[..] {
            [stop] => (None, stop, None),
            [start, stop] => (Some(start), stop, None),
            [start, stop, step] => (Some(start), stop, Some(step)),
            _ => return unsupported(expr),
        };
        let zero = ast::Expr::value(ast::Value::Number("0".into(), false));
        let mut ends = alternatives(&[Some(start.unwrap_or(&zero)), Some(stop)], scope)?.into_iter().map(Expr::without_small);
        let (start, stop) = (ends.next().expect("there are two"), ends.next().expect("there are two"));
        let (ty, step, finish) = match (start.ty, step) {
            (Type::Int32 | Type::Int64, None) => (Type::Int64, Step::Fixed(long(1)), Finish::Same),
            (Type::Int32 | Type::Int64, Some(step)) => match expression(step, scope)? {
                step if types::is_null(&step) || matches!(step.ty, Type::Int32 | Type::Int64) => (Type::Int64, Step::Fixed(types::cast(step, Type::Int64)?), Finish::Same),
                _ => return unsupported(format!("`{expr}`, because the step isn't a whole number")),
            },
            (ty, Some(step)) if types::is_moment(ty) => days_between(expr, ty, step, scope)?,
            (ty, None) if types::is_moment(ty) => return unsupported(format!("`{expr}` without an interval as the step")),
            (ty, _) => return unsupported(format!("`{expr}` with {ty}, because it's about whole numbers, dates and timestamps")),
        };
        let known = |value: Expr| value.simplified(&|_| Bounds { nullable: true, ..Bounds::ANY });
        let step = if let Step::Fixed(step) = step { Step::Fixed(known(step)) } else { step };
        if let Step::Fixed(step) = &step && types::constant(step) == Some(0) {
            return unsupported(format!("`{expr}`, because the step is 0"));
        }
        if [&start, &stop].into_iter().any(|end| types::infinite(end, end.ty).is_some()) {
            return Err(Error::NoResult(INFINITE.into()));
        }
        let end = |end: Expr| -> Result<Expr> { Ok(known(if let Finish::FromUtc(_) = finish { zones::utc(end) } else { types::cast(end, ty)? })) };
        Ok(Series { ty, finish, start: end(start)?, stop: end(stop)?, step, has_stop: name == "generate_series" })
    }

    /// The type of [`Self::finished`].
    pub fn finished_type(&self) -> Type {
        match self.finish {
            Finish::Same => self.ty,
            Finish::FromUtc(ty) => ty,
        }
    }

    /// The value for one that the table or the list has.
    pub fn finished(&self, value: Expr) -> Expr {
        match self.finish {
            Finish::Same => value,
            Finish::FromUtc(ty) => types::converted(value, ty),
        }
    }

    fn exprs(&self) -> Vec<&Expr> {
        let step = if let Step::Fixed(step) = &self.step { Some(step) } else { None };
        [&self.start, &self.stop].into_iter().chain(step).collect()
    }

    /// Whether the value of a subquery has to be there first. Then this is something else.
    fn is_unknown(&self) -> bool {
        self.exprs().iter().any(|part| !part.find(|part| part.kind == ExprKind::Unknown).is_empty())
    }

    pub fn depends_on_rows(&self) -> bool {
        self.exprs().into_iter().any(|part| !part.columns().is_empty())
    }

    /// Its values as a table, and a column with their numbers if that's wanted. `None` if they depend on something that's only known while the query runs.
    pub fn table(&self, has_place: bool) -> Result<Option<(Origin, Facts)>> {
        let types = || [self.ty].into_iter().chain(has_place.then_some(Type::Int64));
        if self.exprs().iter().any(|part| types::is_null(part)) {
            return Ok(Some(Constants::nothing(types())));
        }
        if self.is_unknown() {
            let columns = types().map(|ty| vec![Expr::unknown(ty)]).collect();
            return Ok(Some((Origin::Constants(Arc::new(Constants { rows: 1, columns })), Facts::unknown(types()))));
        }
        let (Some(start), Some(stop)) = (types::constant(&self.start), types::constant(&self.stop)) else { return Ok(None) };
        let place = Line { start: 1, step: 1 };
        let step = match &self.step {
            Step::Fixed(step) => match types::constant(step) {
                Some(step) => step,
                None => return Ok(None),
            },
            Step::Calendar(step) => {
                let Some(values) = self.after_each_other(start, stop, *step) else { return Ok(None) };
                let bounds = values.iter().fold((i64::MAX, i64::MIN), |(min, max), value| (min.min(*value), max.max(*value)));
                let places = has_place.then(|| (1..=values.len() as i64).collect::<Vec<i64>>());
                let rows = values.len();
                let columns = [(self.ty, values)].into_iter().chain(places.map(|places| (Type::Int64, places)));
                let columns = columns.map(|(ty, values)| values.into_iter().map(|value| Expr::constant(value, ty)).collect()).collect();
                let known = types().enumerate().map(|(number, ty)| match number {
                    0 if rows > 0 => Column::new(ty, Bounds::new(bounds.0, bounds.1)),
                    _ => Column::any(ty, false),
                });
                return Ok(Some((Origin::Constants(Arc::new(Constants { rows, columns })), Facts::exact(rows, known.collect()))));
            }
        };
        let rows = count(start, stop, step, self.has_stop);
        if rows == 0 {
            return Ok(Some(Constants::nothing(types())));
        }
        let lines = [Line { start, step }].into_iter().chain(has_place.then_some(place)).collect();
        let progression = Progression { rows, lines };
        let facts = Facts::exact(rows, types().zip(&progression.lines).map(|(ty, line)| Column::new(ty, line.bounds(rows))).collect());
        Ok(Some((Origin::Progression(Arc::new(progression)), facts)))
    }

    /// The numbers from which its values are made for each row, see [`Added`].
    pub fn of_rows(&self) -> Result<(Added, Vec<Expr>)> {
        let [start, stop] = [&self.start, &self.stop].map(|end| end.clone().cast(Type::Int64));
        Ok(match &self.step {
            Step::Fixed(step) => (Added::Series(self.ty), vec![start, step.clone(), self.count(false)?, stop]),
            Step::Calendar(step) => {
                let goes_up = step.goes_up();
                let is_any = self.has_any(&start, &stop, goes_up)?;
                let last = if self.has_stop { stop } else { limited_sum(if goes_up { Arithmetic::Subtract } else { Arithmetic::Add }, stop, 1) };
                (Added::Months(self.ty, *step), vec![start, last, self.unless_infinite(Expr::case(is_any, long(1), long(0)))?])
            }
        })
    }

    /// Its values as a list.
    pub fn list(&self) -> Result<Expr> {
        let list = self.list_of_numbers()?;
        if let Finish::Same = self.finish { Ok(list) } else { lists::each_value(list, self.finished_type(), &|value| Ok(self.finished(value))) }
    }

    fn list_of_numbers(&self) -> Result<Expr> {
        if self.exprs().iter().any(|part| types::is_null(part)) {
            return Ok(Expr::null(Type::list(self.ty)));
        }
        if self.is_unknown() {
            return Ok(Expr::unknown(Type::list(self.ty)));
        }
        let Step::Fixed(step) = &self.step else {
            let (Some(start), Some(stop), Step::Calendar(step)) = (types::constant(&self.start), types::constant(&self.stop), &self.step) else {
                return unsupported("a list of months, or of days with a time zone, that depends on the row. In `FROM` or `unnest`, that works");
            };
            let Some(values) = self.after_each_other(start, stop, *step) else { return unsupported(format!("a list of more than {MOST_STEPS} months, or days with a time zone")) };
            return Ok(Expr::list(self.ty, &values.into_iter().map(|value| Some(Item::Number(value))).collect::<Vec<_>>()));
        };
        let numbers = vec![self.start.clone().cast(Type::Int64), step.clone(), self.count(true)?];
        Ok(Expr::of_row(RowFunction::List { of: self.ty, kind: ListRow::Series }, numbers))
    }

    /// Something about the number of values. Fails if one of the ends is infinite.
    fn unless_infinite(&self, count: Expr) -> Result<Expr> {
        let ends = [&self.start, &self.stop].into_iter().filter(|end| end.ty.infinity().is_some() && types::constant(end).is_none());
        let is_infinite = ends.map(|end| end.clone().is_infinite()).reduce(Expr::or);
        is_infinite.map_or(Ok(count.clone()), |is_infinite| types::unless(is_infinite, INFINITE, count))
    }

    /// How many values there are. If a part is null, that's 0, or null if `or_null`.
    fn count(&self, or_null: bool) -> Result<Expr> {
        self.unless_infinite(self.count_without_end(or_null)?)
    }

    fn count_without_end(&self, or_null: bool) -> Result<Expr> {
        let Step::Fixed(step) = &self.step else { unreachable!("nobody knows how many there are with months") };
        let [start, stop] = [&self.start, &self.stop].map(|end| end.clone().cast(Type::Int64));
        if let (Some(start), Some(stop), Some(step)) = (types::constant(&self.start), types::constant(&self.stop), types::constant(step)) {
            return Ok(long(i64::try_from(count(start, stop, step, self.has_stop)).unwrap_or(i64::MAX)));
        }
        // Nothing here is calculated if there are no values, so it only fails if there really are too many.
        let some = |goes_up: bool, step: Expr| {
            let (from, to) = if goes_up { (&start, &stop) } else { (&stop, &start) };
            let distance = types::arithmetic(Arithmetic::Subtract, to.clone(), from.clone())?;
            let distance = if self.has_stop { distance } else { types::arithmetic(Arithmetic::Subtract, distance, long(1))? };
            let before = if types::constant(&step) == Some(1) { distance } else { types::arithmetic(Arithmetic::Divide, distance, step)? };
            types::arithmetic(Arithmetic::Add, before, long(1))
        };
        let of_parts = |goes_up: bool, step: Expr, otherwise: Expr| Ok(Expr::case_if_needed(self.has_any(&start, &stop, goes_up)?, some(goes_up, step)?, otherwise));
        let is_null = [&start, &stop, step].into_iter().map(|part| part.clone().is_null()).reduce(types::or).expect("there are three");
        let none = if or_null { Expr::case(is_null, Expr::null(Type::Int64), long(0)) } else { long(0) };
        let compare = |op: Comparison| types::compare(op, step.clone(), long(0));
        match types::constant(step) {
            Some(step) if step > 0 => of_parts(true, long(step), none),
            Some(step) => match step.checked_neg() {
                Some(step) => of_parts(false, long(step), none),
                None => unsupported("a series with the smallest number that there is as the step"),
            },
            None => {
                let down = of_parts(false, types::negative(step.clone())?, none.clone())?;
                let any = Expr::case_if_needed(compare(Comparison::Gt)?, of_parts(true, step.clone(), none.clone())?, down);
                // Dividing by 0 is an error.
                let error = types::arithmetic(Arithmetic::Divide, long(1), step.clone())?;
                Ok(Expr::case_if_needed(compare(Comparison::Eq)?, error, any))
            }
        }
    }

    /// Whether there's at least one value.
    fn has_any(&self, start: &Expr, stop: &Expr, goes_up: bool) -> Result<Expr> {
        let op = match (goes_up, self.has_stop) {
            (true, true) => Comparison::Le,
            (true, false) => Comparison::Lt,
            (false, true) => Comparison::Ge,
            (false, false) => Comparison::Gt,
        };
        types::compare(op, start.clone(), stop.clone())
    }

    /// As in PostgreSQL and DuckDB, each value is the one before plus the step. So once a day has been too late for a month, it stays earlier. `None` if there are
    /// [too many](MOST_STEPS).
    fn after_each_other(&self, start: i64, stop: i64, step: MonthStep) -> Option<Vec<i64>> {
        let is_past = |value: i64| {
            let (value, stop) = if step.goes_up() { (value, stop) } else { (stop, value) };
            value > stop || value == stop && !self.has_stop
        };
        let (mut values, mut next) = (vec![], Some(start));
        // What doesn't fit is past the end.
        while let Some(value) = next.filter(|value| !is_past(*value)) {
            if values.len() == MOST_STEPS {
                return None;
            }
            values.push(value);
            next = step.after(value, self.ty);
        }
        Some(values)
    }
}

/// The type of a series between two dates or timestamps with this type, and its step. As in the others, a date is midnight at its start.
fn days_between(expr: &ast::Expr, ends: Type, step: &ast::Expr, scope: &mut dyn Scope) -> Result<(Type, Step, Finish)> {
    let ty = if ends == Type::Date { Type::Timestamp } else { ends.without_zone() };
    let finish = if ends.zone().is_some() { Finish::FromUtc(ends) } else { Finish::Same };
    if is_null(step) {
        return Ok((ty, Step::Fixed(Expr::null(Type::Int64)), finish));
    }
    let interval = match constant_text(step) {
        // As in PostgreSQL.
        Some(text) => intervals::constant(&text)?,
        None => match intervals::timed(step, scope)? {
            Timed::Interval(interval) => interval,
            Timed::Value(_) => return unsupported(format!("`{expr}`, because the step isn't an interval")),
        },
    };
    let Some(known) = interval.known() else {
        if interval.has_months() || ends.zone().is_some() && types::constant(&interval.days) != Some(0) {
            return unsupported(format!("`{expr}`, because a number of months has to be a constant here, and also one of days with a time zone"));
        }
        let length = interval.length().cast(Type::Int64);
        return Ok((ty, Step::Fixed(types::arithmetic(Arithmetic::Multiply, length, long(per_micro(ty)))?), finish));
    };
    // Days only have other lengths if the offset of the zone changes.
    let zone = ends.zone().filter(|zone| known.months != 0 || known.days != 0 && zone.only_offset().is_none());
    if known.months == 0 && zone.is_none() {
        let length = known.length().and_then(|length| length.checked_mul(per_micro(ty))).ok_or_else(too_long)?;
        return Ok((ty, Step::Fixed(long(length)), finish));
    }
    let signs = [known.months, known.days, known.micros].map(i64::signum);
    if signs.contains(&1) && signs.contains(&-1) {
        return unsupported(format!("`{expr}`, because a part of the step goes in the other direction"));
    }
    let units = |micros: Option<i64>| micros.and_then(|micros| micros.checked_mul(per_micro(ty))).ok_or_else(too_long);
    let (days, micros) = (units(known.days.checked_mul(DAY))?, units(Some(known.micros))?);
    let months = i32::try_from(known.months).map_err(|_| too_long())?;
    // Without a zone, all days have the same length.
    let (more, hours) = if zone.is_some() { (days, micros) } else { (days.checked_add(micros).ok_or_else(too_long)?, 0) };
    Ok((ty, Step::Calendar(MonthStep { months, more, zone, hours }), finish))
}

/// How many units of the type a microsecond has.
fn per_micro(ty: Type) -> i64 {
    length_of_day(ty).expect("it's about days") / DAY
}

/// As in PostgreSQL and DuckDB, also with a `LIMIT`.
const INFINITE: &str = "a series can't start or end with infinity";

fn too_long() -> Error {
    Error::NoResult("the interval is too long".into())
}

/// How many numbers there are from `start` to `stop`, or before it. All of them, from the smallest to the largest one, are one more than that can say.
pub fn count(start: i64, stop: i64, step: i64, has_stop: bool) -> usize {
    let distance = if step > 0 { stop as i128 - start as i128 } else { start as i128 - stop as i128 };
    let distance = distance - !has_stop as i128;
    if distance < 0 { 0 } else { usize::try_from(distance / step.unsigned_abs() as i128 + 1).unwrap_or(usize::MAX) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts() {
        for (start, stop, step, with_stop, without) in [
            (1, 10, 3, 4, 3),
            (1, 9, 3, 3, 3),
            (1, 1, 1, 1, 0),
            (1, 0, 1, 0, 0),
            (1, 1, -1, 1, 0),
            (10, 1, -4, 3, 3),
            (9, 1, -4, 3, 2),
            (i64::MIN, i64::MAX, 1, usize::MAX, usize::MAX),
            (i64::MIN, i64::MAX, i64::MAX, 3, 3),
            (i64::MAX, i64::MIN, i64::MIN, 2, 2),
            (i64::MAX - 1, i64::MAX, 5, 1, 1),
        ] {
            assert_eq!([true, false].map(|has_stop| count(start, stop, step, has_stop)), [with_stop, without], "{start} {stop} {step}");
        }
    }
}
