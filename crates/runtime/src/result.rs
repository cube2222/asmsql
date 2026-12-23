//! Results of queries.

use crate::{Type, kernels::Compiled};
use compiler::OutputColumn;
use std::fmt;

#[derive(Debug)]
pub struct QueryResult {
    pub names: Vec<String>,
    /// In any order, unless the query says how to sort them.
    pub rows: Rows,
    /// The kernels that had to be generated. If several queries run at once, it can include some of
    /// the others'.
    pub compiled: Compiled,
}

/// Rows as generated code writes them.
#[derive(Debug, Default)]
pub struct Rows {
    columns: Vec<OutputColumn>,
    /// The size of a row, in numbers.
    width: usize,
    /// Each of these has some whole rows.
    parts: Vec<Vec<i64>>,
}

impl Rows {
    pub(crate) fn new(columns: Vec<OutputColumn>, width: usize, parts: Vec<Vec<i64>>) -> Self {
        Rows { columns, width, parts }
    }

    pub fn len(&self) -> usize {
        self.parts.iter().map(|part| part.len() / self.width).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The values of each row, or `None` for null.
    pub fn iter(&self) -> impl Iterator<Item = impl Iterator<Item = Option<Value>>> {
        self.parts.iter().flat_map(|part| part.chunks_exact(self.width)).map(|row| {
            let is_present = |column: &OutputColumn| column.present.is_none_or(|p| row[p] == 1);
            self.columns.iter().map(move |column| is_present(column).then(|| Value::new(row[column.value], column.ty)))
        })
    }
}

/// A value of a result. Prints as in DuckDB, but decimals always have a digit before the point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Boolean(bool),
    Integer(i64),
    /// Days since 1970-01-01.
    Date(i64),
    /// The number without its point, and how many digits come after it.
    Decimal(i64, u8),
    Float(f64),
}

impl Value {
    /// From the number that is stored for it, see [`Type`].
    pub fn new(number: i64, ty: Type) -> Value {
        match ty {
            Type::Boolean => Value::Boolean(number == 1),
            Type::Int32 | Type::Int64 => Value::Integer(number),
            Type::Date => Value::Date(number),
            Type::Decimal { scale, .. } => Value::Decimal(number, scale),
            Type::Float => Value::Float(f64::from_bits(number as u64)),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Value::Boolean(value) => value.fmt(f),
            Value::Integer(value) => value.fmt(f),
            Value::Date(days) => {
                let (year, month, day) = date(days);
                write!(f, "{year:04}-{month:02}-{day:02}")
            }
            Value::Decimal(value, 0) => value.fmt(f),
            Value::Decimal(value, scale) => {
                let (sign, one) = (if value < 0 { "-" } else { "" }, 10u64.pow(scale as u32));
                write!(f, "{sign}{}.{:0width$}", value.unsigned_abs() / one, value.unsigned_abs() % one, width = scale as usize)
            }
            Value::Float(value) if value.is_nan() => f.write_str(if value.is_sign_negative() { "-nan" } else { "nan" }),
            Value::Float(value) => {
                // Rust has as few digits in the exponent as possible, and DuckDB at least two and always a sign.
                let text = format!("{value:?}");
                let Some((number, exponent)) = text.split_once('e') else { return f.write_str(&text) };
                write!(f, "{number}e{:+03}", exponent.parse::<i32>().expect("it's a number"))
            }
        }
    }
}

/// Year, month and day of a number of days since 1970-01-01.
fn date(days: i64) -> (i64, i64, i64) {
    // Years start in March here, so that the day that only some years have is the last one. All blocks
    // of 400 years have the same number of days.
    const BLOCK: i64 = 146_097;
    let days = days + 719_468;
    let (block, day) = (days.div_euclid(BLOCK), days.rem_euclid(BLOCK));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    (block * 400 + year + (month <= 2) as i64, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_printed_like_in_duckdb() {
        let dates = [(0, "1970-01-01"), (-1, "1969-12-31"), (11_016, "2000-02-29"), (15_901, "2013-07-15"), (-719_162, "0001-01-01"), (2_932_896, "9999-12-31")];
        for (days, text) in dates {
            assert_eq!(Value::Date(days).to_string(), text);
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
            assert_eq!(Value::Float(value).to_string(), text);
        }
    }
}
