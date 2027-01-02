//! Intervals. While planning, their months, days and microseconds are separate, because months and days have different lengths. So `d + n * INTERVAL '1 month'` adds `n` months to
//! a date, and nothing is stored for the interval itself:
//!
//! ```text
//! n * INTERVAL '1 month 2 hours' → n months, 0 days, n * 7,200,000,000 microseconds
//! ```
//!
//! Only as a value that's stored, it becomes one of the [kinds](IntervalKind) of [`Type::Interval`]: a single number if all but one of the parts are always 0, or if it's the difference
//! of two moments, and [all three of them](crate::intervals) otherwise. They are compared, sorted and grouped by their length, where a month has 30 days and a day 24 hours.

use super::{
    changing_json,
    dates::{self, DAYS_PER_MONTH, SECONDS_PER_DAY},
    days, expression::{Scope, exact, expression, integer, numbers_without_quotes, unnamed_arguments}, json, lists,
    statement::parsed_expr,
    subqueries::Context,
    types::{self, float, with_constant},
    unsupported,
};
use crate::{
    Aggregate, Arithmetic, Comparison, Error, Expr, ExprKind, FloatFunction, IntervalKind, KeySet, Origin, Plan, Query, Result, RowFunction, StructFields, TextFunction, Type,
    calendar::{DAY, SECOND},
    intervals::{IntervalPart, LONG, MONTH},
    plan::type_of_missing_keys,
    text::cannot_convert,
};
use sqlparser::ast::{self, BinaryOperator, CastKind, DataType, UnaryOperator};

/// The type of those that are stored with all of their parts, and the one of their length, by which they are compared. If it doesn't fit in 64 bits, they are [`LARGE`].
pub const PARTS: Type = Type::Interval(IntervalKind::Parts);
pub const LARGE: Type = Type::Interval(IntervalKind::Large);
pub const LENGTH: Type = Type::Interval(IntervalKind::Days);

/// Each of these can be calculated, and constants already are. All are whole numbers with 64 bits.
#[derive(Clone, Debug)]
pub struct Interval {
    pub months: Expr,
    pub days: Expr,
    pub micros: Expr,
    /// The length, if it takes less than adding up the others.
    length: Option<Expr>,
    /// If the others only come from its length, the kind of value that this is.
    kind: Option<IntervalKind>,
    /// Whether it's known that all parts that aren't constants are null if one of them is.
    has_common_nulls: bool,
    /// Whether its length may not fit in 64 bits, although it's not a constant. That's only set once a query has failed because of that, see
    /// [`Known::large_intervals`](crate::program::Known::large_intervals).
    is_large: bool,
}

/// What an expression can be. Intervals aren't values yet.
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

pub fn is_interval(ty: Type) -> bool {
    matches!(ty, Type::Interval(_))
}

/// Whether months, days and time are stored on their own. So two of them can look different, but have the same length.
pub fn has_parts(ty: Type) -> bool {
    matches!(ty, Type::Interval(kind) if kind.has_parts())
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
        let is_large = dates::Interval { months, days, micros }.compared().is_none();
        Interval { is_large, ..Interval::new(number(months), number(days), number(micros)) }
    }
}

impl Interval {
    pub fn new(months: Expr, days: Expr, micros: Expr) -> Interval {
        Interval { months, days, micros, length: None, kind: None, has_common_nulls: false, is_large: false }
    }

    /// The same, if all of them are calculated from the same values, and null if one of these is.
    pub fn of_same_values(months: Expr, days: Expr, micros: Expr) -> Interval {
        Interval { has_common_nulls: true, ..Interval::new(months, days, micros) }
    }

    /// The same, if it's known how long its days and its time are together. Its length is only the months and that then, and not both parts of it again.
    pub fn with_days_and_time(self, micros: Expr) -> Interval {
        Interval { length: Some(sum(product(self.months.clone(), number(MONTH), Type::Int64), micros, Type::Int64)), ..self }
    }

    /// Of a value that's stored.
    pub fn of(value: Expr) -> Interval {
        let Type::Interval(kind) = value.ty else { unreachable!("it's an interval") };
        if types::is_null(&value) {
            let null = Expr::null(Type::Int64);
            return Interval { is_large: kind == IntervalKind::Large, ..Interval::new(null.clone(), null.clone(), null) };
        }
        match kind {
            IntervalKind::Days | IntervalKind::Passed => {
                let length = types::converted(value, Type::Int64);
                let [days, micros] = [Arithmetic::Divide, Arithmetic::Remainder].map(|op| with_constant(op, length.clone(), DAY, Type::Int64));
                Interval { length: Some(length), kind: Some(kind), ..Interval::new(number(0), days, micros) }
            }
            IntervalKind::Time => Interval::new(number(0), number(0), types::converted(value, Type::Int64)),
            IntervalKind::Large => Interval::from_parts(value),
            IntervalKind::Parts => {
                let [length, days, months] = match &value.kind {
                    ExprKind::OfRow { function: RowFunction::Interval, values } => values.clone().try_into().expect("there are three"),
                    _ => {
                        let part = |part| TextFunction::IntervalPart { part, is_large: false };
                        [TextFunction::Prefix(64), part(IntervalPart::Days), part(IntervalPart::Months)].map(|part| Expr::of_text(part, value.clone()))
                    }
                };
                let others = Interval::new(months.clone(), days.clone(), number(0)).length();
                let micros = types::calculation(Arithmetic::Subtract, length.clone(), others, Type::Int64);
                Interval { length: Some(length), ..Interval::new(months, days, micros) }
            }
        }
    }

    /// Of one that's stored with all of its parts, without its length. So it's right for all of them.
    fn from_parts(value: Expr) -> Interval {
        let [months, days, micros] = match &value.kind {
            ExprKind::OfRow { function: RowFunction::LargeInterval, values } => values.clone().try_into().expect("there are three"),
            _ => [IntervalPart::Months, IntervalPart::Days, IntervalPart::Micros].map(|part| Expr::of_text(TextFunction::IntervalPart { part, is_large: value.ty == LARGE }, value.clone())),
        };
        Interval::new(months, days, micros).large()
    }

    /// The same if its length may not fit in 64 bits.
    pub fn large(self) -> Interval {
        // If there's one, it does.
        let has_length = self.kind.is_some();
        Interval { is_large: !has_length, length: self.length.filter(|_| has_length), ..self }
    }

    fn is_large(&self) -> bool {
        self.known().map_or(self.is_large, |known| known.compared().is_none())
    }

    /// If it's a constant.
    pub fn known(&self) -> Option<dates::Interval> {
        let [months, days, micros] = [&self.months, &self.days, &self.micros].map(types::constant);
        Some(dates::Interval { months: months?, days: days?, micros: micros? })
    }

    pub fn has_months(&self) -> bool {
        !is_zero(&self.months)
    }

    /// As a value that's stored.
    pub fn value(self) -> Result<Expr> {
        let number = |number: Expr, kind: IntervalKind| Ok(types::converted(number, Type::Interval(kind)));
        if let Some(kind) = self.kind {
            return number(self.length(), kind);
        }
        if self.known().is_some_and(|known| !known.is_possible()) {
            return Err(too_long());
        }
        match [&self.months, &self.days, &self.micros].map(is_zero) {
            [true, true, _] => number(self.micros, IntervalKind::Time),
            [true, _, true] if !self.is_large() => number(self.length(), IntervalKind::Days),
            _ => Ok(self.packed()),
        }
    }

    /// As a value with all of its parts.
    fn packed(self) -> Expr {
        if self.is_large() {
            return self.packed_large();
        }
        let length = self.length();
        let [months, days] = self.checked();
        Expr::of_row(RowFunction::Interval, vec![length, days, months])
    }

    /// The same as a [large one](LARGE), whatever its length is.
    fn packed_large(self) -> Expr {
        let [months, days] = self.checked();
        Expr::of_row(RowFunction::LargeInterval, vec![months, days, self.micros])
    }

    /// The months and the days. There are 32 bits for each of these, as in the others.
    fn checked(&self) -> [Expr; 2] {
        [&self.months, &self.days].map(|count| types::converted(types::converted(count.clone(), Type::Int32), Type::Int64))
    }

    pub fn plus(self, other: Interval) -> Interval {
        // Then it stays what it is.
        let nothing = Some(dates::Interval::default());
        if other.known() == nothing {
            return self;
        }
        if self.known() == nothing {
            return other;
        }
        // Then comparing it is about this sum, and not about the parts of a difference.
        let is_large = self.is_large || other.is_large;
        let length = (!is_large && (self.length.is_some() || other.length.is_some())).then(|| sum(self.length(), other.length(), Type::Int64));
        Interval { length, is_large, ..Interval::new(sum(self.months, other.months, Type::Int64), sum(self.days, other.days, Type::Int64), sum(self.micros, other.micros, Type::Int64)) }
    }

    pub fn negated(self) -> Interval {
        Interval { kind: self.kind, ..self.times_whole(number(-1)) }
    }

    fn times_whole(self, count: Expr) -> Interval {
        let [months, days, micros] = [self.months, self.days, self.micros].map(|part| product(part, count.clone(), Type::Int64));
        let has_common_nulls = self.has_common_nulls && types::constant(&count).is_some();
        Interval { length: self.length.map(|length| product(length, count, Type::Int64)), has_common_nulls, is_large: self.is_large, ..Interval::new(months, days, micros) }
    }

    /// This many times, or divided by that.
    fn times(self, count: Expr, divides: bool) -> Result<Interval> {
        let is_whole = matches!(count.ty, Type::Int32 | Type::Int64);
        if !divides && is_whole {
            return Ok(self.times_whole(count));
        }
        if !types::is_number(count.ty) && !count.ty.is_float() {
            return unsupported(format!("calculating with INTERVAL and {}", count.ty));
        }
        let real = types::cast(count, Type::Float64)?;
        if divides && types::constant(&real).is_some_and(|bits| f64::from_bits(bits as u64) == 0.0) {
            return Err(Error::NoResult("an interval can't be divided by 0".into()));
        }
        if let (Some(known), Some(bits)) = (self.known(), types::constant(&real)) {
            return known.times_real(f64::from_bits(bits as u64), divides).map(Interval::from).ok_or_else(too_long);
        }
        if let (true, Some(kind)) = (divides && is_whole, self.kind) {
            // What's left of the days and the time are less than a day together, so that's the same.
            let length = types::float_calculation(Arithmetic::Divide, types::converted_float(self.length(), Type::Float64), real);
            return Ok(Interval::of(types::converted_float(length, Type::Interval(kind))));
        }
        Ok(times_real(self, real, divides))
    }

    /// What two of them are compared by: a month has 30 days, and a day 24 hours, as in PostgreSQL and DuckDB. Fails if that doesn't fit in 64 bits.
    pub fn length(&self) -> Expr {
        if let Some(length) = &self.length {
            return length.clone();
        }
        let long_parts = [(&self.months, MONTH), (&self.days, DAY)].map(|(count, unit)| product(count.clone(), number(unit), Type::Int64));
        long_parts.into_iter().rev().fold(self.micros.clone(), |length, part| sum(part, length, Type::Int64))
    }

    /// An interval is null if any of its parts is. For whoever needs only some of them, this makes all of them null then.
    pub fn null_together(self) -> Interval {
        let parts = [&self.months, &self.days, &self.micros];
        // Whether a part is never null without another one.
        let is_constant = |part: &Expr| types::constant(part).is_some();
        let follows = |part: &Expr, other: &Expr| is_constant(part) || self.has_common_nulls && !is_constant(other) || part.is_strict() && other.is_strict() && part.column_numbers().is_subset(&other.column_numbers());
        let [months, days, micros] = parts.map(|part| {
            let mut others: Vec<&Expr> = vec![];
            for other in parts {
                if !follows(other, part) && !others.iter().any(|earlier| follows(other, earlier)) {
                    others.push(other);
                }
            }
            let is_null = others.into_iter().map(|other| other.clone().is_null()).reduce(Expr::or);
            is_null.map_or(part.clone(), |is_null| types::either(is_null, Expr::null(Type::Int64), part.clone()))
        });
        Interval { months, days, micros, ..self }
    }

    /// `extract`. Each part of a negative one is negative.
    pub fn part(self, name: &str) -> Result<Expr> {
        let name = &dates::part_name(name)[..];
        // This one needs all parts anyway.
        let all = if name == "epoch" { self } else { self.null_together() };
        all.part_of_all(name)
    }

    fn part_of_all(self, name: &str) -> Result<Expr> {
        // What's left of the larger unit, in the smaller one.
        let of = |value: &Expr, larger: Option<i64>, unit: i64| {
            let rest = larger.map_or(value.clone(), |larger| with_constant(Arithmetic::Remainder, value.clone(), larger, Type::Int64));
            with_constant(Arithmetic::Divide, rest, unit, Type::Int64)
        };
        const MINUTE: i64 = 60 * SECOND;
        const HOUR: i64 = 60 * MINUTE;
        Ok(match name {
            "millennium" => of(&self.months, None, 12_000),
            "century" => of(&self.months, None, 1200),
            "decade" => of(&self.months, None, 120),
            "year" => of(&self.months, None, 12),
            "quarter" => with_constant(Arithmetic::Add, of(&self.months, Some(12), 3), 1, Type::Int64),
            "month" => of(&self.months, Some(12), 1),
            "day" => self.days,
            "hour" => of(&self.micros, None, HOUR),
            "minute" => of(&self.micros, Some(HOUR), MINUTE),
            "second" => of(&self.micros, Some(MINUTE), SECOND),
            "millisecond" => of(&self.micros, Some(MINUTE), SECOND / 1000),
            "microsecond" => of(&self.micros, Some(MINUTE), 1),
            // As in PostgreSQL and DuckDB, a year has 365.25 days here, and the months that are left have 30.
            "epoch" if self.is_large() => {
                let with = |op: Arithmetic, left: Expr, right: f64| types::float_calculation(op, left, float(right, Type::Float64));
                let real = |value: Expr| types::converted_float(value, Type::Float64);
                let days = with(Arithmetic::Multiply, real(of(&self.months, None, 12)), 365.25);
                let more = sum(product(of(&self.months, Some(12), 1), number(DAYS_PER_MONTH), Type::Int64), self.days, Type::Int64);
                let days = types::float_calculation(Arithmetic::Add, days, real(more));
                types::float_calculation(Arithmetic::Add, with(Arithmetic::Multiply, days, SECONDS_PER_DAY), days::seconds(self.micros, SECOND)?)
            }
            "epoch" => {
                const QUARTER: i64 = DAY / 4;
                let years = product(of(&self.months, None, 12), number(1461 * QUARTER), Type::Int64);
                if !self.has_months() {
                    return days::seconds(self.length(), SECOND);
                }
                let others = Interval { months: of(&self.months, Some(12), 1), length: None, ..self };
                days::seconds(sum(years, others.length(), Type::Int64), SECOND)?
            }
            _ => return unsupported(format!("the `{name}` of an interval")),
        })
    }

    /// `date_trunc`, towards zero.
    pub fn start_of(self, name: &str) -> Result<Expr> {
        let Some(unit) = dates::Interval::unit(name) else { return unsupported(format!("`date_trunc` of an interval with `{name}`")) };
        let of = |value: Expr, unit: i64| with_constant(Arithmetic::Multiply, with_constant(Arithmetic::Divide, value, unit, Type::Int64), unit, Type::Int64);
        let Interval { months, days, micros, is_large, .. } = self.null_together();
        let start = match unit {
            dates::Interval { months: unit @ 1.., .. } => Interval::new(of(months, unit), number(0), number(0)),
            // As in PostgreSQL, a week is one of the same month.
            dates::Interval { days: unit @ 1.., .. } => Interval::new(months, of(days, unit), number(0)),
            dates::Interval { micros: unit, .. } => Interval::new(months, days, of(micros, unit)),
        };
        Interval { is_large, ..start }.value()
    }

    /// The one that's between two stored ones, at a distance from 0 to 1.
    pub fn between(lower: Expr, upper: Expr, distance: Expr) -> Expr {
        let [lower, upper] = [lower, upper].map(Interval::of);
        let difference = upper.plus(lower.clone().negated());
        lower.plus(times_real(difference, distance, false)).packed()
    }

    /// Its months and days as those of a local time, and the time that passes after that, for adding it to a value of this type.
    pub fn next_to(self, ty: Type) -> Interval {
        // All days have the same length, or it's about time that passed.
        let is_time = !self.has_months() && ty.zone().is_none() || self.kind == Some(IntervalKind::Passed);
        if self.length.is_some() && is_time { Interval::new(number(0), number(0), self.length()) } else { self }
    }
}

fn too_long() -> Error {
    Error::NoResult("the interval is too long".into())
}

/// The same as [`dates::Interval::times_real`] for parts that are only known later.
fn times_real(interval: Interval, count: Expr, divides: bool) -> Interval {
    let calculate = |op: Arithmetic, left: Expr, right: Expr| types::float_calculation(op, left, right);
    let with = |op: Arithmetic, left: Expr, right: f64| types::float_calculation(op, left, float(right, Type::Float64));
    let of = |function: FloatFunction, value: Expr| Expr::of_float(function, value);
    let whole = |value: Expr| {
        let is_negative = types::against(Comparison::Lt, value.clone(), 0, 0).expect("it's a number");
        types::either(is_negative, of(FloatFunction::Ceil, value.clone()), of(FloatFunction::Floor, value))
    };
    let rest = |value: &Expr| calculate(Arithmetic::Subtract, value.clone(), whole(value.clone()));
    let rounded = |value: Expr| of(FloatFunction::Round(6), value);
    let part = |part: Expr| calculate(if divides { Arithmetic::Divide } else { Arithmetic::Multiply }, types::converted_float(part, Type::Float64), count.clone());
    let as_number = |value: Expr| types::converted_float(value, Type::Int64);

    let Interval { months, days, micros, is_large, .. } = interval;
    if [&months, &days].into_iter().all(is_zero) {
        return Interval::new(months, days, as_number(part(micros)));
    }
    let (new_months, days_of_month) = if is_zero(&months) { (months, None) } else {
        let months = part(months);
        (as_number(whole(months.clone())), Some(rounded(with(Arithmetic::Multiply, rest(&months), DAYS_PER_MONTH as f64))))
    };
    let days = part(days);
    let left = days_of_month.iter().map(&rest).fold(rest(&days), |left, more| calculate(Arithmetic::Add, left, more));
    let seconds = rounded(with(Arithmetic::Multiply, left, SECONDS_PER_DAY));
    let more_days = whole(with(Arithmetic::Divide, seconds.clone(), SECONDS_PER_DAY));
    let seconds = calculate(Arithmetic::Subtract, seconds, with(Arithmetic::Multiply, more_days.clone(), SECONDS_PER_DAY));
    let new_days = days_of_month.map(whole).into_iter().chain([more_days]).fold(whole(days), |days, more| calculate(Arithmetic::Add, days, more));
    let micros = calculate(Arithmetic::Add, part(micros), with(Arithmetic::Multiply, seconds, 1e6));
    Interval { is_large, ..Interval::new(new_months, as_number(new_days), as_number(micros)) }
}

/// The sum or the average of some intervals, given the sums of their months, days and microseconds, and how many there were.
pub fn of_sums(mut columns: impl Iterator<Item = Expr>, is_average: bool, is_large: bool) -> Expr {
    let mut next = || columns.next().expect("all of its parts are there");
    let sums = Interval::new(next(), next(), next());
    let result = if is_average { shared(sums, next()) } else { sums };
    Interval { is_large, ..result }.packed()
}

/// An interval divided by a whole number. As for any other division, what's left of the months becomes days, and what's left of the days becomes time. But with whole numbers,
/// only the microseconds are rounded. PostgreSQL also rounds the days in between, so its averages can be a few hundredths of a second off.
fn shared(Interval { months, days, micros, .. }: Interval, count: Expr) -> Interval {
    let calculate = |op: Arithmetic, left: Expr, right: Expr| types::calculation(op, left, right, Type::Int64);
    let divided = |value: &Expr| [Arithmetic::Divide, Arithmetic::Remainder].map(|op| calculate(op, value.clone(), count.clone()));
    let [months, left] = divided(&months);
    let [of_months, left_of_months] = divided(&product(left, number(DAYS_PER_MONTH), Type::Int64));
    let [days, left] = divided(&days);
    let [more, left] = divided(&calculate(Arithmetic::Add, left_of_months, left));
    let days = [of_months, more].into_iter().fold(days, |days, more| calculate(Arithmetic::Add, days, more));
    let real = |value: Expr| types::converted_float(value, Type::Float64);
    let rest = types::float_calculation(Arithmetic::Multiply, real(left), float(DAY as f64, Type::Float64));
    let all = types::float_calculation(Arithmetic::Add, real(micros), rest);
    Interval::new(months, days, types::converted_float(types::float_calculation(Arithmetic::Divide, all, real(count)), Type::Int64))
}

/// The type of a table's column once its intervals can be large. Those in lists stay as they are.
pub fn with_large(ty: Type) -> Type {
    match ty {
        PARTS => LARGE,
        Type::Struct(of) => Type::of_fields(StructFields { fields: of.fields.iter().map(|(name, ty)| (name.clone(), with_large(*ty))).collect(), unsupported: of.unsupported.clone() }),
        _ => ty,
    }
}

/// What a value is compared, sorted and grouped by. For all but intervals, that's the value itself. For large ones, it's a text.
pub fn key(value: Expr) -> Expr {
    match value.ty {
        LARGE if types::is_null(&value) => Expr::null(Type::Text),
        LARGE => Expr::of_text(TextFunction::IntervalLength, value),
        Type::Interval(_) => types::converted(Interval::of(value).length(), LENGTH),
        _ => value,
    }
}

/// A value that can be sorted and grouped by: for those with all of their parts, that's the length.
pub fn sortable(value: Expr) -> Expr {
    if has_parts(value.ty) { key(value) } else { value }
}

/// Compares two intervals of any kind.
pub fn compare(op: Comparison, left: Expr, right: Expr) -> Result<Expr> {
    if [left.ty, right.ty].contains(&LARGE) {
        let [left, right] = [as_kind(left, IntervalKind::Large)?, as_kind(right, IntervalKind::Large)?].map(key);
        return Ok(Expr::compare_texts(op, left, right));
    }
    types::compare(op, key(left), key(right))
}

/// Lists are compared byte by byte, which would be wrong for intervals that have the same length, but other parts.
pub fn check_key(ty: Type) -> Result<()> {
    match lists::values_of(ty) {
        Some(PARTS | LARGE) => unsupported(format!("comparing, sorting or grouping {ty}, because intervals of the same length can look different")),
        Some(of) => check_key(of),
        None => Ok(()),
    }
}

/// The rows of a table in groups. Intervals with all of their parts are grouped by their length, and each group has one of them:
///
/// ```text
/// GROUP BY i, x → GROUP BY length(i), x, with min(i)
/// ```
pub fn grouped(context: &Context, input: Plan, keys: Vec<Expr>, sets: Vec<KeySet>, aggregates: Vec<Aggregate>) -> Plan {
    if !keys.iter().any(|key| has_parts(key.ty)) {
        return Plan::Aggregate { input: Box::new(input), keys, sets, aggregates };
    }
    // After the keys, there's a column that says which of them are missing, if there are several sets.
    let missing = (!sets.is_empty()).then(|| Expr::column(keys.len(), type_of_missing_keys(keys.len())));
    let first = keys.len() + missing.iter().len();
    let mut next = first + aggregates.len();
    let columns = keys.iter().enumerate().map(|(number, key)| {
        if !has_parts(key.ty) {
            return Expr::column(number, key.ty);
        }
        next += 1;
        // Where the key is missing, it's null.
        Expr::case(Expr::column(number, sortable(key.clone()).ty).is_null(), Expr::null(key.ty), Expr::column(next - 1, key.ty))
    });
    let columns: Vec<Expr> = columns.collect();
    let columns: Vec<Expr> = columns.into_iter().chain(missing).chain(aggregates.iter().enumerate().map(|(number, aggregate)| Expr::column(first + number, aggregate.ty()))).collect();
    let ones = keys.iter().filter(|key| has_parts(key.ty)).cloned().map(Aggregate::Min);
    let aggregates = aggregates.into_iter().chain(ones).collect();
    let groups = Plan::Aggregate { input: Box::new(input), keys: keys.into_iter().map(sortable).collect(), sets, aggregates };
    let names = (0..columns.len()).map(|number| number.to_string()).collect();
    let query = context.add(Query::new(Plan::Project { input: Box::new(groups), columns }, names));
    Plan::Scan { origin: Origin::Query(query), facts: context.schema_of(query).facts }
}

/// The kind that all of these can have. If they are different ones, that's the one with all parts, unless only constants would have another one.
pub fn common_kind<'a>(values: impl Iterator<Item = &'a Expr>) -> IntervalKind {
    let kind = |value: &Expr| if let Type::Interval(kind) = value.ty { kind } else { IntervalKind::Parts };
    let same = |kinds: Vec<IntervalKind>| if kinds.iter().all(|kind| *kind == kinds[0]) { kinds.first().copied() } else { Some(IntervalKind::Parts) };
    let (constants, others): (Vec<&Expr>, Vec<&Expr>) = values.filter(|value| !types::is_null(value)).partition(|value| of_constant(value).is_some());
    if constants.iter().chain(&others).any(|value| value.ty == LARGE) {
        return IntervalKind::Large;
    }
    let of_constants = || same(constants.iter().map(|value| kind(value)).collect()).unwrap_or(IntervalKind::Time);
    let Some(kind) = same(others.into_iter().map(kind).collect()) else { return of_constants() };
    if constants.iter().all(|value| fits(value, kind)) { kind } else { IntervalKind::Parts }
}

fn of_constant(value: &Expr) -> Option<dates::Interval> {
    if is_interval(value.ty) { Interval::of(value.clone()).known() } else { None }
}

/// Whether a constant looks the same as this kind.
fn fits(value: &Expr, kind: IntervalKind) -> bool {
    let Some(dates::Interval { months: 0, days, micros }) = of_constant(value) else { return false };
    match kind {
        IntervalKind::Time => days == 0,
        // With the same sign, and less than a day of time.
        IntervalKind::Days | IntervalKind::Passed => micros.abs() < DAY && days.signum() * micros.signum() >= 0,
        IntervalKind::Parts | IntervalKind::Large => false,
    }
}

/// As a value of this kind, which is the common one of several. A large one stays one.
pub fn as_kind(value: Expr, kind: IntervalKind) -> Result<Expr> {
    match value.ty {
        Type::Interval(own) if own == kind => Ok(value),
        _ if types::is_null(&value) => Ok(Expr::null(Type::Interval(kind))),
        PARTS if kind == IntervalKind::Large => Ok(Interval::from_parts(value).packed_large()),
        LARGE if kind == IntervalKind::Parts => Ok(value),
        _ if kind == IntervalKind::Large => Ok(Interval::of(value).packed_large()),
        _ if kind != IntervalKind::Parts => Ok(types::converted(Interval::of(value).length(), Type::Interval(kind))),
        _ => Ok(Interval::of(value).packed()),
    }
}

/// `+`, `-` and `*` of two values, of which at least one is an interval.
pub fn arithmetic(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
    let timed = |value: Expr| if is_interval(value.ty) { Timed::Interval(Interval::of(value)) } else { Timed::Value(value) };
    let (l, r) = (left.ty, right.ty);
    match combined(op, timed(left), timed(right))? {
        Some(result) => result.value(),
        None => unsupported(format!("calculating with {l} and {r}")),
    }
}

/// The same for something that isn't a value yet. `None` if that's not possible.
fn combined(op: Arithmetic, left: Timed, right: Timed) -> Result<Option<Timed>> {
    let signed = |interval: Interval| if op == Arithmetic::Subtract { interval.negated() } else { interval };
    let is_sum = matches!(op, Arithmetic::Add | Arithmetic::Subtract);
    let can_move = |value: &Expr| types::is_moment(value.ty) || value.ty.is_time_of_day();
    Ok(Some(match (left, right) {
        (Timed::Interval(interval), Timed::Value(count)) | (Timed::Value(count), Timed::Interval(interval)) if op == Arithmetic::Multiply => Timed::Interval(interval.times(count, false)?),
        (Timed::Interval(left), Timed::Interval(right)) if is_sum => Timed::Interval(left.plus(signed(right))),
        (Timed::Value(value), Timed::Interval(interval)) if is_sum && can_move(&value) => Timed::Value(days::added(value, signed(interval))?),
        (Timed::Interval(interval), Timed::Value(value)) if op == Arithmetic::Add && can_move(&value) => Timed::Value(days::added(value, interval)?),
        // Nothing says whether it's a date or an interval.
        (Timed::Value(null), Timed::Interval(_)) | (Timed::Interval(_), Timed::Value(null)) if types::is_null(&null) => Timed::Value(Expr::null(Type::Timestamp)),
        _ => return Ok(None),
    }))
}

impl Timed {
    /// As a value of its own.
    pub fn value(self) -> Result<Expr> {
        match self {
            Timed::Value(value) => Ok(value),
            Timed::Interval(interval) => interval.value(),
        }
    }

    fn without_small(self) -> Timed {
        match self {
            Timed::Value(value) => Timed::Value(value.without_small()),
            interval => interval,
        }
    }

    /// For comparing it with something.
    pub fn for_comparison(self) -> Expr {
        match self {
            Timed::Value(value) => value.without_small(),
            Timed::Interval(interval) if interval.is_large() => interval.packed(),
            Timed::Interval(interval) => types::converted(interval.length(), LENGTH),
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
    let timed_value = |value: Expr| if is_interval(value.ty) { Timed::Interval(Interval::of(value)) } else { Timed::Value(value) };
    match expr {
        ast::Expr::Nested(inner) => timed(inner, scope),
        _ if can_be_interval(expr) => match json::column(expr, scope)? {
            Some(column) => Ok(timed_value(column)),
            None => Ok(match calculated(expr, scope)? {
                Timed::Value(value) => timed_value(value),
                interval => interval,
            }),
        },
        _ => exact(expr, scope).map(timed_value),
    }
}

/// The same for one that [can be an interval](can_be_interval), and that isn't a column.
pub fn calculated(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Timed> {
    let result = calculated_from(expr, scope)?;
    let context = scope.around().context;
    Ok(match result {
        Timed::Interval(interval) => Timed::Interval(context.interval(interval)),
        // It came from a text, and also has a type.
        Timed::Value(value) if is_interval(value.ty) => {
            context.type_of_intervals();
            Timed::Value(value)
        }
        value => value,
    })
}

fn calculated_from(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Timed> {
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
            (_, Timed::Value(value)) => {
                let kind = if scope.around().context.has_large_intervals() { IntervalKind::Large } else { IntervalKind::Time };
                types::cast(value, Type::Interval(kind)).map(Timed::Value)
            }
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
            let written = [&**left, &**right];
            let (left, right) = match (timed(left, scope)?, timed(right, scope)?) {
                (Timed::Value(left), Timed::Value(right)) => numbers_without_quotes(written, [left, right])?.map(Timed::Value).into(),
                sides => sides,
            };
            let op = match op {
                BinaryOperator::Plus => Arithmetic::Add,
                BinaryOperator::Minus => Arithmetic::Subtract,
                BinaryOperator::Multiply => Arithmetic::Multiply,
                _ => return divided(expr, (left, right)),
            };
            if let (Timed::Value(left), Timed::Value(right)) = (&left, &right) {
                if left.ty == Type::Json && op == Arithmetic::Subtract {
                    return changing_json::without(expr, left.clone(), right.clone()).map(Timed::Value);
                }
                return types::arithmetic(op, left.clone(), right.clone()).map(Timed::Value);
            }
            let [left, right] = [left, right].map(Timed::without_small);
            combined(op, left, right)?.map_or_else(|| unsupported(expr), Ok)
        }
        _ => unreachable!("`{expr}` is never an interval"),
    }
}

fn divided(expr: &ast::Expr, sides: (Timed, Timed)) -> Result<Timed> {
    match sides {
        (Timed::Value(left), Timed::Value(right)) => types::quotient(left, right).map(Timed::Value),
        (Timed::Interval(interval), Timed::Value(count)) => interval.times(count.without_small(), true).map(Timed::Interval),
        _ => unsupported(expr),
    }
}

/// The interval that a text stands for.
pub fn constant(text: &str) -> Result<Interval> {
    dates::Interval::new(text, None).map(Interval::from).ok_or_else(|| Error::NotConverted(cannot_convert(text.as_bytes(), Type::Interval(IntervalKind::Parts))))
}

/// The same for a text that isn't known yet. If there's none, that's an error, or null. Unless it may be a large one, a length that doesn't fit is always an error.
pub fn of_text(text: Expr, kind: IntervalKind, or_null: bool) -> Result<Expr> {
    if let ExprKind::Text(text) = &text.kind {
        let known = constant(&String::from_utf8_lossy(text.bytes()));
        return if known.is_err() && or_null { Ok(Expr::null(PARTS)) } else { known?.value() };
    }
    let value = Expr::of_text(TextFunction::ReadInterval { explains: !or_null, can_be_cut: kind == IntervalKind::Large }, text);
    let len = Expr::of_text(TextFunction::Length, value.clone().as_text(Type::Text));
    let is = |op, count: usize| Expr::compare(op, len.clone(), number(count as i64));
    // An error is always longer than an interval.
    let error = Expr::case(is(Comparison::Gt, LONG), value.clone().rest(), number(0));
    let checked = Expr { ty: PARTS, kind: ExprKind::Parsed { value: Box::new(value), error: Box::new(error) } };
    let result = if or_null { Expr::case(is(Comparison::Eq, 0), Expr::null(PARTS), checked) } else { checked };
    if kind == IntervalKind::Large { as_kind(result, kind) } else { Ok(result) }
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

/// The seven arguments of `make_interval`, as in PostgreSQL: `make_interval(1, 2)` is a year and two months, and so is `make_interval(months => 2, years => 1)`. The others are 0.
pub fn arguments_by_name(expr: &ast::Expr, function: &ast::Function) -> Result<Vec<ast::Expr>> {
    const NAMES: [&str; 7] = ["years", "months", "weeks", "days", "hours", "mins", "secs"];
    let ast::FunctionArguments::List(list) = &function.args else { return unsupported(expr) };
    let mut arguments: Vec<Option<ast::Expr>> = vec![None; NAMES.len()];
    for (number, argument) in list.args.iter().enumerate() {
        let (place, value) = match argument {
            ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(value)) => (number, value),
            ast::FunctionArg::ExprNamed { name: ast::Expr::Identifier(name), arg: ast::FunctionArgExpr::Expr(value), .. } if let Some(place) = NAMES.iter().position(|other| name.value.eq_ignore_ascii_case(other)) => (place, value),
            _ => return unsupported(format!("`{expr}`, because its arguments are called {}", NAMES.join(", "))),
        };
        match arguments.get_mut(place) {
            Some(argument @ None) => *argument = Some(value.clone()),
            _ => return unsupported(format!("`{expr}`, because it has too many arguments")),
        }
    }
    Ok(arguments.into_iter().map(|argument| argument.unwrap_or_else(|| parsed_expr("0"))).collect())
}
