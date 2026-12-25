//! Functions where random queries aren't enough, because single values matter.

use crate::{common::*, expressions::check_rows_and_batches};
use runtime::{Error, MemoryColumn, MemoryTable, Type};

fn float_column(values: impl IntoIterator<Item = f64>) -> MemoryColumn {
    MemoryColumn::typed(Type::Float64, &values.into_iter().map(|float| float.to_bits() as i64).collect::<Vec<_>>())
}

/// The only column of a query's result, or the error.
fn column(columns: &[(&str, MemoryColumn)], sql: &str) -> Result<Vec<String>, Error> {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
    let result = engine.query(sql)?;
    Ok(result.rows.iter().map(|mut row| row.next().unwrap().map_or("NULL".into(), |value| value.to_string())).collect())
}

/// Floats around the middle between two numbers with fewer digits, where one bit decides.
#[test]
fn rounding_floats() {
    let mut random = Random(10);
    for places in [-7, -2, -1, 0, 1, 2, 3, 5, 12] {
        let mut value = || {
            let most = *random.pick(&[10, 1000, 1_000_000]);
            let whole = random.below(most) as f64 + 0.5;
            let one = 10f64.powi(places);
            let middle = if places < 0 { whole * 10f64.powi(-places) } else { whole / one };
            let moved = f64::from_bits(middle.to_bits() + random.below(7) as u64 - 3);
            if random.below(2) == 0 { moved } else { -moved }
        };
        let values: Vec<f64> = (0..2000).map(|_| value()).collect();
        let rows: Vec<String> = values.iter().map(|value| format!("({value:?}::DOUBLE)")).collect();
        let theirs = duckdb(&format!("SELECT round(x, {places}), round(x::FLOAT, {places}) FROM (VALUES {}) t(x);\n", rows.join(", ")));
        let theirs: Vec<Vec<f64>> = theirs.lines().map(|line| line.split(',').map(|float| float.parse().unwrap()).collect()).collect();
        let narrow = |values: &mut dyn Iterator<Item = f64>| MemoryColumn::typed(Type::Float32, &values.map(|value| (value as f32).to_bits() as i32 as i64).collect::<Vec<_>>());
        let columns = [
            ("x", float_column(values.iter().copied())), ("expected", float_column(theirs.iter().map(|row| row[0]))),
            ("f", narrow(&mut values.iter().copied())), ("expected_f", narrow(&mut theirs.iter().map(|row| row[1]))),
        ];
        check_rows_and_batches(&columns, &format!("round(x, {places}) = expected"));
        check_rows_and_batches(&columns, &format!("round(f, {places}) = expected_f"));
    }
}

/// These don't calculate anything, so unlike in DuckDB, the smallest number is no problem.
#[test]
fn comparing_sizes() {
    let numbers = [i64::MIN, i64::MIN + 1, -6, -5, -4, -1, 0, 1, 4, 5, 6, i64::MAX];
    for ty in [Type::Int64, Type::Int32] {
        let numbers = numbers.map(|number| number.clamp(ty.stored().min(), ty.stored().max()));
        let columns = [("n", MemoryColumn::typed(ty, &numbers))];
        for limit in [-1, 0, 1, 5, i64::MAX as i128, i64::MAX as i128 + 1, 1 << 31] {
            let compare: [(&str, fn(i128, i128) -> bool); 6] = [("=", |a, b| a == b), ("<>", |a, b| a != b), ("<", |a, b| a < b), ("<=", |a, b| a <= b), (">", |a, b| a > b), (">=", |a, b| a >= b)];
            for (op, holds) in compare {
                let expected: Vec<String> = numbers.iter().filter(|number| holds((**number as i128).abs(), limit)).map(|number| number.to_string()).collect();
                assert_eq!(column(&columns, &format!("SELECT n FROM t WHERE abs(n) {op} {limit}")).unwrap(), expected, "{op} {limit}");
            }
        }
        assert!(matches!(column(&columns, "SELECT abs(n) FROM t"), Err(Error::Compiler(compiler::Error::OutOfRange))));
        assert!(matches!(column(&columns, "SELECT sum(abs(n)) FROM t"), Err(Error::Compiler(compiler::Error::OutOfRange))));
        assert_eq!(column(&columns, "SELECT abs(n) FROM t WHERE n > -5 AND n < 1").unwrap(), ["4", "1", "0"]);
    }
}

/// Constants are calculated while planning.
#[test]
fn rounding_constants() {
    let columns = [("n", MemoryColumn::int64(&[1]))];
    for (sql, expected) in [
        ("round(2.675e0, 2)", "2.67"), ("round(-2.5e0)", "-3.0"), ("round(2.345, 2)", "2.35"), ("round(-2.345, 2)", "-2.35"), ("round(99.95, 1)", "100.0"), ("round(0.5)", "1"),
        ("round(1234.5, -2)", "1200"), ("round(1250, -2)", "1300"), ("round(15, -1)", "20"), ("round(-15, -1)", "-20"), ("round(15, 3)", "15"), ("round(5, -5)", "0"), ("round(99999, -5)", "100000"),
        ("round(49.9, -2)", "0"), ("round(50.0, -2)", "100"), ("round(9223372036854775807, -20)", "0"), ("floor(-2.5)", "-3"), ("ceil(-2.5)", "-2"), ("ceiling(2.01)", "3"), ("floor(7)", "7"),
        ("floor(-0.5e0)", "-1.0"), ("ceil(-0.5e0)", "-0.0"), ("abs(-2.50)", "2.50"), ("abs(-7)", "7"), ("abs(-0.0e0)", "0.0"), ("abs(CAST('-inf' AS FLOAT))", "inf"),
    ] {
        assert_eq!(column(&columns, &format!("SELECT {sql} FROM t")).unwrap(), [expected], "{sql}");
    }
    for sql in ["abs(-9223372036854775807 - 1)", "round(2147483647, -1)", "round(9223372036854775807, -1)"] {
        assert!(matches!(column(&columns, &format!("SELECT {sql} FROM t")), Err(Error::Compiler(compiler::Error::OutOfRange))), "{sql}");
    }
}
