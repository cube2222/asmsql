//! Groups and totals that the server makes for each range of pages, and how these become the ones of the whole table.
//!
//! What comes back is a table again, with the keys and what's needed for the aggregates. The same group can come once for each range, so somebody still has to put them together. That's far less work than
//! sending all rows if there are few groups. If there are many, the rows can come as they are, as groups with a single row each, and nobody else notices a difference.
//!
//! **Only what means exactly the same there** is made by the server. So these aren't: sums and groups of floats, because of their order, `NaN` and `-0`, and anything about a `numeric` that doesn't say how many digits it has.

use crate::{
    catalog::{RemoteColumn, Relation},
    conditions::Filter,
    kernels::Kind,
    scan::{Output, Plan},
    types::{Conversion, Reading, Sent, quoted},
};
use extension::Type;

/// What a query wants to know, with columns by their numbers among those that can be [read](crate::types::readable).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grouping {
    /// Without any, there's a single group, also if there are no rows.
    pub keys: Vec<usize>,
    pub aggregates: Vec<Aggregate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aggregate {
    /// All rows.
    CountAll,
    /// Those where the column isn't null.
    Count(usize),
    Sum(usize),
    Average(usize),
    /// Of booleans, these are whether all or any of them are true.
    Min(usize),
    Max(usize),
}

/// How an aggregate of the whole table comes out of the ones for each range, given their columns. These come after the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merge {
    /// The sum of all, or 0 if there are none.
    Count(usize),
    /// The sum of all that aren't null. Only then it's clear whether it fits in its type.
    Sum(usize),
    Min(usize),
    Max(usize),
    /// A sum divided by a count. Null if that's 0.
    Average { sum: usize, count: usize },
}

/// A table with groups.
pub struct Grouped {
    pub plan: Plan,
    /// For each aggregate.
    pub merges: Vec<Merge>,
}

/// What a column needs to have for an aggregate.
struct Of<'a> {
    name: &'a str,
    sql: String,
    reading: Reading,
    is_never_null: bool,
}

impl Grouped {
    /// `None` if the server can't do all of it, or if that wouldn't mean the same.
    pub fn new(relation: &Relation, readable: &[(usize, Reading)], grouping: &Grouping, filter: Filter) -> Option<Grouped> {
        let of = |number: usize| {
            let (place, reading) = &readable[number];
            let RemoteColumn { name, is_never_null, .. } = &relation.columns[*place];
            // The server can't compare JSON.
            let reading = if reading.from.0 == 114 { Reading { cast: "::text", from: (25, -1), ..reading.clone() } } else { reading.clone() };
            Of { name, sql: compared(name, &reading), reading, is_never_null: *is_never_null }
        };
        let mut outputs = vec![];
        for key in &grouping.keys {
            let Of { name, sql, reading, is_never_null } = of(*key);
            if !can_be_key(&reading) {
                return None;
            }
            outputs.push(Output { name: name.into(), row: sql.clone(), sql, reading, is_nullable: !is_never_null });
        }
        let has_keys = !grouping.keys.is_empty();
        // Some of them can need the same.
        let mut add = |output: Output| {
            outputs.iter().skip(grouping.keys.len()).position(|other| other.sql == output.sql).map(|place| place + grouping.keys.len()).unwrap_or_else(|| {
                outputs.push(output);
                outputs.len() - 1
            })
        };
        let mut merges = vec![];
        for aggregate in &grouping.aggregates {
            merges.push(match *aggregate {
                Aggregate::CountAll => Merge::Count(add(count_all())),
                Aggregate::Count(column) if of(column).is_never_null => Merge::Count(add(count_all())),
                Aggregate::Count(column) => Merge::Count(add(count(&of(column)))),
                Aggregate::Sum(column) => Merge::Sum(add(sum(&of(column), has_keys)?)),
                Aggregate::Average(column) => {
                    let of = of(column);
                    let sum = add(sum(&of, has_keys)?);
                    Merge::Average { sum, count: add(if of.is_never_null { count_all() } else { count(&of) }) }
                }
                Aggregate::Min(column) => Merge::Min(add(extreme(&of(column), true, has_keys)?)),
                Aggregate::Max(column) => Merge::Max(add(extreme(&of(column), false, has_keys)?)),
            });
        }
        let keys = grouping.keys.iter().map(|key| of(*key).sql).collect();
        Some(Grouped { plan: Plan::of_groups(relation, outputs, keys, filter), merges })
    }
}

/// A column as it has to be compared. Texts go by their bytes, whatever the server thinks about their order, or about which ones are the same.
fn compared(name: &str, reading: &Reading) -> String {
    let sql = quoted(name) + reading.cast;
    // Only these have a collation. Enums and `name` don't, or always the right one.
    let is_text = matches!(reading.from.0, 25 | 1043);
    if is_text { format!("{sql} COLLATE \"C\"") } else { sql }
}

/// Whether two values are the same for the server if they are for us, and the other way around.
fn can_be_key(reading: &Reading) -> bool {
    !reading.ty.is_float() && !matches!(reading.sent, Sent::Other(Conversion::List(_))) && !is_open(reading)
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
    Output { name: "count(*)".into(), sql: "count(*)".into(), row: "1::int8".into(), reading: BIGINT, is_nullable: false }
}

fn count(Of { name, sql, .. }: &Of) -> Output {
    Output { name: format!("count({name})"), sql: format!("count({sql})"), row: format!("({sql} IS NOT NULL)::int4::int8"), reading: BIGINT, is_nullable: false }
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
    Some(Output { name: format!("sum({name})"), sql: format!("sum({sql})"), row, reading: result, is_nullable: !(has_keys && *is_never_null) })
}

fn extreme(Of { name, sql, reading, is_never_null }: &Of, is_min: bool, has_keys: bool) -> Option<Output> {
    let function = match (&reading.sent, reading.from.0) {
        _ if reading.ty.is_float() || is_open(reading) => return None,
        // Texts, but no other bytes, and no enums, because these have an order of their own.
        (Sent::Value(Kind::Bytes), from) if !matches!(from, 25 | 1043) => return None,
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
    Some(Output { name: format!("{function}({name})"), sql: format!("{function}({sql})"), row, reading: result, is_nullable: !(has_keys && *is_never_null) })
}
