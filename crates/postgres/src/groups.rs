//! Groups and totals that the server makes for each range of pages, and how these become the ones of the whole table.
//!
//! What comes back is a table again, with the keys and what's needed for the aggregates. The same group can come once for each range, so somebody still has to put them together. That's far less work than
//! sending all rows if there are few groups. If there are many, the rows can come as they are, as groups with a single row each, and nobody else notices a difference.
//!
//! **Only what means exactly the same there** is made by the server. So these aren't: sums and groups of floats, because of their order, `NaN` and `-0`, and anything about a `numeric` that doesn't say how many digits it has.

use crate::{
    catalog::{Estimates, Relation, RemoteColumn},
    conditions::Filter,
    kernels::Kind,
    scan::{CONNECTIONS, MOST_NUMBERS, Output, PAGES_PER_CONNECTION, Plan},
    types::{Conversion, Reading, Sent, quoted},
};
use extension::{Bounds, Column, Estimate, Facts, Key, Partial, Rounding, Schema, TimeUnit, Type, calendar::{DAY, HOUR, SECOND, days}};

/// If there are more groups than this part of the rows, it's better to send the rows.
const MOST_GROUPS: f64 = 0.1;

/// How many rows a range has once the scan knows how fast the server is, if the table is large enough. That's about what it groups in [`TIME`](crate::scan).
const ROWS_OF_RANGE: f64 = 400_000.0;

/// From this correlation on, a table counts as stored in the order of a column.
const IN_ORDER: f64 = 0.95;

/// The groups that a query wants.
pub struct Grouped {
    /// The keys, and then what it wants to know.
    outputs: Vec<Output>,
    keys: Vec<String>,
    /// About how many groups there are, if the statistics know that for all keys.
    pub expected: Option<ExpectedGroups>,
}

/// About how many groups there are in a range of pages.
#[derive(Clone, Copy, Debug)]
pub struct ExpectedGroups {
    /// How many rows the table has.
    rows: f64,
    /// How many there are in all of it. Without any keys, it's one.
    groups: f64,
    /// Different values of the keys that are spread over the whole table, so each range can have all of them.
    everywhere: f64,
    /// Those of the others, by which the table is stored. A range only has its part of them.
    in_order: f64,
    /// How many rows the ranges have, once the scan has found out how fast the server is.
    rows_of_range: f64,
}

/// What a column needs to have for an aggregate.
struct Of<'a> {
    name: &'a str,
    sql: String,
    reading: Reading,
    is_never_null: bool,
}

impl Grouped {
    /// The columns are numbered among those that can be [read](crate::types::readable). `None` if the server can't do all of it, or if that wouldn't mean the same.
    pub fn new(relation: &Relation, readable: &[(usize, Reading)], keys: &[Key], partial: &[Partial]) -> Option<Grouped> {
        let of = |number: usize| {
            // The one after them is the number of a row.
            let (place, reading) = readable.get(number)?;
            let RemoteColumn { name, is_never_null, .. } = &relation.columns[*place];
            // The server can't compare JSON.
            let reading = if reading.from.0 == 114 { Reading { cast: "::text", from: (25, -1), ..reading.clone() } } else { reading.clone() };
            Some(Of { name, sql: compared(name, &reading), reading, is_never_null: *is_never_null })
        };
        let mut outputs = vec![];
        for Key { column, rounding } in keys {
            let Of { name, sql: row, reading, is_never_null } = of(*column)?;
            if !can_be_key(&reading) {
                return None;
            }
            // If rows come instead, nobody has to round anything. Whatever is calculated from it is the same.
            let sql = rounding.map_or(Some(row.clone()), |rounding| rounded(&row, &reading, rounding))?;
            outputs.push(Output { name: name.into(), row, sql, reading, is_nullable: !is_never_null, of_values: None });
        }
        let has_keys = !keys.is_empty();
        for partial in partial {
            outputs.push(match *partial {
                Partial::Rows => count_all(),
                Partial::Count(column) => count(&of(column)?),
                Partial::Sum(column) => sum(&of(column)?, has_keys)?,
                Partial::Min(column) => extreme(&of(column)?, true, has_keys)?,
                Partial::Max(column) => extreme(&of(column)?, false, has_keys)?,
            });
        }
        let expected = ExpectedGroups::new(relation, &outputs[..keys.len()], keys);
        Some(Grouped { keys: outputs[..keys.len()].iter().map(|output| output.sql.clone()).collect(), outputs, expected })
    }

    /// Whether it's better to send the rows, going by what's known before.
    pub fn are_too_many(&self) -> bool {
        self.expected.is_some_and(|expected| expected.are_too_many())
    }

    /// The query for some of its columns, in this order.
    pub fn plan(&self, relation: &Relation, columns: &[usize], filter: Filter) -> Plan {
        Plan::of_groups(relation, columns.iter().map(|column| self.outputs[*column].clone()).collect(), self.keys.clone(), self.expected, filter)
    }

    /// What its table looks like, given how many rows there are at most in the other one.
    pub fn schema(&self, most_rows: usize) -> Schema {
        let count = self.keys.len();
        let columns = self.outputs.iter().enumerate().map(|(number, Output { reading, is_nullable, of_values, .. })| {
            let ty = reading.ty.stored_types()[0];
            let bounds = match of_values {
                // Never more than all of them.
                Some(limits) if number >= count => {
                    let [min, max] = limits.map(|limit| limit as i128 * most_rows as i128);
                    match (i64::try_from(min.min(0)), i64::try_from(max.max(0))) {
                        (Ok(min), Ok(max)) => Bounds { min, max, nullable: *is_nullable },
                        _ => return Column::any(ty, *is_nullable),
                    }
                }
                _ => return Column::any(ty, *is_nullable),
            };
            Column::new(ty, bounds)
        });
        // Each range has one if there are no keys, also if it has no rows. It's an error if there are [too many](Plan::most_groups), and the rows of a table with more than that never come instead.
        let facts = Facts { most_rows: most_rows.saturating_add(most_rows / 100 + 1000).min(MOST_NUMBERS as usize), estimated_rows: Estimate(self.expected.map_or(most_rows, |expected| (expected.groups as usize).saturating_mul(4)).min(most_rows)), columns: columns.collect() };
        Schema::new(self.outputs.iter().map(|output| output.name.clone()), facts)
    }
}

impl ExpectedGroups {
    fn new(relation: &Relation, outputs: &[Output], keys: &[Key]) -> Option<ExpectedGroups> {
        let rows = relation.estimated_rows?.max(1.0);
        let (mut everywhere, mut in_order) = (1.0, 1.0);
        for (output, key) in outputs.iter().zip(keys) {
            let Estimates { different, order, ends, .. } = relation.columns.iter().find(|column| column.name == output.name)?.estimates.as_ref()?;
            // It's a part of the rows if it's negative.
            let mut different = if *different < 0.0 { -different * rows } else { *different };
            if let (Some(rounding), Some([first, last])) = (key.rounding, ends) {
                let length = moment(last)?.saturating_sub(moment(first)?);
                different = different.min(length as f64 / rounding.unit.micros() as f64 + 1.0);
            }
            *if order.is_some_and(|order| order.abs() > IN_ORDER) { &mut in_order } else { &mut everywhere } *= different.max(1.0);
        }
        let has_ranges = relation.pages.is_some_and(|pages| pages.all > PAGES_PER_CONNECTION);
        let rows_of_range = if has_ranges { (rows / (2 * CONNECTIONS) as f64).min(ROWS_OF_RANGE) } else { rows };
        Some(ExpectedGroups { rows, groups: (everywhere * in_order).min(rows), everywhere, in_order, rows_of_range })
    }

    /// If nothing is known about the keys, only how many rows there are. It starts with groups then.
    pub fn unknown(rows: f64) -> ExpectedGroups {
        ExpectedGroups { rows, groups: rows, everywhere: 1.0, in_order: 1.0, rows_of_range: ROWS_OF_RANGE }
    }

    /// How many different keys there can be in a range. Not all of them have to come.
    fn possible(&self, rows: f64) -> f64 {
        self.everywhere * (self.in_order * rows / self.rows).max(1.0)
    }

    /// Whether it's better to send the rows.
    pub fn are_too_many(&self) -> bool {
        let rows = self.rows_of_range.max(1.0);
        groups_in(rows, self.possible(rows)) > rows * MOST_GROUPS
    }

    /// The same estimate, after a range with this many rows has had this many groups.
    pub fn corrected(self, rows: f64, groups: f64) -> ExpectedGroups {
        let factor = possible_for(rows, groups) / self.possible(rows);
        ExpectedGroups { everywhere: self.everywhere * factor, rows_of_range: self.rows_of_range.max(rows), ..self }
    }
}

/// About how many groups some rows have, if each of them could be in any of these: `possible * (1 - e^(-rows / possible))`.
fn groups_in(rows: f64, possible: f64) -> f64 {
    -possible * (-rows / possible).exp_m1()
}

/// How many groups are possible if there were so many.
fn possible_for(rows: f64, groups: f64) -> f64 {
    // With as many as rows, it could be any number.
    let (mut fewest, mut most) = (groups.max(1.0), rows.max(1.0) * 1e4);
    for _ in 0..50 {
        let middle = (fewest * most).sqrt();
        *if groups_in(rows, middle) < groups { &mut fewest } else { &mut most } = middle;
    }
    fewest
}

/// A column as it has to be compared. Texts go by their bytes, whatever the server thinks about their order, or about which ones are the same.
pub(crate) fn compared(name: &str, reading: &Reading) -> String {
    let sql = quoted(name) + reading.cast;
    // Only these have a collation. Enums and `name` don't, or always the right one.
    let is_text = matches!(reading.from.0, 25 | 1043);
    if is_text { format!("{sql} COLLATE \"C\"") } else { sql }
}

/// A timestamp that's rounded down. The server does that in the time zone of the session, and that's always UTC.
fn rounded(sql: &str, reading: &Reading, Rounding { unit, from }: Rounding) -> Option<String> {
    let is_zoned = match reading.from.0 {
        1114 => false,
        1184 => true,
        _ => return None,
    };
    let truncated = |unit: &str| format!("date_trunc('{unit}', {sql})");
    let rounded = match unit {
        TimeUnit::Second => truncated("second"),
        TimeUnit::Minute => truncated("minute"),
        // The minute of an infinite one is null.
        TimeUnit::QuarterHour => format!("CASE WHEN isfinite({sql}) THEN {} + floor(date_part('minute', {sql}) / 15) * interval '15 minutes' ELSE {sql} END", truncated("hour")),
        TimeUnit::Hour => truncated("hour"),
        TimeUnit::Day => truncated("day"),
    };
    if from == i64::MIN {
        return Some(rounded);
    }
    let start = format!("to_timestamp({})", from.div_euclid(SECOND) + 1);
    let start = if is_zoned { start } else { format!("({start} AT TIME ZONE 'UTC')") };
    Some(format!("CASE WHEN {sql} >= {start} THEN {rounded} ELSE {sql} END"))
}

/// About which moment this is, in microseconds. It's from the statistics, and looks like `2024-05-01` or `2024-05-01 12:34:56.789+00`.
fn moment(text: &str) -> Option<i64> {
    let (date, time) = text.split_once(' ').unwrap_or((text, ""));
    let [year, month, day] = date.split('-').map(|part| part.parse().ok()).collect::<Option<Vec<i64>>>()?[..] else { return None };
    let hour: i64 = time.get(..2).and_then(|hour| hour.parse().ok()).unwrap_or(0);
    (!text.ends_with("BC") && (1..=12).contains(&month)).then(|| days(year, month, day) * DAY + hour * HOUR)
}

/// Whether two values are the same for the server if they are for us, and the other way around.
fn can_be_key(reading: &Reading) -> bool {
    !reading.ty.is_float() && !matches!(reading.sent, Sent::Other(Conversion::List(_))) && !is_open(reading)
}

/// Whether the server has the same order as we do. Enums have one of their own, and for a `char(n)`, spaces at the end don't count.
pub(crate) fn can_be_sorted(reading: &Reading) -> bool {
    match &reading.sent {
        _ if !reading.cast.is_empty() || is_open(reading) => false,
        Sent::Value(Kind::Bytes) => matches!(reading.from.0, 25 | 1043),
        Sent::Other(_) => false,
        Sent::Value(_) => true,
    }
}

/// A `numeric` that doesn't say how many digits it has.
fn is_open(reading: &Reading) -> bool {
    matches!(reading.sent, Sent::Value(Kind::Decimal { .. })) && reading.from.1 < 4
}

const BIGINT: Reading = Reading { ty: Type::Int64, cast: "", from: (20, -1), sent: Sent::Value(Kind::Number { bytes: 8 }) };

/// A `numeric` as the result of a calculation, where the type doesn't say how many digits it has. But we know how many come after the point.
fn numeric(digits: u8, scale: u8) -> Reading {
    Reading { ty: Type::Decimal { digits, scale }, cast: "", from: (1700, -1), sent: Sent::Value(Kind::Decimal { digits, scale, is_large: false }) }
}

/// A `numeric` whose type doesn't say how many digits it has, as for a sum. A cast wouldn't change that.
fn without_digits(sql: &str) -> String {
    format!("(+ {sql})")
}

fn count_all() -> Output {
    Output { name: "count(*)".into(), sql: "count(*)".into(), row: "1::int8".into(), reading: BIGINT, is_nullable: false, of_values: Some([0, 1]) }
}

fn count(Of { name, sql, .. }: &Of) -> Output {
    Output { name: format!("count({name})"), sql: format!("count({sql})"), row: format!("({sql} IS NOT NULL)::int4::int8"), reading: BIGINT, is_nullable: false, of_values: Some([0, 1]) }
}

/// Of whole numbers and decimals. The server makes a larger type of each, so that no sum of a range can be too large.
fn sum(Of { name, sql, reading, is_never_null }: &Of, has_keys: bool) -> Option<Output> {
    let result = match (&reading.sent, reading.ty) {
        _ if reading.ty.is_float() || is_open(reading) => return None,
        (Sent::Value(Kind::Number { bytes: 2 | 4 }), _) => BIGINT,
        (Sent::Value(Kind::Number { .. }), _) => numeric(38, 0),
        (Sent::Value(Kind::Decimal { .. }), Type::Decimal { scale, .. }) => numeric(38, scale),
        _ => return None,
    };
    let row = match (result.from.0, reading.from.0) {
        (20, _) => format!("{sql}::int8"),
        (_, 1700) => without_digits(sql),
        _ => format!("{sql}::numeric"),
    };
    // A decimal with more digits can be anything.
    let limits = reading.ty.limits();
    let of_values = (!reading.ty.can_be_large()).then_some([limits.min, limits.max]);
    Some(Output { name: format!("sum({name})"), sql: format!("sum({sql})"), row, reading: result, is_nullable: !(has_keys && *is_never_null), of_values })
}

fn extreme(Of { name, sql, reading, is_never_null }: &Of, is_min: bool, has_keys: bool) -> Option<Output> {
    let function = match (&reading.sent, reading.from.0) {
        _ if reading.ty.is_float() || is_open(reading) => return None,
        // Texts, but no other bytes, and no enums, because these have an order of their own.
        (Sent::Value(Kind::Bytes), from) if !matches!(from, 25 | 1043) => return None,
        // There's no function for the smallest UUID.
        (Sent::Value(Kind::Uuid) | Sent::Other(_), _) => return None,
        (Sent::Value(Kind::Boolean), _) => ["bool_and", "bool_or"],
        _ => ["min", "max"],
    }[!is_min as usize];
    // The result of a `numeric` doesn't say how many digits it has.
    let result = Reading { from: (if reading.from.0 == 1043 { 25 } else { reading.from.0 }, -1), cast: "", ..reading.clone() };
    let row = match reading.from.0 {
        1043 => format!("({sql})::text"),
        1700 => without_digits(sql),
        _ => sql.clone(),
    };
    Some(Output { name: format!("{function}({name})"), sql: format!("{function}({sql})"), row, reading: result, is_nullable: !(has_keys && *is_never_null), of_values: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many different values some keys of a table have: those that are everywhere, and those by which it's stored.
    fn expected(rows: f64, everywhere: f64, in_order: f64) -> ExpectedGroups {
        ExpectedGroups { rows, groups: everywhere * in_order, everywhere, in_order, rows_of_range: ROWS_OF_RANGE }
    }

    #[test]
    fn moments_of_statistics() {
        assert_eq!(moment("1970-01-02"), Some(DAY));
        assert_eq!(moment("1970-01-02 05:59:59.5+00"), Some(DAY + 5 * HOUR));
        assert_eq!(moment("12024-01-01 00:00:00"), Some(days(12024, 1, 1) * DAY));
        assert!([moment("infinity"), moment("0044-03-15 BC"), moment("")].iter().all(Option::is_none));
    }

    #[test]
    fn groups_of_a_range() {
        let rows = 6e6;
        for (everywhere, in_order, are_too_many) in [
            (1.0, 1.0, false),
            (10_000.0, 1.0, false),
            // One for 30 rows, but nearly half of them are in each range.
            (200_000.0, 1.0, true),
            (1.0, 200_000.0, false),
            (1.0, 1_500_000.0, true),
            // A few for each day, and then very many.
            (100.0, 2500.0, false),
            (100_000.0, 2500.0, true),
        ] {
            let known = expected(rows, everywhere, in_order);
            assert_eq!(known.are_too_many(), are_too_many, "{known:?}");
            // Whatever was expected before, the first range corrects it.
            let first = 50_000.0;
            let groups = groups_in(first, known.possible(first));
            assert!((possible_for(first, groups) / known.possible(first) - 1.0).abs() < 0.01 || groups > 0.99 * first, "{known:?}");
            for wrong in [0.1, 10.0] {
                let wrong = ExpectedGroups { everywhere: everywhere * wrong, ..known };
                assert_eq!(wrong.corrected(first, groups).are_too_many(), are_too_many, "{wrong:?}, {groups}");
            }
        }
        // Nothing is known, and all of them are different.
        assert!(!ExpectedGroups::unknown(rows).are_too_many());
        assert!(ExpectedGroups::unknown(rows).corrected(50_000.0, 50_000.0).are_too_many());
        assert!(!ExpectedGroups::unknown(rows).corrected(50_000.0, 20.0).are_too_many());
    }
}
