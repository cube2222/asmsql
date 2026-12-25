//! Results of queries.

use crate::{JoinedRows, Result, Type, kernels::Compiled, limit::QueryMemory, text::Texts};
use compiler::{ColumnType, ConstantText, Expr, OutputColumn, Text, civil};
use std::{any::Any, fmt, ops::Range, sync::Arc};

#[derive(Debug)]
pub struct QueryResult {
    pub names: Vec<String>,
    /// In the order of the table, unless the query sorts them. Groups can come in any order.
    pub rows: Rows,
    /// The kernels that had to be generated. If several queries run at once, it can include some of
    /// the others'.
    pub compiled: Compiled,
    /// The same goes for what joins did.
    pub joined: JoinedRows,
}

/// Rows as generated code writes them.
#[derive(Debug, Default)]
pub struct Rows {
    columns: Vec<OutputColumn>,
    /// The size of a row, in numbers.
    width: usize,
    /// Each of these has some whole rows. Not all of them have to be part of the result.
    parts: Vec<Vec<i64>>,
    /// Where the rows of the result are, in order.
    pieces: Vec<Piece>,
    /// The strings that don't fit into a row.
    _texts: Vec<Vec<u8>>,
    /// The same for those that are part of the query.
    _constants: Vec<ConstantText>,
}

/// Rows that are next to each other in a part.
#[derive(Clone, Debug)]
pub(crate) struct Piece {
    pub part: usize,
    pub numbers: Range<usize>,
}

impl Rows {
    /// All rows of the parts.
    pub(crate) fn new(columns: Vec<OutputColumn>, width: usize, parts: Vec<Vec<i64>>, texts: Vec<Vec<u8>>) -> Self {
        let pieces = parts.iter().enumerate().map(|(part, numbers)| Piece { part, numbers: 0..numbers.len() }).collect();
        Rows { columns, width, parts, pieces, _texts: texts, _constants: vec![] }
    }

    /// Some of these rows, by their position among them.
    pub(crate) fn slice(mut self, rows: Range<usize>) -> Self {
        let (wanted, mut end) = (rows.start.saturating_mul(self.width)..rows.end.saturating_mul(self.width), 0);
        for Piece { numbers, .. } in &mut self.pieces {
            let start = end;
            end += numbers.len();
            let [from, to] = [wanted.start, wanted.end].map(|at| numbers.start + at.clamp(start, end) - start);
            *numbers = from..to;
        }
        self.pieces.retain(|piece| !piece.numbers.is_empty());
        // Nobody needs the memory of the others.
        let mut parts = vec![vec![]; self.parts.len()];
        self.pieces.iter().for_each(|piece| if parts[piece.part].is_empty() { parts[piece.part] = std::mem::take(&mut self.parts[piece.part]) });
        Rows { parts, ..self }
    }

    /// Rows that have the same values in the last columns come after each other. For each of these, this skips some of them, and keeps
    /// at most this many of the others.
    pub(crate) fn first_of_each(mut self, columns: usize, offset: usize, most: Option<usize>) -> Self {
        let Rows { columns: all, width, parts, pieces, .. } = &self;
        let same = &all[all.len() - columns..];
        let is_same = |a: &[i64], b: &[i64]| same.iter().all(|OutputColumn { ty, value, present }| {
            let are_present = present.map_or([true; 2], |present| [a, b].map(|row| row[present] == 1));
            let text = |row: &[i64]| unsafe { (*row[*value..].as_ptr().cast::<Text>()).bytes() as *const [u8] };
            are_present == [false; 2] || are_present == [true; 2] && if *ty == Type::Text { unsafe { *text(a) == *text(b) } } else { a[*value] == b[*value] }
        });
        let (mut kept, mut before, mut count) = (vec![], None, 0);
        let wanted = offset..most.map_or(usize::MAX, |most| offset.saturating_add(most));
        for Piece { part, numbers } in pieces {
            for start in numbers.clone().step_by(*width) {
                let row = &parts[*part][start..start + width];
                count = if before.is_some_and(|before| is_same(before, row)) { count + 1 } else { 0 };
                before = Some(row);
                if wanted.contains(&count) {
                    kept.push(Piece { part: *part, numbers: start..start + width });
                }
            }
        }
        self.pieces = kept;
        self
    }

    /// The same rows in another order.
    pub(crate) fn in_order(self, pieces: Vec<Piece>) -> Self {
        Rows { pieces, ..self }
    }

    /// Keeps strings for as long as the rows, because these can have their addresses.
    pub(crate) fn with_constants(self, constants: Vec<ConstantText>) -> Self {
        Rows { _constants: constants, ..self }
    }

    /// Makes sure that the strings of the rows stay. They are among those of so many groups, whose memory is `texts`.
    pub(crate) fn keep_texts(self, groups: usize, texts: Vec<Vec<u8>>, memory: &QueryMemory) -> Result<Self> {
        let is_text = |column: &&OutputColumn| column.ty == Type::Text;
        // If that's most of them, it's better to take over the memory.
        if self.columns.iter().any(|column| is_text(&column)) && self.len() * 2 >= groups {
            return Ok(Rows { _texts: texts, ..self });
        }
        let Rows { columns, width, mut parts, pieces, _constants, .. } = self;
        let mut copies = Texts::new(memory);
        for Piece { part, numbers } in &pieces {
            let rows = &mut parts[*part][numbers.clone()];
            columns.iter().filter(is_text).try_for_each(|column| unsafe { copies.keep_all(rows, width, column.value) })?;
        }
        Ok(Rows { columns, width, parts, pieces, _texts: copies.into_chunks(), _constants })
    }

    /// Where the columns are in a row.
    pub(crate) fn columns(&self) -> &[OutputColumn] {
        &self.columns
    }

    pub(crate) fn width(&self) -> usize {
        self.width
    }

    /// Some rows after each other, in order.
    pub(crate) fn pieces(&self) -> impl Iterator<Item = &[i64]> {
        self.pieces.iter().map(|piece| &self.parts[piece.part][piece.numbers.clone()])
    }

    /// What the strings of the rows need.
    pub(crate) fn into_texts(self) -> Arc<dyn Any + Send + Sync> {
        Arc::new((self._texts, self._constants))
    }

    /// The value in the first row and column as a constant. `None` if it's null, or if there's no row.
    pub(crate) fn first_value(&self) -> Option<Expr> {
        let row = self.pieces().find(|piece| !piece.is_empty())?;
        let OutputColumn { ty, value, present } = self.columns[0];
        if present.is_some_and(|present| row[present] == 0) {
            return None;
        }
        Some(match ty {
            Type::Text => Expr::text(unsafe { (*row[value..].as_ptr().cast::<Text>()).bytes() }),
            // Constants with 32 bits have a sign.
            _ if ty.stored() == ColumnType::Int32 => Expr::constant(row[value] as i32 as i64, ty),
            _ => Expr::constant(row[value], ty),
        })
    }

    pub fn len(&self) -> usize {
        self.pieces.iter().map(|piece| piece.numbers.len() / self.width).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The values of each row, or `None` for null.
    pub fn iter(&self) -> impl Iterator<Item = impl Iterator<Item = Option<Value<'_>>>> {
        self.pieces.iter().flat_map(|piece| self.parts[piece.part][piece.numbers.clone()].chunks_exact(self.width)).map(|row| {
            let is_present = |column: &OutputColumn| column.present.is_none_or(|p| row[p] == 1);
            let value = |column: &OutputColumn| match column.ty {
                Type::Text => Value::Text(unsafe { (*row[column.value..].as_ptr().cast::<Text>()).bytes() }),
                ty => Value::new(row[column.value], ty),
            };
            self.columns.iter().map(move |column| is_present(column).then(|| value(column)))
        })
    }
}

/// A value of a result. Prints as in DuckDB, but decimals always have a digit before the point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value<'a> {
    Boolean(bool),
    Integer(i64),
    /// Days since 1970-01-01.
    Date(i64),
    /// Microseconds since then.
    Timestamp(i64),
    TimestampNs(i64),
    /// The number without its point, and how many digits come after it.
    Decimal(i64, u8),
    Float32(f32),
    Float64(f64),
    /// Doesn't have to be valid UTF-8.
    Text(&'a [u8]),
}

impl Value<'_> {
    /// From the number that is stored for it, see [`Type`]. Not for text.
    pub fn new(number: i64, ty: Type) -> Value<'static> {
        match ty {
            Type::Boolean => Value::Boolean(number == 1),
            Type::Int32 | Type::Int64 => Value::Integer(number),
            Type::Date => Value::Date(number),
            Type::Timestamp => Value::Timestamp(number),
            Type::TimestampNs => Value::TimestampNs(number),
            Type::Decimal { scale, .. } => Value::Decimal(number, scale),
            Type::Float32 => Value::Float32(f32::from_bits(number as u32)),
            Type::Float64 => Value::Float64(f64::from_bits(number as u64)),
            Type::Text => panic!("text has two numbers"),
        }
    }
}

impl fmt::Display for Value<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Value::Boolean(value) => value.fmt(f),
            Value::Integer(value) => value.fmt(f),
            Value::Date(days) => write_date(f, days),
            Value::Timestamp(micros) => write_timestamp(f, micros, 6),
            Value::TimestampNs(nanos) => write_timestamp(f, nanos, 9),
            Value::Decimal(value, 0) => value.fmt(f),
            Value::Decimal(value, scale) => {
                let (sign, one) = (if value < 0 { "-" } else { "" }, 10u64.pow(scale as u32));
                write!(f, "{sign}{}.{:0width$}", value.unsigned_abs() / one, value.unsigned_abs() % one, width = scale as usize)
            }
            Value::Float32(value) if value.is_nan() => write_nan(f, value.is_sign_negative()),
            Value::Float64(value) if value.is_nan() => write_nan(f, value.is_sign_negative()),
            Value::Float32(value) => write_float(f, &format!("{value:?}")),
            Value::Float64(value) => write_float(f, &format!("{value:?}")),
            Value::Text(text) => f.write_str(&String::from_utf8_lossy(text)),
        }
    }
}

fn write_nan(f: &mut fmt::Formatter, is_negative: bool) -> fmt::Result {
    f.write_str(if is_negative { "-nan" } else { "nan" })
}

/// Rust has as few digits in the exponent as possible, and DuckDB at least two and always a sign.
fn write_float(f: &mut fmt::Formatter, text: &str) -> fmt::Result {
    let Some((number, exponent)) = text.split_once('e') else { return f.write_str(text) };
    write!(f, "{number}e{:+03}", exponent.parse::<i32>().expect("it's a number"))
}

/// A number of units since 1970, each of which is a second divided by a power of ten.
fn write_timestamp(f: &mut fmt::Formatter, number: i64, digits: usize) -> fmt::Result {
    let units = 10i64.pow(digits as u32);
    let (seconds, rest) = (number.div_euclid(units), number.rem_euclid(units));
    write_date(f, seconds.div_euclid(86_400))?;
    let time = seconds.rem_euclid(86_400);
    write!(f, " {:02}:{:02}:{:02}", time / 3600, time / 60 % 60, time % 60)?;
    if rest > 0 { write!(f, ".{}", format!("{rest:0digits$}").trim_end_matches('0')) } else { Ok(()) }
}

fn write_date(f: &mut fmt::Formatter, days: i64) -> fmt::Result {
    let (year, month, day) = civil(days);
    // The year before 1 is 1 BC.
    let (year, era) = if year > 0 { (year, "") } else { (1 - year, " (BC)") };
    write!(f, "{year:04}-{month:02}-{day:02}{era}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, MemoryColumn, MemoryTable, Options};

    /// Queries need the strings of all groups for a while, but they can be far more than those of the result.
    #[test]
    fn other_strings_do_not_stay() {
        let text = |i: usize| Some(format!("a string with more than 12 bytes: {i}"));
        let mut engine = Engine::new(Options::default());
        let columns = [("k", 10), ("s", 50_000)].map(|(name, different)| (name.into(), MemoryColumn::text(&(0..50_000).map(|i| text(i % different)).collect::<Vec<_>>())));
        engine.add("t", MemoryTable::new(columns.into()));
        for sql in ["SELECT k, count(DISTINCT s) FROM t GROUP BY k", "SELECT s FROM t GROUP BY s ORDER BY s LIMIT 10", "SELECT DISTINCT k FROM t"] {
            let rows = engine.query(sql).unwrap().rows;
            assert_eq!(rows.len(), 10);
            let bytes: usize = rows._texts.iter().map(|chunk| chunk.capacity()).sum();
            assert!(bytes < 200_000, "{sql}: {bytes} bytes for 10 strings");
        }
    }

    #[test]
    fn values_are_printed_like_in_duckdb() {
        let dates = [(0, "1970-01-01"), (-1, "1969-12-31"), (11_016, "2000-02-29"), (15_901, "2013-07-15"), (-719_162, "0001-01-01"), (2_932_896, "9999-12-31")];
        for (days, text) in dates {
            assert_eq!(Value::Date(days).to_string(), text);
        }
        assert_eq!(Value::Date(-719_163).to_string(), "0001-12-31 (BC)");
        for (micros, text) in [
            (0, "1970-01-01 00:00:00"),
            (-1, "1969-12-31 23:59:59.999999"),
            (1_500_000, "1970-01-01 00:00:01.5"),
            (1_373_885_254_000_120, "2013-07-15 10:47:34.00012"),
            (-9_223_372_036_854_775_806, "290309-12-21 (BC) 19:59:05.224194"),
        ] {
            assert_eq!(Value::Timestamp(micros).to_string(), text);
        }
        for (nanos, text) in [
            (0, "1970-01-01 00:00:00"),
            (-1, "1969-12-31 23:59:59.999999999"),
            (1_500_000_000, "1970-01-01 00:00:01.5"),
            (1_709_287_212_123_456_010, "2024-03-01 10:00:12.12345601"),
            (i64::MIN, "1677-09-21 00:12:43.145224192"),
        ] {
            assert_eq!(Value::TimestampNs(nanos).to_string(), text);
        }
        for (value, scale, text) in [(1234, 2, "12.34"), (-5, 2, "-0.05"), (0, 3, "0.000"), (i64::MIN, 18, "-9.223372036854775808"), (7, 0, "7")] {
            assert_eq!(Value::Decimal(value, scale).to_string(), text);
        }
        assert_eq!(Value::Boolean(true).to_string(), "true");
        let floats = [
            (2.0, "2.0"),
            (1e15, "1000000000000000.0"),
            (1.5e17, "1.5e+17"),
            (1e100, "1e+100"),
            (0.0001, "0.0001"),
            (-1.25e-7, "-1.25e-07"),
            (-0.0, "-0.0"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
            (-f64::NAN, "-nan"),
        ];
        for (value, text) in floats {
            assert_eq!(Value::Float64(value).to_string(), text);
        }
        for (value, text) in [(0.1, "0.1"), (16777216.0, "16777216.0"), (1e20, "1e+20"), (-0.0, "-0.0"), (f32::NAN, "nan")] {
            assert_eq!(Value::Float32(value).to_string(), text);
        }
        assert_eq!(Value::Text("ä".as_bytes()).to_string(), "ä");
    }
}
