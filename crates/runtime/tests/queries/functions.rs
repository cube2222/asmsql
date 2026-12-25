//! Functions where random queries aren't enough, because single values matter.

use crate::{common::*, expressions::check_rows_and_batches};
use runtime::{Error, MemoryColumn, MemoryTable, Type, Value};
use std::collections::BTreeMap;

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

/// Strings in all kinds of forms, and what DuckDB makes of them.
#[test]
fn casting_text() {
    let texts = [
        "12", " 12 ", "+5", "-0", ".5", "5.", ".", "2.5", "-2.5", "3.5", "1e3", "1E-1", "15e-1", "1e", "1,000", "nan", "NaN", "-inf", "Infinity", "+inf", "infinit", "1e400", "-1e400", "1e-400", "1e39",
        "2147483648", "2147483647.4", "2147483647.5", "-2147483648.4", "9223372036854775807", "9223372036854775807.5", "-9223372036854775808", "00012", "--1", "- 1", "12 3", "1.2.3", "", " ", "\t7\n", "99999.995",
        "99999.994", "0.005", "-0.005", "0.0049999", "12abc", "true", "1.5e0", "12.e1", ".e1", "1e+2", "1e 2", "0.1e1", "1d", "123456789012345678901234567890", "0.00000000000000000000000000001", "5e-1", "t", "T",
        "f", "yes", "No", "y", "n", "on", "TRUE", "1", "0", "2", "tru", "1.0", "False", "16777217", "16777217.0000001", "0.1", "3.4028235e38", "3.4028236e38", "123456.789012345678",
        "1994-01-31", "1994-1-3", "1994-01-31 10:20:30", "1994-01-31T10:20:30", "1994-01-31 10:20", "1994-01-31 10", "1994-01-31 1:2:3", "1994-01-31 10:20:30.5", "1994-01-31 10:20:30.123456789",
        "1994-01-31 10:20:30Z", "0001-01-01", "1994-02-29", "1996-02-29", "19940131", "1994-01-31x", "1994-01", "1994-01-31 23:59:60", "9999-12-31 23:59:59.999999", "2300-01-01", "1994-001-31", "1994-13-01",
        "1994-01-31T10:20:30.000Z", "a longer string that isn't anything", "1994-01-31 25:00:00", "1994-01-31 10:20:3a",
    ];
    // Twice, and with nulls between them.
    let values: Vec<Option<&str>> = texts.iter().flat_map(|text| [Some(*text), None, Some(*text)]).collect();
    let columns = [("s", MemoryColumn::text(&values)), ("n", MemoryColumn::int64(&(0..values.len() as i64).collect::<Vec<_>>()))];
    let list: Vec<String> = values.iter().enumerate().map(|(n, text)| format!("({}, {n})", text.map_or("NULL".into(), |text| format!("'{}'", text.replace('\'', "''"))))).collect();
    for ty in ["INTEGER", "BIGINT", "DOUBLE", "FLOAT", "DECIMAL(7, 2)", "DECIMAL(18, 0)", "DECIMAL(18, 4)", "BOOLEAN", "DATE", "TIMESTAMP", "TIMESTAMP_NS"] {
        // Their text is the same as ours, apart from floats with 32 bits.
        let shown = if ty == "FLOAT" { "::FLOAT::DOUBLE" } else { "" };
        let theirs = duckdb(&format!("SELECT coalesce(TRY_CAST(s AS {ty}){shown}::VARCHAR, 'NULL') FROM (VALUES {}) t(s, n) ORDER BY n;\n", list.join(", ")));
        let ours = column(&columns, &format!("SELECT coalesce(TRY_CAST(s AS {ty}){shown}::VARCHAR, 'NULL') FROM t")).unwrap();
        // We don't have dates that are infinitely far away.
        let is_day = ty == "DATE" || ty.starts_with("TIMESTAMP");
        let theirs = theirs.lines().map(|theirs| if is_day && theirs.contains("inf") { "NULL" } else { theirs });
        for (n, (ours, theirs)) in ours.iter().zip(theirs).enumerate() {
            assert_eq!(ours, theirs, "{:?} as {ty}", values[n]);
            if let Some(text) = values[n] {
                let cast = column(&columns, &format!("SELECT CAST(s AS {ty}){shown}::VARCHAR FROM t WHERE n = {n}"));
                match cast {
                    Ok(cast) => assert_eq!(cast, [&ours[..]], "{text:?} as {ty}"),
                    Err(Error::Compiler(compiler::Error::NotConverted(error))) if ours == "NULL" => {
                        assert_eq!(error, if text.is_empty() { "an empty string".into() } else { format!("'{text}' to {ty}") });
                    }
                    Err(error) => panic!("{text:?} as {ty}: {error}"),
                }
            }
        }
    }
    let list = |sql: &str| column(&columns, sql).map(|values| values.join(";"));
    for (sql, expected) in [
        // Time zones change it to UTC, unlike in DuckDB, but not the date.
        ("SELECT TRY_CAST(s || '+02:00' AS TIMESTAMP) FROM t WHERE s = '1994-01-31 10:20:30' LIMIT 1", "1994-01-31 08:20:30"),
        ("SELECT CAST(s || ':00-05' AS DATE) || CAST('1994-01-31 23:00:00-05' AS TIMESTAMP) FROM t WHERE s = '1994-01-31 10:20' LIMIT 1", "1994-01-311994-02-01 04:00:00"),
        // Rows that don't matter never fail.
        ("SELECT sum(CAST(s AS INT)) FROM t WHERE s IN ('12', '00012')", "48"),
        ("SELECT sum(CASE WHEN s = '12' THEN CAST(s AS INT) ELSE 1 END) FROM t WHERE n < 9", "31"),
        ("SELECT count(*) FROM t WHERE CAST(s AS INT) = 12 AND n < 4", "3"),
        ("SELECT CAST(s AS BIGINT) + 1 FROM t WHERE n < 5 ORDER BY CAST(s AS BIGINT) DESC NULLS LAST LIMIT 1", "13"),
        ("SELECT CAST(max(s) AS BOOLEAN) FROM t WHERE s IN ('no', 'yes')", "true"),
        ("SELECT CAST(s AS DATE) FROM t WHERE s = '1996-02-29' GROUP BY s HAVING CAST(s AS DATE) > DATE '1996-01-01'", "1996-02-29"),
        ("SELECT s::INT FROM t LIMIT 5", "12;NULL;12;12;NULL"),
        ("SELECT CAST(s AS INT) IS NULL FROM t WHERE n IN (9, 10)", "false;true"),
        ("SELECT CAST('12' AS INT) + TRY_CAST('x' AS INT) FROM t LIMIT 1", "NULL"),
        // The text of a subquery isn't known while planning.
        ("SELECT CAST((SELECT max(s) FROM t WHERE s IN ('12', '00012')) AS INT) + CAST(s AS INT) FROM t WHERE n = 0", "24"),
        ("SELECT TRY_CAST((SELECT max(s) FROM t) AS INT) FROM t WHERE n = 0", "NULL"),
        ("SELECT count(*) FROM t WHERE TRY_CAST(s AS INT) = CAST((SELECT '1' || '2') AS INT)", "6"),
        ("SELECT CAST(v AS INT) + 1 FROM (VALUES ('41'), (NULL)) AS x (v)", "42;NULL"),
        // As a key, and in both tables of a join.
        ("SELECT TRY_CAST(s AS INT) AS k FROM t GROUP BY k HAVING count(*) > 5 AND k IS NOT NULL ORDER BY k", "0;1;2;12"),
        ("SELECT count(*) FROM t AS a, t AS b WHERE a.n = b.n AND TRY_CAST(a.s AS INT) = 12 AND TRY_CAST(b.s AS BIGINT) + a.n > 0", "6"),
        ("SELECT CAST(a.s AS INT) * CAST(b.s AS DECIMAL(4, 1)) FROM t AS a, t AS b WHERE a.n = b.n AND a.n = 21", "7.5"),
        // Sorted rows keep their errors, but only those of the result matter.
        ("SELECT CAST(s AS INT) FROM t WHERE n <> 1 ORDER BY n LIMIT 4", "12;12;12;NULL"),
        ("SELECT TRY_CAST(s || 1 AS INT) FROM t WHERE n < 27 ORDER BY n DESC LIMIT 7", "-3;NULL;-3;3;NULL;3;0"),
    ] {
        assert_eq!(list(sql).unwrap(), expected, "{sql}");
    }
    let wrong = |sql: &str| match list(sql) {
        Err(Error::Compiler(compiler::Error::NotConverted(error))) => error,
        result => panic!("{sql}: {result:?}"),
    };
    assert_eq!(wrong("SELECT CAST(s AS INT) FROM t WHERE s LIKE 'a longer%'"), "'a longer string that isn''t anything' to INTEGER".replace("''", "'"));
    // It names the right one, also if others don't matter.
    assert_eq!(wrong("SELECT CASE WHEN s <> '.' THEN CAST(s AS BIGINT) END FROM t WHERE s = '.' OR s = '1.2.3' OR s = ''"), "'1.2.3' to BIGINT");
    assert_eq!(wrong("SELECT count(*) FROM t WHERE CAST(s AS DATE) = DATE '1994-01-31' AND s LIKE '1994-02-%'"), "'1994-02-29' to DATE");
    assert_eq!(wrong("SELECT CAST(s AS INT), n FROM t WHERE n < 60 ORDER BY n DESC"), "'+inf' to INTEGER");
    assert_eq!(wrong("SELECT CAST(b.s AS DATE) FROM t AS a, t AS b WHERE a.n = b.n AND a.n = 0"), "'12' to DATE");
    assert_eq!(wrong("SELECT CAST((SELECT max(s) FROM t) AS INT) + n FROM t"), "'yes' to INTEGER");
    assert_eq!(wrong("SELECT CAST(max(s) AS INT) FROM t"), "'yes' to INTEGER");
    assert_eq!(wrong("SELECT CAST('x' AS INT) FROM t WHERE FALSE"), "'x' to INTEGER");
}

/// The text of an error has to stay until the rows are sorted, although the memory for a batch is used again and again.
#[test]
fn errors_of_sorted_rows() {
    let rows = 20_000;
    let texts: Vec<Option<String>> = (0..rows).map(|n| Some(format!("wrong {n}"))).collect();
    let columns = [("s", MemoryColumn::text(&texts)), ("n", MemoryColumn::int64(&(0..rows).collect::<Vec<_>>()))];
    for (sql, row) in [("n", 0), ("n DESC", rows - 1), ("n LIMIT 1", 0), ("n % 7919, n LIMIT 2", 0), ("abs(n - 5000), n LIMIT 3", 5000)] {
        match column(&columns, &format!("SELECT CAST(s AS INT) FROM t ORDER BY {sql}")) {
            // Without a limit, it can be the error of any row.
            Err(Error::Compiler(compiler::Error::NotConverted(error))) if sql.contains("LIMIT") => assert_eq!(error, format!("'wrong {row}' to INTEGER"), "{sql}"),
            Err(Error::Compiler(compiler::Error::NotConverted(error))) => {
                let number = error.strip_prefix("'wrong ").and_then(|error| error.strip_suffix("' to INTEGER")).and_then(|number| number.parse::<i64>().ok());
                assert!(number.is_some_and(|number| (0..rows).contains(&number)), "{sql}: {error}");
            }
            result => panic!("{sql}: {result:?}"),
        }
    }
}

const SPREADS: [&str; 4] = ["stddev", "stddev_pop", "variance", "var_pop"];

/// What these are for whole numbers, each of which stands for `unit`. The sums are exact.
fn exact_spreads(numbers: &[i64], unit: f64) -> [Option<f64>; 4] {
    let count = numbers.len() as i128;
    let distances = || numbers.iter().map(|number| *number as i128 - numbers[0] as i128);
    let squares = count * distances().map(|distance| distance * distance).sum::<i128>() - distances().sum::<i128>().pow(2);
    let variance = |least: i128, by: i128| (count >= least).then(|| squares as f64 / (count * by) as f64 * unit * unit);
    let [sample, all] = [variance(2, count - 1), variance(1, count)];
    [sample.map(f64::sqrt), all.map(f64::sqrt), sample, all]
}

fn check_spreads(context: &str, ours: &[Option<Value>], expected: [Option<f64>; 4], error: f64) {
    for ((ours, expected), name) in ours.iter().zip(expected).zip(SPREADS) {
        let ours = ours.as_ref().map(|value| if let Value::Float64(float) = value { *float } else { panic!("{value} is not a float") });
        let is_close = match (ours, expected) {
            // If all values are the same, the result is exactly 0.
            (Some(ours), Some(expected)) => (ours - expected).abs() <= error * expected,
            (ours, expected) => ours.is_none() && expected.is_none(),
        };
        assert!(is_close, "{context}: {name} is {ours:?} instead of {expected:?}");
    }
}

/// Values of all types that are close to 0 or far away from it, close together or not, and with nulls. In one group, a few, or many.
#[test]
fn spreads() {
    let mut random = Random(20);
    let decimal = |digits, scale| Type::Decimal { digits, scale };
    // Where the values are, how far apart, and what one of them stands for. Floats are whole numbers of 1024ths, which are exact.
    let kinds = [
        ("small", Type::Int32, 0, 100, 1.0), ("whole", Type::Int32, 0, i32::MAX as i64, 1.0), ("far", Type::Int64, 1_000_000_000_000, 1000, 1.0), ("wide", Type::Int64, 0, 1 << 40, 1.0), ("same", Type::Int64, 77, 0, 1.0),
        ("price", decimal(15, 2), 50_000, 49_999, 0.01), ("long", decimal(18, 6), 1 << 58, 1 << 30, 1e-6), ("float", Type::Float64, 0, 1 << 20, 1.0 / 1024.0), ("far_float", Type::Float64, 1 << 40, 1 << 12, 1.0 / 1024.0),
        ("same_float", Type::Float64, 12_345, 0, 1.0 / 1024.0), ("small_float", Type::Float32, 0, 1 << 20, 1.0 / 1024.0),
    ];
    for rows in [0, 1, 2, 9, 3000, 30_000] {
        for groups in [1, 5, 2000] {
            let keys: Vec<i64> = (0..rows).map(|_| random.below(groups) as i64).collect();
            let mut columns = vec![("k".to_string(), MemoryColumn::int64(&keys)), ("n".to_string(), MemoryColumn::int64(&(0..rows as i64).collect::<Vec<_>>()))];
            let mut all = vec![];
            for (name, ty, middle, distance, unit) in kinds {
                for has_nulls in [false, true] {
                    let mut value = || middle + (random.next() as i128 % (2 * distance as i128 + 1) - distance as i128) as i64;
                    let numbers: Vec<i64> = (0..rows).map(|_| value()).collect();
                    let numbers: Vec<Option<i64>> = numbers.into_iter().map(|number| (!has_nulls || random.below(4) > 0).then_some(number)).collect();
                    let bits = |number: i64| match ty {
                        Type::Float64 => (number as f64 * unit).to_bits() as i64,
                        Type::Float32 => ((number as f64 * unit) as f32).to_bits() as i32 as i64,
                        _ => number,
                    };
                    let name = format!("{name}{}", if has_nulls { "_n" } else { "" });
                    let values: Vec<Option<i64>> = numbers.iter().map(|number| number.map(bits)).collect();
                    columns.push((name.clone(), MemoryColumn::nullable(ty, &values)));
                    // The others have exact sums. Squares of floats all end with the same few bits here, so adding up many of them always rounds in the
                    // same direction.
                    all.push((name, numbers, unit, if ty.is_float() || distance > 1 << 32 { 1e-11 } else { 1e-14 }));
                }
            }
            for (engine_name, mut engine) in grouping_engines() {
                engine.add("t", MemoryTable::new(columns.clone()));
                for (name, numbers, unit, error) in &all {
                    for (distinct, filter) in [("", 1), ("DISTINCT ", 1), ("", 3)] {
                        let list = SPREADS.map(|function| format!("{function}({distinct}{name})")).join(", ");
                        let passes = |row: usize| row.is_multiple_of(filter);
                        let mut by_key: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
                        for (row, number) in numbers.iter().enumerate().filter(|(row, _)| passes(*row)) {
                            by_key.entry(keys[row]).or_default().extend(number);
                        }
                        let mut everything: Vec<i64> = by_key.values().flatten().copied().collect();
                        if !distinct.is_empty() {
                            for values in by_key.values_mut().chain([&mut everything]) {
                                values.sort();
                                values.dedup();
                            }
                        }
                        let context = format!("{engine_name}, {rows} rows, {groups} groups, {list}, every {filter}. row");
                        let total = engine.query(&format!("SELECT {list} FROM t WHERE n % {filter} = 0")).unwrap();
                        check_spreads(&context, &total.rows.iter().next().unwrap().collect::<Vec<_>>(), exact_spreads(&everything, *unit), *error);
                        let result = engine.query(&format!("SELECT k, {list}, count(*) FROM t WHERE n % {filter} = 0 GROUP BY k ORDER BY k")).unwrap();
                        assert_eq!(result.rows.iter().count(), by_key.len(), "{context}");
                        for (row, (key, values)) in result.rows.iter().zip(&by_key) {
                            let row: Vec<Option<Value>> = row.collect();
                            assert_eq!(row[0].as_ref().map(|key| key.to_string()), Some(key.to_string()), "{context}");
                            check_spreads(&format!("{context}, group {key}"), &row[1..5], exact_spreads(values, *unit), *error);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn unusual_spreads() {
    let floats = [f64::INFINITY, 1e200, f64::NAN, 3.0, 5.0];
    let columns = [("f", float_column(floats)), ("n", MemoryColumn::int64(&[1, 2, 3, 4, 5])), ("m", MemoryColumn::int64(&[1000000001, 1000000002, 1000000003, i64::MIN, i64::MAX]))];
    let row = |sql: &str| {
        let mut engine = engine();
        engine.add("t", MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
        let result = engine.query(sql).unwrap();
        result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join(";")
    };
    for (sql, expected) in [
        ("SELECT stddev(m), stddev(m::DOUBLE), var_pop(m) * 3 FROM t WHERE n < 4", "1.0 1.0 2.0"),
        ("SELECT stddev(f), stddev_pop(f) FROM t WHERE n = 1 OR n = 4", "nan nan"),
        ("SELECT stddev_pop(f), stddev(f) FROM t WHERE n = 1", "nan NULL"),
        ("SELECT var_pop(f) FROM t WHERE n > 2", "nan"),
        ("SELECT stddev(f), variance(f), var_samp(f), stddev_samp(f) FROM t WHERE n > 3", "1.4142135623730951 2.0 2.0 1.4142135623730951"),
        ("SELECT var_pop(m) > 8.5e37 AND var_pop(m) < 8.6e37 FROM t WHERE n > 3", "true"),
        ("SELECT n % 2 AS k, stddev(n), stddev_pop(n + 0.5) FROM t GROUP BY k ORDER BY k", "0 1.4142135623730951 1.0;1 2.0 1.632993161855452"),
        ("SELECT n FROM t GROUP BY n HAVING stddev(n) IS NULL AND stddev_pop(n) = 0 ORDER BY n LIMIT 1", "1"),
        ("SELECT stddev(n) FROM t WHERE n > 9", "NULL"),
        ("SELECT stddev(CASE WHEN n > 3 THEN n + 5000000000 END) FROM t WHERE n < 6", "0.7071067811865476"),
        ("SELECT stddev(c) FROM (SELECT count(*) AS c FROM t GROUP BY n % 2)", "0.7071067811865476"),
    ] {
        assert_eq!(row(sql), expected, "{sql}");
    }
}

/// The median of values of one type, as the engine prints it. Floats are given by their order.
fn simple_median(ty: Type, values: &[i64]) -> String {
    if values.is_empty() {
        return "NULL".into();
    }
    let mut values = values.to_vec();
    values.sort();
    let [lower, upper] = [values[(values.len() - 1) / 2], values[values.len() / 2]];
    let float = |float: f64| compiler::printed(float.to_bits() as i64, Type::Float64);
    match ty {
        Type::Decimal { scale, .. } => float((lower + upper) as f64 / 10f64.powi(scale as i32) / 2.0),
        Type::Date => compiler::printed((lower + upper) * 43_200_000_000, Type::Timestamp),
        Type::Timestamp => compiler::printed((lower + upper).div_euclid(2), ty),
        Type::Float64 => {
            let [lower, upper] = [lower, upper].map(|order| f64::from_bits(compiler::from_float_order(order, ty.stored()) as u64));
            float(if lower == upper { lower } else { lower / 2.0 + upper / 2.0 })
        }
        Type::Boolean => compiler::printed(lower, ty),
        _ => float((lower + upper) as f64 / 2.0),
    }
}

/// With one group, a few, many, and one that has most of the rows. The values repeat, or not, or are sorted already, and some are null.
#[test]
fn medians() {
    let mut random = Random(21);
    for (rows, groups) in [(0, 1), (1, 1), (2, 1), (9, 3), (3000, 1), (3000, 700), (40_000, 1), (40_000, 7), (40_000, 15_000)] {
        // Most rows have the first key.
        let is_skewed = groups == 7;
        let keys: Vec<Option<i64>> = (0..rows).map(|_| Some(if is_skewed && random.below(3) > 0 { 0 } else { random.below(groups) as i64 }).filter(|key| *key != 2)).collect();
        let texts: Vec<Option<String>> = keys.iter().map(|key| key.map(|key| format!("the key with number {key}"))).collect();
        let any = |random: &mut Random, most: usize| random.below(most) as i64 - most as i64 / 2;
        let kinds: [(&str, Type, Box<dyn Fn(usize, &mut Random) -> i64>); 9] = [
            ("small", Type::Int32, Box::new(move |_, random| any(random, 20))), ("large", Type::Int64, Box::new(move |_, random| any(random, 1 << 50))), ("sorted", Type::Int64, Box::new(|row, _| row as i64)),
            ("same", Type::Int64, Box::new(|_, _| 5)), ("price", Type::Decimal { digits: 15, scale: 2 }, Box::new(move |_, random| any(random, 100_000))), ("day", Type::Date, Box::new(move |_, random| any(random, 20_000))),
            ("moment", Type::Timestamp, Box::new(move |_, random| any(random, 1 << 52))), ("flag", Type::Boolean, Box::new(|_, random| random.below(3).min(1) as i64)),
            ("f", Type::Float64, Box::new(move |_, random| {
                let float = [any(random, 1000) as f64 / 8.0, random.next() as f64, f64::NAN, f64::INFINITY, -0.0, f64::NEG_INFINITY][random.below(100).saturating_sub(94).max(random.below(2))];
                compiler::float_order(float.to_bits() as i64, Type::Float64.stored())
            })),
        ];
        let mut columns = vec![("k".to_string(), MemoryColumn::nullable(Type::Int64, &keys)), ("t".to_string(), MemoryColumn::text(&texts))];
        let mut all = vec![];
        for (name, ty, value) in &kinds {
            for has_nulls in [false, true] {
                let numbers: Vec<Option<i64>> = (0..rows).map(|row| value(row, &mut random)).collect::<Vec<_>>().into_iter().map(|number| (!has_nulls || random.below(4) > 0).then_some(number)).collect();
                let bits = |number: i64| if *ty == Type::Float64 { compiler::from_float_order(number, ty.stored()) } else { number };
                let name = format!("{name}{}", if has_nulls { "_n" } else { "" });
                columns.push((name.clone(), MemoryColumn::nullable(*ty, &numbers.iter().map(|number| number.map(bits)).collect::<Vec<_>>())));
                all.push((name, *ty, numbers));
            }
        }
        for (engine_name, mut engine) in grouping_engines().into_iter().chain(sorting_engines()) {
            engine.add("t", MemoryTable::new(columns.clone()));
            for (name, ty, numbers) in &all {
                for distinct in ["", "DISTINCT "] {
                    let expected = |of: Option<Option<i64>>| {
                        let rows = keys.iter().zip(numbers).filter(|(key, _)| of.is_none_or(|of| of == **key));
                        let mut values: Vec<i64> = rows.filter_map(|(_, number)| *number).collect();
                        if !distinct.is_empty() {
                            values.sort();
                            values.dedup();
                        }
                        simple_median(*ty, &values)
                    };
                    let query = |sql: &str| {
                        let result = engine.query(sql).unwrap();
                        result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<String>>()).collect::<Vec<_>>()
                    };
                    let context = format!("{engine_name}, {rows} rows, {groups} groups, {distinct}{name}");
                    assert_eq!(query(&format!("SELECT median({distinct}{name}) FROM t")), [[expected(None)]], "{context}");
                    // With other aggregates, which can need rows without a value as well, and a key that is text.
                    let others = random.pick(&["", ", count(*)", ", count(DISTINCT small)", ", sum(small), median(large_n)", ", median(t)"]);
                    let key = random.pick(&["k", "k", "t"]);
                    let mut groups_of: BTreeMap<Option<i64>, usize> = BTreeMap::new();
                    keys.iter().for_each(|key| *groups_of.entry(*key).or_default() += 1);
                    let result = query(&format!("SELECT {key}, median({distinct}{name}) AS m{others} FROM t GROUP BY {key}"));
                    assert_eq!(result.len(), groups_of.len(), "{context}{others} by {key}");
                    // Each group takes a while to check.
                    for row in result.iter().filter(|_| groups < 100 || random.below(100) == 0) {
                        let of = row[0].rsplit(' ').next().unwrap().parse::<i64>().ok();
                        assert_eq!(row[1], expected(Some(of)), "{context}{others} by {key}, group {of:?}");
                        if *others == ", count(*)" {
                            assert_eq!(row[2], groups_of[&of].to_string(), "{context}");
                        }
                        if *others == ", median(t)" {
                            assert_eq!(row[2], if of.is_some() { format!("the key with number {}", of.unwrap()) } else { "NULL".into() }, "{context}");
                        }
                    }
                }
            }
        }
    }
}

/// So many rows that parts of them have to be split again, also if they are too wide to be moved. Some values come very often.
#[test]
fn medians_of_many_rows() {
    let mut random = Random(22);
    let rows = 300_001;
    let texts = ["a", "some text with its own address", "some text with its own address, and more"];
    // Most rows have the same key.
    let keys: Vec<usize> = (0..rows).map(|_| random.below(40).saturating_sub(37)).collect();
    let kinds: [(&str, Type, Vec<i64>); 4] = [
        ("few", Type::Int64, (0..rows).map(|_| random.below(9) as i64).collect()), ("many", Type::Int64, (0..rows).map(|_| random.next() as i64 >> 12).collect()),
        ("sorted", Type::Int64, (0..rows as i64).collect()), ("same", Type::Int64, vec![7; rows]),
    ];
    let mut columns = vec![("t".to_string(), MemoryColumn::text(&keys.iter().map(|key| Some(texts[*key])).collect::<Vec<_>>())), ("k".to_string(), MemoryColumn::int64(&keys.iter().map(|key| *key as i64).collect::<Vec<_>>()))];
    columns.extend(kinds.iter().map(|(name, ty, values)| (name.to_string(), MemoryColumn::typed(*ty, values))));
    for (engine_name, mut engine) in sorting_engines() {
        engine.add("t", MemoryTable::new(columns.clone()));
        let query = |sql: &str| {
            let result = engine.query(sql).unwrap();
            result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect::<Vec<String>>()).collect::<Vec<_>>()
        };
        for (name, ty, values) in &kinds {
            for distinct in ["", "DISTINCT "] {
                let expected = |key: Option<usize>| {
                    let mut values: Vec<i64> = keys.iter().zip(values).filter(|(other, _)| key.is_none_or(|key| key == **other)).map(|(_, value)| *value).collect();
                    if !distinct.is_empty() {
                        values.sort();
                        values.dedup();
                    }
                    simple_median(*ty, &values)
                };
                let context = format!("{engine_name}, {distinct}{name}");
                assert_eq!(query(&format!("SELECT median({distinct}{name}) FROM t")), [[expected(None)]], "{context}");
                for (key, shown) in [("t", texts), ("k", ["0", "1", "2"])] {
                    let expected: Vec<Vec<String>> = (0..3).map(|key| vec![shown[key].to_string(), expected(Some(key))]).collect();
                    assert_eq!(query(&format!("SELECT {key}, median({distinct}{name}) FROM t GROUP BY {key} ORDER BY {key}")), expected, "{context} by {key}");
                }
            }
        }
        // The value itself is text.
        assert_eq!(query("SELECT median(t), median(DISTINCT t) FROM t"), [[texts[0], texts[1]]], "{engine_name}");
        assert_eq!(query("SELECT k, median(t || few) FROM t GROUP BY k ORDER BY k").iter().map(|row| &row[1][..row[1].len() - 1]).collect::<Vec<_>>(), texts, "{engine_name}");
    }
}

#[test]
fn unusual_medians() {
    let words = ["b", "a", "a much longer string than others", "a much longer string", "é", ""].map(Some);
    let columns = [("s", MemoryColumn::text(&words)), ("n", MemoryColumn::int64(&[1, 2, 3, 4, i64::MAX, i64::MAX])), ("f", float_column([1e308, 1.5e308, 5e-324, 5e-324, 0.1, 0.1]))];
    let list = |sql: &str| column(&columns, sql).map(|values| values.join(";"));
    for (sql, expected) in [
        ("SELECT median(s) FROM t", "a much longer string"), ("SELECT median(s) FROM t WHERE n < 4", "a much longer string than others"), ("SELECT median(s || n) FROM t WHERE n < 3", "a2"),
        ("SELECT median(n) FROM t WHERE n > 4", "9.223372036854776e18"), ("SELECT median(DISTINCT n) FROM t WHERE n > 3", "4.611686018427388e18"), ("SELECT median(f) FROM t WHERE n < 3", "1.25e308"),
        ("SELECT median(f) FROM t WHERE n = 3 OR n = 4", "5e-324"), ("SELECT median(n) + 1 FROM t WHERE n < 4", "3.0"), ("SELECT median(n) FROM t WHERE n < 0", "NULL"), ("SELECT median(7) FROM t", "7.0"),
        ("SELECT n FROM t GROUP BY n HAVING median(length(s)) > 5 ORDER BY median(length(s)) LIMIT 1", "4"),
        ("SELECT median(c) FROM (SELECT count(*) AS c FROM t GROUP BY n)", "1.0"), ("SELECT median(m) FROM (SELECT median(n) AS m FROM t WHERE n < 5 GROUP BY n % 2)", "2.5"),
        ("SELECT median(a.n * b.n) FROM t AS a, t AS b WHERE a.n < 4 AND b.n < 4 AND a.n = b.n", "4.0"),
        ("SELECT stddev(n) || ' ' || median(n) || ' ' || median(DISTINCT n) || ' ' || avg(n) FROM t WHERE n < 4", "1.0 2.0 2.0 2.0"),
        ("SELECT median(CAST(s AS INT)) FROM t WHERE s = 'x'", "NULL"),
        // Subqueries that depend on the row around them group by its values.
        ("SELECT (SELECT median(b.n) FROM t AS b WHERE b.n <= a.n) FROM t AS a WHERE a.n < 5 ORDER BY a.n", "1.0;1.5;2.0;2.5"),
        ("SELECT (SELECT stddev(b.n) FROM t AS b WHERE b.n = a.n) FROM t AS a WHERE a.n > 3 ORDER BY a.n", "NULL;0.0;0.0"),
        ("SELECT a.n FROM t AS a WHERE a.n < 5 AND a.n > (SELECT median(b.n) + 1 FROM t AS b WHERE b.n < 5) ORDER BY a.n", "4"),
    ] {
        assert_eq!(list(sql).unwrap(), expected.replace("e18", "e+18").replace("e308", "e+308"), "{sql}");
    }
    assert!(matches!(list("SELECT median(CAST(s AS INT)) FROM t"), Err(Error::Compiler(compiler::Error::NotConverted(_)))));
}
