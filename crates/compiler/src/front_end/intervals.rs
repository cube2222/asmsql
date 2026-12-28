//! Intervals. While planning, their months, days and microseconds are separate, because months have different lengths. So `d + n * INTERVAL '1 month'` adds `n` months
//! to a date, and nothing is stored for the interval itself:
//!
//! ```text
//! n * INTERVAL '1 month 2 hours' → n months, 0 days, n * 7,200,000,000 microseconds
//! ```
//!
//! Anywhere else, an interval is a value with the type [`Type::Interval`], which is a single number. That's only possible without months.

use super::{dates, days, expression::{Scope, expression, integer, unnamed_arguments}, json, types, unsupported};
use crate::{Arithmetic, Error, Expr, Result, Type, calendar::{DAY, SECOND}, text::cannot_convert};
use sqlparser::ast::{self, BinaryOperator, CastKind, DataType, UnaryOperator};

/// Each of these can be calculated, and constants already are.
#[derive(Clone, Debug)]
pub struct Interval {
    pub months: Expr,
    pub days: Expr,
    /// As an interval.
    pub micros: Expr,
}

/// What an expression can be, if intervals aren't values yet.
pub enum Timed {
    Interval(Interval),
    Value(Expr),
}

fn number(number: i64) -> Expr {
    Expr::constant(number, Type::Int64)
}

pub fn is_zero(part: &Expr) -> bool {
    types::constant(part) == Some(0)
}

/// Without doing anything if one of them is 0.
pub fn sum(left: Expr, right: Expr, ty: Type) -> Expr {
    match () {
        () if is_zero(&right) && left.ty == ty => left,
        () if is_zero(&left) && right.ty == ty => right,
        () => types::calculation(Arithmetic::Add, left, right, ty),
    }
}

/// The same for a product.
pub fn product(value: Expr, times: Expr, ty: Type) -> Expr {
    if is_zero(&value) || types::constant(&times) == Some(1) && value.ty == ty { value } else { types::calculation(Arithmetic::Multiply, value, times, ty) }
}

impl From<dates::Interval> for Interval {
    fn from(dates::Interval { months, days, micros }: dates::Interval) -> Self {
        Interval { months: number(months), days: number(days), micros: Expr::constant(micros, Type::Interval) }
    }
}

impl Interval {
    /// Of a value.
    pub fn of(value: Expr) -> Interval {
        Interval { micros: value, ..Interval::from(dates::Interval::default()) }
    }

    /// If it's a constant.
    pub fn known(&self) -> Option<dates::Interval> {
        let [months, days, micros] = [&self.months, &self.days, &self.micros].map(types::constant);
        Some(dates::Interval { months: months?, days: days?, micros: micros? })
    }

    pub fn has_months(&self) -> bool {
        !is_zero(&self.months)
    }

    pub fn plus(self, other: Interval) -> Interval {
        Interval { months: sum(self.months, other.months, Type::Int64), days: sum(self.days, other.days, Type::Int64), micros: sum(self.micros, other.micros, Type::Interval) }
    }

    pub fn negated(self) -> Interval {
        self.times_whole(number(-1))
    }

    fn times_whole(self, count: Expr) -> Interval {
        Interval { months: product(self.months, count.clone(), Type::Int64), days: product(self.days, count.clone(), Type::Int64), micros: product(self.micros, count, Type::Interval) }
    }

    /// This many times, or divided by that.
    fn times(self, count: Expr, divides: bool) -> Result<Interval> {
        if !divides && matches!(count.ty, Type::Int32 | Type::Int64) {
            return Ok(self.times_whole(count));
        }
        if !types::is_number(count.ty) && !count.ty.is_float() {
            return unsupported(format!("calculating with INTERVAL and {}", count.ty));
        }
        let real = types::cast(count.clone(), Type::Float64)?;
        if let (Some(known), Some(bits)) = (self.known(), types::constant(&real)) {
            let real = f64::from_bits(bits as u64);
            let result = known.times_real(if divides { 1.0 / real } else { real });
            return result.map(Interval::from).ok_or_else(|| Error::NoResult("the interval is too long".into()));
        }
        if self.has_months() {
            return unsupported("a part of a month that isn't a constant, because months have different lengths");
        }
        let length = self.length();
        let result = if divides { types::quotient(length, count)? } else { types::arithmetic(Arithmetic::Multiply, length, count)? };
        Ok(Interval::of(result))
    }

    /// All but the months, as a value.
    pub fn length(&self) -> Expr {
        sum(product(self.days.clone(), number(DAY), Type::Interval), self.micros.clone(), Type::Interval)
    }

    /// As a value that is compared with others, where a month has 30 days, as in PostgreSQL and DuckDB.
    pub fn for_comparison(&self) -> Expr {
        sum(product(self.months.clone(), number(30 * DAY), Type::Interval), self.length(), Type::Interval)
    }

    /// `extract`. As for all intervals, 26 hours are a day and two hours. A negative one has negative parts.
    pub fn part(self, name: &str) -> Result<Expr> {
        let calculate = |op, value: Expr, constant: i64| types::with_constant(op, value, constant, Type::Int64);
        let of_months = |unit: i64, count: Option<i64>| {
            let units = calculate(Arithmetic::Divide, self.months.clone(), unit);
            count.map_or(units.clone(), |count| calculate(Arithmetic::Remainder, units, count))
        };
        // Everything that's left of a larger unit, in the smaller one.
        let of_length = |larger: Option<i64>, unit: i64| {
            let length = self.length();
            let rest = larger.map_or(length.clone(), |larger| calculate(Arithmetic::Remainder, length, larger));
            calculate(Arithmetic::Divide, rest, unit)
        };
        const MINUTE: i64 = 60 * SECOND;
        const HOUR: i64 = 60 * MINUTE;
        Ok(match &dates::part_name(name)[..] {
            "millennium" => of_months(12_000, None),
            "century" => of_months(1200, None),
            "decade" => of_months(120, None),
            "year" => of_months(12, None),
            "quarter" => calculate(Arithmetic::Add, of_months(3, Some(4)), 1),
            "month" => of_months(1, Some(12)),
            "day" => of_length(None, DAY),
            "hour" => of_length(Some(DAY), HOUR),
            "minute" => of_length(Some(HOUR), MINUTE),
            "second" => of_length(Some(MINUTE), SECOND),
            "millisecond" => of_length(Some(MINUTE), SECOND / 1000),
            "microsecond" => of_length(Some(MINUTE), 1),
            // As in PostgreSQL and DuckDB, a year has 365.25 days here, and the months that are left have 30.
            "epoch" => {
                const QUARTER: i64 = DAY / 4;
                let [years, months] = [(of_months(12, None), 1461 * QUARTER), (of_months(1, Some(12)), 30 * DAY)].map(|(count, unit)| product(count, number(unit), Type::Interval));
                days::seconds(sum(sum(years, months, Type::Interval), self.length(), Type::Interval), SECOND)?
            }
            _ => return unsupported(format!("the `{name}` of an interval")),
        })
    }

    /// `date_trunc`, towards zero.
    pub fn start_of(self, name: &str) -> Result<Expr> {
        let unit = dates::Interval::unit(name).and_then(dates::Interval::length).filter(|unit| *unit <= DAY);
        let Some(unit) = unit.filter(|_| !self.has_months()) else { return unsupported(format!("`date_trunc` of an interval with `{name}`")) };
        Ok(types::calculation(Arithmetic::Multiply, types::with_constant(Arithmetic::Divide, self.length(), unit, Type::Int64), number(unit), Type::Interval))
    }
}

impl Timed {
    /// As a value of its own.
    pub fn value(self, expr: &ast::Expr) -> Result<Expr> {
        match self {
            Timed::Value(value) => Ok(value),
            Timed::Interval(interval) if interval.has_months() => {
                unsupported(format!("`{expr}` as a value, because it has months, which have different lengths. It can be added to a date, though, and `extract` can take it apart"))
            }
            Timed::Interval(interval) => Ok(interval.length()),
        }
    }

    /// For comparing it with something.
    pub fn for_comparison(self) -> Expr {
        match self {
            Timed::Value(value) => value,
            Timed::Interval(interval) => interval.for_comparison(),
        }
    }
}

/// Functions that make an interval from a number of units.
fn unit_of(function: &str) -> Option<dates::Interval> {
    const UNITS: [&str; 12] = ["millennia", "centuries", "decades", "years", "quarters", "months", "weeks", "days", "hours", "minutes", "seconds", "milliseconds"];
    let unit = function.strip_prefix("to_")?;
    if UNITS.contains(&unit) || unit == "microseconds" { dates::Interval::unit(unit) } else { None }
}

/// Whether [`calculated`] is about it.
pub fn can_be_interval(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Interval(_) | ast::Expr::UnaryOp { op: UnaryOperator::Minus, .. } => true,
        ast::Expr::BinaryOp { op, .. } => matches!(op, BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply | BinaryOperator::Divide),
        ast::Expr::Cast { kind: CastKind::Cast | CastKind::DoubleColon, data_type: DataType::Interval { .. }, .. } => true,
        ast::Expr::Function(function) if function.over.is_none() => {
            let name = function.name.to_string().to_lowercase();
            name == "age" || unit_of(&name).is_some()
        }
        _ => false,
    }
}

/// The value of any expression, or an interval.
pub fn timed(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Timed> {
    match expr {
        ast::Expr::Nested(inner) => timed(inner, scope),
        _ if can_be_interval(expr) => match json::column(expr, scope)? {
            Some(column) => Ok(Timed::Value(column)),
            None => calculated(expr, scope),
        },
        _ => expression(expr, scope).map(Timed::Value),
    }
}

/// The same for one that [can be an interval](can_be_interval), and that isn't a column.
pub fn calculated(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Timed> {
    match expr {
        ast::Expr::Interval(interval) => of_literal(interval, scope).map(Timed::Interval),
        // Without its sign, this one doesn't fit.
        ast::Expr::UnaryOp { .. } if integer(expr) == Some(i64::MIN as i128) => Ok(Timed::Value(Expr::constant(i64::MIN, Type::Int64))),
        ast::Expr::UnaryOp { expr: inner, .. } => Ok(match timed(inner, scope)? {
            Timed::Interval(interval) => Timed::Interval(interval.negated()),
            Timed::Value(value) => Timed::Value(types::negative(value)?),
        }),
        ast::Expr::Cast { expr: inner, .. } => match (&**inner, timed(inner, scope)?) {
            (ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::SingleQuotedString(text), .. }), _) => constant(text).map(Timed::Interval),
            (_, Timed::Value(value)) => types::cast(value, Type::Interval).map(Timed::Value),
            (_, interval) => Ok(interval),
        },
        ast::Expr::Function(function) => {
            let name = function.name.to_string().to_lowercase();
            let arguments = unnamed_arguments(expr, function)?;
            match (unit_of(&name), &arguments[..]) {
                (Some(unit), [count]) => Interval::from(unit).times(expression(count, scope)?, false).map(Timed::Interval),
                (None, [end, others @ ..]) if others.len() <= 1 => {
                    let end = days::day(expr, end, scope)?;
                    let (end, start) = match others {
                        [start] => (end, days::day(expr, start, scope)?),
                        // How old something is today.
                        _ => (types::cast(days::now(scope), Type::Date)?, end),
                    };
                    Ok(Timed::Interval(days::age(end, start)))
                }
                _ => unsupported(expr),
            }
        }
        ast::Expr::BinaryOp { left, op, right } => {
            let sides = (timed(left, scope)?, timed(right, scope)?);
            let op = match op {
                BinaryOperator::Plus => Arithmetic::Add,
                BinaryOperator::Minus => Arithmetic::Subtract,
                BinaryOperator::Multiply => Arithmetic::Multiply,
                _ => return divided(expr, sides),
            };
            let signed = |interval: Interval| if op == Arithmetic::Subtract { interval.negated() } else { interval };
            match sides {
                (Timed::Value(left), Timed::Value(right)) => types::arithmetic(op, left, right).map(Timed::Value),
                (Timed::Interval(interval), Timed::Value(count)) | (Timed::Value(count), Timed::Interval(interval)) if op == Arithmetic::Multiply => interval.times(count, false).map(Timed::Interval),
                (Timed::Interval(left), Timed::Interval(right)) if op != Arithmetic::Multiply => Ok(Timed::Interval(left.plus(signed(right)))),
                (Timed::Value(value), Timed::Interval(interval)) if types::is_moment(value.ty) || value.ty == Type::Time => Ok(Timed::Value(days::moved(value, signed(interval)))),
                (Timed::Interval(interval), Timed::Value(value)) if (types::is_moment(value.ty) || value.ty == Type::Time) && op == Arithmetic::Add => Ok(Timed::Value(days::moved(value, interval))),
                (Timed::Value(value), Timed::Interval(interval)) if value.ty == Type::Interval => Ok(Timed::Interval(Interval::of(value).plus(signed(interval)))),
                (Timed::Interval(interval), Timed::Value(value)) if value.ty == Type::Interval => Ok(Timed::Interval(interval.plus(signed(Interval::of(value))))),
                // Nothing says whether it's a date or an interval.
                (Timed::Value(null), _) | (_, Timed::Value(null)) if types::is_null(&null) => Ok(Timed::Value(Expr::null(Type::Timestamp))),
                _ => unsupported(expr),
            }
        }
        _ => unreachable!("`{expr}` is never an interval"),
    }
}

fn divided(expr: &ast::Expr, sides: (Timed, Timed)) -> Result<Timed> {
    match sides {
        (Timed::Value(left), Timed::Value(right)) => types::quotient(left, right).map(Timed::Value),
        (Timed::Interval(interval), Timed::Value(count)) => interval.times(count, true).map(Timed::Interval),
        _ => unsupported(expr),
    }
}

/// The interval that a text stands for.
pub fn constant(text: &str) -> Result<Interval> {
    dates::Interval::new(text, None).map(Interval::from).ok_or_else(|| Error::NotConverted(cannot_convert(text.as_bytes(), Type::Interval)))
}

/// `INTERVAL '1 day'`, `INTERVAL '1' DAY` or `INTERVAL (n + 1) DAY`.
fn of_literal(interval: &ast::Interval, scope: &mut dyn Scope) -> Result<Interval> {
    let ast::Interval { value, leading_field: unit, leading_precision: None, last_field: None, fractional_seconds_precision: None } = interval else {
        return unsupported(format!("`{interval}`"));
    };
    let mut value = &**value;
    while let ast::Expr::Nested(inner) = value {
        value = inner;
    }
    let text = match value {
        ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::SingleQuotedString(text) | ast::Value::Number(text, false), .. }) => text,
        _ => {
            let unit = unit.as_ref().and_then(|unit| dates::Interval::unit(&unit.to_string()));
            let Some(unit) = unit else { return unsupported(format!("`{interval}`")) };
            return Interval::from(unit).times(expression(value, scope)?, false);
        }
    };
    match unit {
        None => constant(text),
        Some(_) => dates::Interval::new(text, unit.as_ref()).map_or_else(|| unsupported(format!("`{interval}`")), |interval| Ok(interval.into())),
    }
}
