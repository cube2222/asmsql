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

/// Each character has its own entry in a table. DuckDB's table is from an older version of Unicode.
#[test]
fn case_of_all_characters() {
    let new = |char: char| {
        let number = char as u32;
        [0x19b, 0x264, 0x277, 0x27c, 0xab4b, 0xab4c, 0xab6c, 0xab6d].contains(&number) || [0x1c89..0x1c8b, 0xa7cb..0xa7e3, 0x10d50..0x10d86, 0x16ea0..0x16ed4, 0x1df40..0x1df80].iter().any(|new| new.contains(&number))
    };
    let characters: Vec<char> = ('\u{1}'..='\u{1ffff}').filter(|char| !new(*char)).collect();
    // Hexadecimal, so that DuckDB doesn't quote any of them.
    let numbers: Vec<i64> = characters.iter().map(|char| *char as i64).collect();
    let sql = "SELECT hex(upper(chr(i))), hex(lower(chr(i))) FROM (SELECT unnest(range(1, 131072))::INT AS i) WHERE i NOT BETWEEN 55296 AND 57343 ORDER BY i;\n";
    let hex = |text: &str| text.bytes().map(|byte| format!("{byte:02X}")).collect::<String>();
    let theirs = duckdb(sql);
    let theirs: Vec<(&str, &str)> = theirs.lines().map(|line| line.split_once(',').unwrap()).collect();
    let all = ('\u{1}'..='\u{1ffff}').zip(theirs).filter(|(char, _)| !new(*char)).map(|(_, both)| both);
    let texts: Vec<Option<String>> = characters.iter().map(|char| Some(char.to_string())).collect();
    let columns = [("c", MemoryColumn::text(&texts)), ("n", MemoryColumn::int64(&numbers))];
    let [upper, lower] = ["upper", "lower"].map(|function| column(&columns, &format!("SELECT {function}(c) FROM t")).unwrap());
    for ((char, (their_upper, their_lower)), (upper, lower)) in characters.iter().zip(all).zip(upper.iter().zip(&lower)) {
        assert_eq!((&hex(upper)[..], &hex(lower)[..]), (their_upper, their_lower), "{char:?}, {:x}", *char as u32);
    }
    // Together with others, and constants.
    assert_eq!(column(&columns, "SELECT upper('straße ' || c || lower(' ÄÖ')) FROM t WHERE n = 228").unwrap(), ["STRAẞE Ä ÄÖ"]);
}

/// Where text is put together: before filters that need it, only for rows that need it, and from groups.
#[test]
fn joined_text() {
    let numbers = [1, 2, i64::MAX, 4];
    let columns = [("n", MemoryColumn::int64(&numbers)), ("s", MemoryColumn::text(&[Some("a"), None, Some("a string with its own address"), Some("ß")]))];
    let list = |sql: &str| column(&columns, sql).map(|values| values.join(";"));
    for (sql, expected) in [
        ("SELECT s || '-' || n FROM t", "a-1;NULL;a string with its own address-9223372036854775807;ß-4"),
        ("SELECT concat(s, '-', n, NULL) FROM t", "a-1;-2;a string with its own address-9223372036854775807;ß-4"),
        ("SELECT upper(s || n) FROM t WHERE n < 5", "A1;NULL;ẞ4"),
        ("SELECT 'x' || 1.50 || true || DATE '2020-02-03' FROM t WHERE n = 1", "x1.50true2020-02-03"),
        // Only the third row can't be calculated.
        ("SELECT CASE WHEN n < 5 THEN 'n' || (n * 2) ELSE 'large' END FROM t", "n2;n4;large;n8"),
        ("SELECT 'n' || (n * 2) FROM t WHERE n < 5", "n2;n4;n8"),
        ("SELECT n FROM t WHERE n < 5 AND ('n' || (n * 2)) LIKE '%4'", "2"),
        ("SELECT 'n' || (n * 2) FROM t LIMIT 2", "n2;n4"),
        // Groups as a table, which may need none of their columns.
        ("SELECT 'sum ' || count(*) || '/' || max(n) FROM t", "sum 4/9223372036854775807"),
        ("SELECT 'n' || (n % 2) AS k FROM t GROUP BY n % 2 HAVING ('h' || count(*)) = 'h2' ORDER BY k DESC", "n1;n0"),
        ("SELECT DISTINCT 'the same' FROM t GROUP BY n HAVING ('h' || n) <> 'h1'", "the same"),
        ("SELECT count(DISTINCT 'n' || (n // 2)) FROM t", "4"),
        ("SELECT 'n' || sum(n) FROM t WHERE n < 0", "NULL"),
    ] {
        assert_eq!(list(sql).unwrap(), expected, "{sql}");
    }
    for sql in ["SELECT 'n' || (n * 2) FROM t", "SELECT count(*) FROM t WHERE ('n' || (n * 2)) = 'n2'", "SELECT 'n' || (max(n) + 1) FROM t", "SELECT 'n' || (n * 2) FROM t ORDER BY n LIMIT 1"] {
        assert!(matches!(list(sql), Err(Error::Compiler(compiler::Error::OutOfRange))), "{sql}");
    }
}
