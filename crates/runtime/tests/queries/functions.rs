//! Functions where random queries aren't enough, because single values matter.

use crate::{common::*, expressions::check_rows_and_batches};
use runtime::{Error, MemoryColumn, MemoryTable, Options, Type, Value};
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

/// Memory for new text counts towards the limit of a query. A few bytes of a table are enough to ask for a lot more than there is.
#[test]
fn too_much_new_text() {
    const ROWS: i32 = 5000;
    let mut engine = make_engine(Options { threads: 3, query_memory: 100 << 20, ..Default::default() });
    let numbers = |of: fn(i32) -> i32| MemoryColumn::typed(Type::Int32, &(0..ROWS).map(|row| of(row) as i64).collect::<Vec<_>>());
    let text = MemoryColumn::text(&(0..ROWS).map(|row| Some(format!("{}", row % 10))).collect::<Vec<_>>());
    engine.add("t", MemoryTable::new(vec![("few".into(), numbers(|row| row % 100)), ("many".into(), numbers(|row| 500_000_000 - row)), ("s".into(), text)]));
    let queries = [
        "SELECT max(length(repeat('ab', {}))) FROM t",
        "SELECT max(length(repeat(s, {}) || 'x')) FROM t",
        "SELECT sum(length(replace(repeat(s, {}), '1', 'one'))) FROM t",
        "SELECT count(*) FROM t WHERE repeat(s, {}) LIKE '%77%'",
        "SELECT few, max(repeat(s, {})) FROM t GROUP BY few",
        "SELECT count(*) FROM t JOIN t AS other ON repeat(t.s, t.{}) = other.s",
    ];
    // The text itself fits, but not a list that has it many times.
    let texts = ["repeat('ab', least({}, 1900 + few))"; 40].join(", ");
    let of_lists = [format!("SELECT count(DISTINCT ARRAY[{texts}]) FROM t"), format!("SELECT max(length(array_to_string(ARRAY[{texts}], '-'))) FROM t")];
    for query in queries.map(String::from).iter().chain(&of_lists) {
        engine.query(&query.replace("{}", "few")).unwrap_or_else(|error| panic!("{query}: {error}"));
        let result = engine.query(&query.replace("{}", "many"));
        assert!(matches!(result, Err(Error::QueryMemory(_))), "{query}: {:?}", result.err());
        // Nothing is left of that for others.
        engine.query(&query.replace("{}", "few")).unwrap_or_else(|error| panic!("{query}, again: {error}"));
    }
}

/// `IS DISTINCT FROM` and `IS NOT DISTINCT FROM`, where null is the same as null. Apart from that, they mean the same as `<>` and `=`, and they are
/// never null.
#[test]
fn null_is_the_same_as_null() {
    let long = "a text with more than 12 bytes";
    let values = [
        // The type, a value, the same one in another way, and a different one.
        ("INTEGER", "1", "1", "2"), ("BIGINT", "5000000000", "5000000000", "5000000001"), ("DECIMAL(5, 2)", "1.50", "1.5", "1.51"),
        ("DOUBLE", "'NaN'", "'NaN'", "'infinity'"), ("DOUBLE", "'-0'", "0", "1e-300"), ("REAL", "0.5", "0.5", "'NaN'"),
        ("BOOLEAN", "true", "true", "false"), ("DATE", "'2024-02-29'", "'2024-02-29'", "'2024-03-01'"), ("TIMESTAMP", "'2024-02-29 01:02'", "'2024-02-29 01:02:00'", "'2024-02-29'"),
        ("VARCHAR", "''", "''", "'a'"), ("VARCHAR", &format!("'{long}'"), &format!("'{long}'"), &format!("'{long}!'")), ("JSON", "'[1]'", "'[1]'", "'[2]'"),
    ];
    let engine = engine();
    let run = |sql: &str| -> Vec<String> {
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.rows.iter().flat_map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>()).collect()
    };
    for (ty, value, same, other) in values {
        let cast = |value: &str| if value == "NULL" { value.to_string() } else { format!("CAST({value} AS {ty})") };
        for (a, b, are_same) in [(value, same, true), (value, other, false), (value, "NULL", false), ("NULL", "NULL", true)] {
            for (a, b) in [(cast(a), cast(b)), (cast(b), cast(a))] {
                let expected = [are_same, !are_same, !are_same, are_same].map(|value| value.to_string());
                let conditions = |a: &str, b: &str| format!("{a} IS NOT DISTINCT FROM {b}, {a} IS DISTINCT FROM {b}, NOT {a} IS NOT DISTINCT FROM {b}, NOT {a} IS DISTINCT FROM {b}");
                assert_eq!(run(&format!("SELECT {}", conditions(&a, &b))), expected, "{a} and {b}");
                let typed = |value: &str| if value == "NULL" { format!("CAST(NULL AS {ty})") } else { value.to_string() };
                let rows = format!("(VALUES ({0}, {1}), ({1}, {0})) AS t(a, b)", typed(&a), typed(&b));
                for conditions in [conditions("a", "b"), conditions("a", &b), conditions(&a, "b")] {
                    assert_eq!(run(&format!("SELECT {conditions} FROM {rows} LIMIT 1")), expected, "{conditions} of {a} and {b}");
                }
                let count = |condition: &str| run(&format!("SELECT count(*) FROM {rows} WHERE {condition}"));
                let two_if = |condition: bool| [if condition { "2" } else { "0" }];
                assert_eq!(count("a IS NOT DISTINCT FROM b"), two_if(are_same), "{a} and {b}");
                assert_eq!(count("a IS DISTINCT FROM b"), two_if(!are_same), "{a} and {b}");
                assert_eq!(count("CASE WHEN a IS DISTINCT FROM b THEN 1 ELSE 2 END = 1"), two_if(!are_same), "{a} and {b}");
                // As the key of a join, with a row for null.
                let other = format!("(VALUES ({0}), ({0})) AS u(c)", typed(&b));
                let pairs = run(&format!("SELECT count(*), count(c) FROM {rows} LEFT JOIN {other} ON a IS NOT DISTINCT FROM c AND a IS NOT DISTINCT FROM b"));
                let matches = if are_same { 4 } else { 2 };
                assert_eq!(pairs, [matches.to_string(), if are_same && b != "NULL" { "4".into() } else { "0".into() }], "{a} and {b}");
            }
        }
    }
    // Different types, and constants that the column's type can't have.
    let t = "(VALUES (1, 1.00, 5000000000), (NULL, NULL, NULL), (2, 2.50, NULL)) AS t(i, m, l)";
    for (condition, expected) in [
        ("i IS NOT DISTINCT FROM m", "true;true;false"), ("m IS DISTINCT FROM i", "false;false;true"), ("i IS NOT DISTINCT FROM l", "false;true;false"),
        ("i IS NOT DISTINCT FROM 5000000000", "false;false;false"), ("i IS DISTINCT FROM 99999999999999999999", "true;true;true"), ("i IS NOT DISTINCT FROM 1.5", "false;false;false"),
        ("i IS NOT DISTINCT FROM CAST(1 AS DOUBLE)", "true;false;false"), ("i IS DISTINCT FROM NULL", "true;false;true"), ("NULL IS NOT DISTINCT FROM l", "false;true;true"),
        ("abs(i) IS NOT DISTINCT FROM 2", "false;false;true"), ("(i > 1) IS NOT DISTINCT FROM (m > 2)", "true;true;true"), ("(i IS NOT DISTINCT FROM 1) IS NOT DISTINCT FROM true", "true;false;false"),
        ("i IS NOT DISTINCT FROM 1 OR i IS NOT DISTINCT FROM NULL", "true;true;false"), ("(i IS DISTINCT FROM 1) IS NULL", "false;false;false"),
        // Adding 1 isn't necessary for that, so it can't fail.
        ("i + 2147483646 IS NOT DISTINCT FROM 2147483647", "true;false;false"),
    ] {
        assert_eq!(run(&format!("SELECT {condition} FROM {t}")).join(";"), expected, "{condition}");
        let count = expected.split(';').filter(|value| *value == "true").count().to_string();
        assert_eq!(run(&format!("SELECT count(*) FROM {t} WHERE {condition}")), [count], "{condition}");
    }
    // Nothing in JSON is null as well, if it's compared with something else.
    let n = r#"(SELECT CAST('{"x": 7, "z": null, "s": "7"}' AS JSON) AS n) AS t"#;
    for (condition, expected) in [
        ("n->'x' IS NOT DISTINCT FROM 7", "true"), ("n->'z' IS NOT DISTINCT FROM 7", "false"), ("n->'z' IS DISTINCT FROM 7", "true"), ("n->'no' IS NOT DISTINCT FROM NULL", "true"),
        ("n->'z' IS NOT DISTINCT FROM CAST(NULLIF(1, 1) AS INTEGER)", "true"), ("n->'no' IS NOT DISTINCT FROM NULLIF(1, 1)", "true"), ("n->'s' IS NOT DISTINCT FROM '\"7\"'", "true"),
        ("n->>'s' IS NOT DISTINCT FROM '7'", "true"), ("n->>'no' IS DISTINCT FROM '7'", "true"), ("n->'x' IS NOT DISTINCT FROM n->'x'", "true"), ("n->'x' IS NOT DISTINCT FROM n->'no'", "false"),
    ] {
        assert_eq!(run(&format!("SELECT {condition} FROM {n}")), [expected], "{condition}");
    }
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
        ("round(49.9, -2)", "0"), ("round(50.0, -2)", "100"), ("round(9223372036854775807, -20)", "0"), ("floor(-2.5)", "-3"), ("ceil(-2.5)", "-2"), ("ceiling(2.01)", "3"), ("floor(7)", "7.0"), ("ceil(-7)", "-7.0"), ("floor(9007199254740993)", "9007199254740992.0"),
        ("trunc(7)", "7"), ("trunc(9007199254740993)", "9007199254740993"), ("trunc(7.89)", "7"), ("trunc(-7.89)", "-7"), ("trunc(7.89e0)", "7.0"), ("trunc(-0.5e0)", "-0.0"), ("trunc(7.89, 1)", "7.8"), ("trunc(-7.89, 1)", "-7.8"),
        ("trunc(1.239e0, 2)", "1.23"), ("trunc(-1.239e0, 2)", "-1.23"), ("trunc(0.29e0, 2)", "0.28"), ("trunc(1234.5e0, -2)", "1200.0"), ("trunc(1e300, 2)", "1e+300"), ("trunc('nan'::DOUBLE, 1)", "nan"),
        ("trunc(7.89, 5)", "7.89"), ("trunc(1299, -2)", "1200"), ("trunc(-1299.5, -2)", "-1200"), ("trunc(7, -5)", "0"), ("trunc(NULL::INTEGER, -20)", "NULL"),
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

/// A result can have the address of a constant. After sorting, a part of it is calculated from the packed rows, by code that has constants of its own. See the
/// allocator in `main.rs`, which overwrites them once they are gone.
#[test]
fn constants_outlive_their_query() {
    let numbers = MemoryColumn::int64(&(0..100).collect::<Vec<_>>());
    let columns = [("n", numbers)];
    let text = "CASE WHEN n > 50 THEN 'a text with an address' ELSE 'another text with an address' END";
    let same = "CASE WHEN n > 50 THEN 'a text with an address' ELSE 'a text with an address' END";
    for (sql, count) in [
        (format!("SELECT {text} FROM t WHERE {text} <> 'x' || n"), 100),
        (format!("SELECT {text} FROM t WHERE {text} <> 'x' || n ORDER BY {text}, n LIMIT 80"), 80),
        (format!("SELECT {text}, n FROM t WHERE {same} = {same} ORDER BY 1, n"), 100),
        (format!("SELECT CASE WHEN {same} = {same} THEN {same} ELSE replace({text}, 'a', 'b') END, n FROM t WHERE {same} = {same} ORDER BY 1, n"), 100),
        (format!("SELECT {text} AS t FROM t WHERE {text} <> 'x' || n GROUP BY t, n HAVING {text} < 'b'"), 100),
        // These are calculated after sorting. A `CASE` that only has one possible value gets simpler.
        (format!("SELECT CASE WHEN {same} = {same} THEN {same} ELSE replace('b' || n, 'a text with an address', reverse('' || n)) END FROM t ORDER BY 1"), 100),
        (format!("SELECT CASE WHEN n >= 0 THEN 'a text with ' || 'an address' ELSE 'b' || n END FROM t ORDER BY n DESC"), 100),
        (format!("SELECT CASE WHEN n >= 0 THEN 'a text with an address' ELSE max('b' || n) OVER () END FROM t ORDER BY 1"), 100),
        (format!("SELECT CASE WHEN count(*) > 0 THEN 'a text with an address' ELSE max('b' || n) END FROM t GROUP BY n ORDER BY n"), 100),
        (format!("SELECT {text} FROM t UNION ALL SELECT 'a text with an address' FROM t WHERE n > 90 ORDER BY 1"), 109),
        (format!("SELECT greatest('a text with an address', 'a t' || n) FROM t WHERE n > 90 ORDER BY 1"), 9),
        (format!("SELECT {text} AS t FROM t GROUP BY t ORDER BY {text}"), 2),
        (format!("SELECT max({text}) OVER (ORDER BY n) FROM t WHERE {text} <> 'x' || n"), 100),
        (format!("SELECT u.a FROM (SELECT n, {text} AS a FROM t) AS u JOIN t ON u.n = t.n AND u.a <> 'x' || t.n"), 100),
        (format!("SELECT 'a text with an address' FROM t WHERE {text} = 'a text with an address'"), 49),
        (format!("SELECT string_agg({text}, 'a text with an address') FROM t WHERE n < 1"), 1),
        (format!("SELECT unnest(['a text with an address', {text}]) FROM t WHERE {text} <> 'x'"), 200),
        (format!("SELECT (SELECT min({text}) FROM t) FROM t WHERE {text} <> 'x' ORDER BY 1"), 100),
    ] {
        let texts = column(&columns, &sql).unwrap();
        let wrong = texts.iter().find(|text| !["a text with an address", "another text with an address"].contains(&&text[..]));
        assert_eq!((texts.len(), wrong), (count, None), "{sql}");
    }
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
        // The same calculation twice, and one that nobody needs in the third row.
        ("SELECT CASE WHEN n < 5 THEN 'n' || (n * 2) || (n * 2 + 1) || abs(n * -2) ELSE n || '' END FROM t", "n232;n454;9223372036854775807;n898"),
        ("SELECT CASE WHEN n < 5 THEN 'n' || CAST(n + 1 AS INTEGER) || CAST(n * 1e0 AS INTEGER) || (DATE '2020-01-01' + n) ELSE '-' END FROM t", "n212020-01-02;n322020-01-03;-;n542020-01-05"),
        // Neither can its text, or the length of a part of it. The `CASE` can also be around a subquery.
        ("SELECT CASE WHEN n < 5 THEN u ELSE 'large' END FROM (SELECT n, 'n' || (n * 2) AS u FROM t) AS t", "n2;n4;large;n8"),
        ("SELECT CASE WHEN n < 5 AND u <> 'n4' THEN 'x' || u END FROM (SELECT n, 'n' || (n * 2) AS u FROM t) AS t", "xn2;NULL;NULL;xn8"),
        ("SELECT CASE WHEN n < 3 THEN 'x' || substring('abcdef', 2, 3 - n) || length('n' || n) * (n + 1) ELSE 'large' END FROM t", "xbc4;xb6;large;large"),
        ("SELECT CASE WHEN n > 4 THEN 'large' ELSE 'x' || length('n' || n) * (n * 4611686018427387904 // 4611686018427387904) END FROM t WHERE n <> 2 AND n <> 4", "x2;large"),
        // These become a single text, whose parts don't have to fit together.
        ("SELECT CASE n WHEN 1 THEN 'one ' || (n * 3) WHEN 2 THEN 'two ' || (n + 5) || '!' WHEN 4 THEN s ELSE 'large' END FROM t", "one 3;two 7!;large;ß"),
        ("SELECT CASE n WHEN 1 THEN 'one ' || (n * 3) WHEN 2 THEN (n * 0.5) || ' and ' || (n * 2) || s WHEN 4 THEN n || s END FROM t", "one 3;NULL;NULL;4ß"),
        ("SELECT CASE n WHEN 1 THEN n || ' ' || n * 0.5 WHEN 2 THEN n * 0.5 || ' ' || n WHEN 4 THEN (DATE '2020-01-01' + n) || '' ELSE '' || (n > 5) END FROM t", "1 0.5;1.0 2;true;2020-01-05"),
        ("SELECT CASE WHEN n < 3 THEN n || s WHEN n = 4 THEN '4 ' || nullif(n, 4) ELSE 'x' || s END FROM t", "1a;NULL;xa string with its own address;NULL"),
        ("SELECT CASE WHEN n < 3 THEN 'n' || n WHEN n = 4 THEN 'm' || n END FROM t", "n1;n2;NULL;m4"),
        ("SELECT CASE WHEN n = 1 THEN NULL WHEN n < 5 THEN 'n' || n ELSE 'm' || (n - 1) END FROM t", "NULL;n2;m9223372036854775806;n4"),
        ("SELECT CASE WHEN n < 5 THEN CASE WHEN n > 1 THEN 'n' || (n * 2) ELSE 'm' || (n + 1) END ELSE 'large ' || n END FROM t", "m2;n4;large 9223372036854775807;n8"),
        ("SELECT CASE WHEN n < 5 THEN 'n' || CASE WHEN n > 1 THEN n * 2 ELSE n * 3 END ELSE 'large ' || CASE WHEN n > 9 THEN 0 ELSE n * 2 END END FROM t", "n3;n4;large 0;n8"),
        ("SELECT upper(CASE WHEN n < 3 THEN 'a' || (n * 2) WHEN n = 4 THEN 'b' || s ELSE s END) FROM t", "A2;A4;A STRING WITH ITS OWN ADDRESS;Bẞ"),
        ("SELECT CASE WHEN n < 3 THEN 'a' || (n * 2) WHEN n = 4 THEN 'b' || substring(s, 1, 5 - n) || repeat('c', 5 - n) ELSE 'd' || n % 10 END FROM t", "a2;a4;d7;bßc"),
        ("SELECT CASE WHEN n < 3 THEN 'a' || (n * 2) ELSE 'b' || n END FROM t WHERE CASE WHEN n < 3 THEN 'a' || (n * 2) ELSE 'b' || n END <> 'a4' ORDER BY 1", "a2;b4;b9223372036854775807"),
        ("SELECT CASE n WHEN 1 THEN 'a' || (n * 2) WHEN 2 THEN nullif(n, 2) || 'b' WHEN 4 THEN (n * 3) || '' || (n * 0.5) END FROM t", "a2;NULL;NULL;122.0"),
        ("SELECT CASE n WHEN 1 THEN (n * 2) || '' WHEN 2 THEN NULL WHEN 4 THEN (n * 0.5) || '' END FROM t", "2;NULL;NULL;2.0"),
        ("SELECT CASE WHEN n > 9 THEN 'large' WHEN n = 1 THEN CASE WHEN s = 'a' THEN 'a' || (n * 2) ELSE 'b' END WHEN n = 2 THEN CASE WHEN s = 'a' THEN 'a' || (n * 2) END ELSE n || CASE WHEN s = 'a' THEN 'a' || (n * 2) ELSE s END END FROM t", "a2;NULL;large;4ß"),
        ("SELECT CASE WHEN n = 1 THEN 'one' ELSE CASE WHEN n = 2 THEN 'two ' || (n * 2) ELSE CASE WHEN n = 4 THEN 'four ' || (n * 4) || s END END END FROM t", "one;two 4;NULL;four 16ß"),
        // Null, so the other side doesn't matter.
        ("SELECT CASE WHEN CASE WHEN n < 5 THEN n END > 9 AND n * 2 > n THEN 'never' ELSE 'n' || CASE WHEN n < 5 THEN n * 3 ELSE 0 END END FROM t", "n3;n6;n0;n12"),
        // The same text, once where it's needed and once where it may not be.
        ("SELECT 'a' || (s || (n * 2)) || concat(s || (n * 2), '!') FROM t WHERE n < 5", "aa2a2!;NULL;aß8ß8!"),
        ("SELECT concat(s || (n * 2), '!') || (s || (n * 2)) FROM t WHERE n < 5", "a2!a2;NULL;ß8!ß8"),
        ("SELECT concat(s || (n - 1), '!') || (s || (n - 1)) FROM t WHERE n < 5", "a0!a0;NULL;ß3!ß3"),
        ("SELECT concat(array_to_string(CAST([n] AS INTEGER[]), ''), '!') || array_to_string(CAST([n] AS INTEGER[]), '') FROM t WHERE n < 5", "1!1;2!2;4!4"),
        ("SELECT array_to_string(CAST([n] AS INTEGER[]), '') || concat(array_to_string(CAST([n] AS INTEGER[]), ''), '!') FROM t WHERE n < 5", "11!;22!;44!"),
        // Of the next row, if there is one.
        ("SELECT coalesce(lead('n' || (n * 2)) OVER (ORDER BY n), 'none') FROM t WHERE n < 5", "n4;n8;none"),
        ("SELECT CASE WHEN n > 1 THEN lead('n' || (n * 2)) OVER (ORDER BY n) ELSE 'first' END FROM t WHERE n < 5", "first;n8;NULL"),
        // Groups as a table, which may need none of their columns.
        ("SELECT 'sum ' || count(*) || '/' || max(n) FROM t", "sum 4/9223372036854775807"),
        ("SELECT 'n' || (n % 2) AS k FROM t GROUP BY n % 2 HAVING ('h' || count(*)) = 'h2' ORDER BY k DESC", "n1;n0"),
        ("SELECT DISTINCT 'the same' FROM t GROUP BY n HAVING ('h' || n) <> 'h1'", "the same"),
        ("SELECT count(DISTINCT 'n' || (n // 2)) FROM t", "4"),
        ("SELECT 'n' || sum(n) FROM t WHERE n < 0", "NULL"),
        // Only the rows of the result count.
        ("SELECT 'n' || (n * 2) FROM t ORDER BY n LIMIT 1", "n2"),
    ] {
        assert_eq!(list(sql).unwrap(), expected, "{sql}");
    }
    for sql in ["SELECT 'n' || (n * 2) FROM t", "SELECT CASE WHEN n < 5 THEN 'n' || (n * 2) ELSE '' END, n * 2 FROM t", "SELECT n * 2, CASE WHEN n < 5 THEN 'n' || (n * 2) ELSE '' END FROM t", "SELECT count(*) FROM t WHERE ('n' || (n * 2)) = 'n2'", "SELECT 'n' || (max(n) + 1) FROM t", "SELECT 'n' || (n * 2) AS s FROM t ORDER BY s LIMIT 1"] {
        assert!(matches!(list(sql), Err(Error::Compiler(compiler::Error::OutOfRange))), "{sql}");
    }
}

/// What PostgreSQL returns for all of these, apart from what a comment says.
#[test]
fn functions_of_text() {
    let texts = [Some("aéb"), None, Some(""), Some("  hello wORLD  "), Some("a,,b,c"), Some("the quick brown fox, which jumps over the lazy dog")];
    let columns = [
        ("s", MemoryColumn::text(&texts)), ("n", MemoryColumn::int64(&[2, -1, 0, 5, -3, 40])), ("i", MemoryColumn::nullable(Type::Int32, &[Some(1), Some(2), None, Some(4), Some(5), Some(6)])),
        ("d", MemoryColumn::text(&[Some("é"), Some("b"), Some(","), Some("l"), Some(","), None])),
    ];
    let list = |sql: &str| column(&columns, &format!("SELECT {sql} FROM t")).map(|values| values.join("|"));
    for (sql, expected) in [
        ("trim(s)", "aéb|NULL||hello wORLD|a,,b,c|the quick brown fox, which jumps over the lazy dog"),
        ("date('2020-02-0' || i || ' 10:00')", "2020-02-01|2020-02-02|NULL|2020-02-04|2020-02-05|2020-02-06"),
        ("ltrim(s) || '.'", "aéb.|NULL|.|hello wORLD  .|a,,b,c.|the quick brown fox, which jumps over the lazy dog."),
        ("trim(both 'até' from s)", "b|NULL||  hello wORLD  |,,b,c|he quick brown fox, which jumps over the lazy dog"),
        ("trim(trailing 'gb' from s)", "aé|NULL||  hello wORLD  |a,,b,c|the quick brown fox, which jumps over the lazy do"),
        ("trim(leading from rtrim(s, 'c'))", "aéb|NULL||hello wORLD  |a,,b,|the quick brown fox, which jumps over the lazy dog"),
        ("btrim(s, '')", "aéb|NULL||  hello wORLD  |a,,b,c|the quick brown fox, which jumps over the lazy dog"),
        ("replace(s, ',', '')", "aéb|NULL||  hello wORLD  |abc|the quick brown fox which jumps over the lazy dog"),
        ("replace(s, 'e', '<e>') || '.'", "aéb.|NULL|.|  h<e>llo wORLD  .|a,,b,c.|th<e> quick brown fox, which jumps ov<e>r th<e> lazy dog."),
        ("replace(s, d, '12')", "a12b|NULL||  he1212o wORLD  |a1212b12c|NULL"),
        ("replace(s, NULL, 'x')", "NULL|NULL|NULL|NULL|NULL|NULL"),
        ("left(s, 2)", "aé|NULL||  |a,|th"),
        ("left(s, -2)", "a|NULL||  hello wORLD|a,,b|the quick brown fox, which jumps over the lazy d"),
        ("right(s, 3)", "aéb|NULL||D  |b,c|dog"),
        ("right(s, -44)", "|NULL||||zy dog"),
        ("left(s, n)", "aé|NULL||  hel|a,,|the quick brown fox, which jumps over th"),
        ("right(s, n)", "éb|NULL||RLD  |b,c|brown fox, which jumps over the lazy dog"),
        ("left(s, i)", "a|NULL|NULL|  he|a,,b,|the qu"),
        // As in DuckDB, which counts negative numbers from the end.
        ("substring(s, n)", "éb|NULL||llo wORLD  |b,c|he lazy dog"),
        ("substring(s, n, 2)", "éb|NULL||ll|b,|he"),
        ("substring(s FROM 2 FOR i)", "é|NULL|NULL| hel|,,b,c|he qui"),
        ("substring(s, i, i) || '.'", "a.|NULL|NULL|ello.|,c.|uick b."),
        // Null comes before any error.
        ("substring(s, 1, CASE WHEN s IS NULL THEN -1 ELSE 1 END)", "a|NULL|| |a|t"),
        ("substr(s, 3)", "b|NULL||hello wORLD  |,b,c|e quick brown fox, which jumps over the lazy dog"),
        ("position('b' in s)", "3|NULL|0|0|4|11"),
        ("strpos(s, d)", "2|NULL|0|5|2|NULL"),
        ("strpos(s, '')", "1|NULL|1|1|1|1"),
        ("initcap(s)", "Aéb|NULL||  Hello World  |A,,B,C|The Quick Brown Fox, Which Jumps Over The Lazy Dog"),
        ("reverse(s)", "béa|NULL||  DLROw olleh  |c,b,,a|god yzal eht revo spmuj hcihw ,xof nworb kciuq eht"),
        ("lpad(s, 6, 'xy')", "xyxaéb|NULL|xyxyxy|  hell|a,,b,c|the qu"),
        ("rpad(s, 6, 'é')", "aébééé|NULL|éééééé|  hell|a,,b,c|the qu"),
        ("lpad(s, 5)", "  aéb|NULL|     |  hel|a,,b,|the q"),
        ("lpad(s, i + 4, d)", "ééaéb|NULL|NULL|  hello |,,,a,,b,c|NULL"),
        ("rpad(s, n, '')", "aé|NULL||  hel||the quick brown fox, which jumps over th"),
        ("lpad(s, 5000, 'ab') = repeat('ab', (5000 - length(s)) // 2) || CASE WHEN length(s) % 2 = 1 THEN 'a' ELSE '' END || s", "true|NULL|true|true|true|true"),
        ("lpad(i::TEXT, 3, '0')", "001|002|NULL|004|005|006"),
        ("repeat(s, 2)", "aébaéb|NULL||  hello wORLD    hello wORLD  |a,,b,ca,,b,c|the quick brown fox, which jumps over the lazy dogthe quick brown fox, which jumps over the lazy dog"),
        ("repeat('*', n)", "**|||*****||****************************************"),
        ("repeat('ab', i)", "ab|abab|NULL|abababab|ababababab|abababababab"),
        ("repeat(s, 0) || repeat(s, -5) || '.'", ".|NULL|.|.|.|."),
        ("split_part(s, ',', 3)", "|NULL|||b|"),
        ("split_part(s, ',', -2)", "|NULL|||b|the quick brown fox"),
        ("split_part(s, ' ', n + 1)", "|NULL||||"),
        ("split_part(s, d, 1)", "a|NULL||  he|a|NULL"),
        ("concat_ws('-', s, i, NULL, 1.50, true)", "aéb-1-1.50-true|2-1.50-true|-1.50-true|  hello wORLD  -4-1.50-true|a,,b,c-5-1.50-true|the quick brown fox, which jumps over the lazy dog-6-1.50-true"),
        ("concat_ws(d, 'x', i, 'y')", "xé1éy|xb2by|x,y|xl4ly|x,5,y|NULL"),
        ("concat_ws(',', NULL) || '.'", ".|.|.|.|.|."),
        ("concat_ws(NULL, s, i)", "NULL|NULL|NULL|NULL|NULL|NULL"),
        ("concat_ws('', s, d)", "aébé|b|,|  hello wORLD  l|a,,b,c,|the quick brown fox, which jumps over the lazy dog"),
        ("greatest(s, d)", "é|b|,|l|a,,b,c|the quick brown fox, which jumps over the lazy dog"),
        ("least(d, s, NULL, 'c')", "aéb|b||  hello wORLD  |,|c"),
        // Several of them, and next to other functions.
        ("upper(trim(replace(s, 'l', d)))", "AÉB|NULL||HELLO WORLD|A,,B,C|NULL"),
        ("length(repeat(left(s, i), i))", "1|NULL|NULL|16|25|36"),
        ("position(right(s, 1) in s)", "3|NULL|1|1|6|50"),
        ("coalesce(split_part(s, ',', 2), 'none') || '/' || i", "/1|none/2|NULL|/4|/5| which jumps over the lazy dog/6"),
    ] {
        assert_eq!(list(sql).unwrap(), expected, "{sql}");
    }
    let of_query = |sql: &str| column(&columns, sql).map(|values| values.join("|"));
    for (sql, expected) in [
        ("SELECT i FROM t WHERE left(s, i) = 'a' OR repeat(s, n) = ''", "1|NULL|5"),
        ("SELECT i FROM t WHERE strpos(s, d) > 1 ORDER BY strpos(s, d) DESC, i", "4|1|5"),
        ("SELECT split_part(s, ',', 1) AS p FROM t GROUP BY p ORDER BY p NULLS FIRST", "NULL||  hello wORLD  |a|aéb|the quick brown fox"),
        ("SELECT repeat('x', count(*)) || lpad(max(i)::TEXT, 3, '-') FROM t", "xxxxxx--6"),
        ("SELECT max(right(s, n)) FROM t", "éb"),
        ("SELECT left(max(s), min(i)) FROM t WHERE i > 3", "the "),
        ("SELECT repeat(d, count(*)) AS r FROM t GROUP BY d HAVING repeat(d, count(*)) <> 'l' ORDER BY r", ",,|b|é"),
        ("SELECT a.i FROM t AS a, t AS b WHERE left(a.s, 1) = left(b.d, a.i) AND a.i < 9 ORDER BY a.i", ""),
        ("SELECT a.i || left(b.s, a.i) FROM t AS a, t AS b WHERE strpos(b.s, a.d) > 3 AND a.i <> 5 ORDER BY 1", "2a,|2th|4  he|4the "),
        ("SELECT count(*) FROM t WHERE left('abc', i) = left('abd', i)", "2"),
        ("SELECT trim('  x ') || reverse('aé') || initcap('ab cd') || strpos('abc', 'c') || lpad('7', 3, '0') || repeat('ab', 2) || split_part('a-b', '-', 2) || replace('aaa', 'aa', 'b') || left('abc', 1) || greatest('a', 'b') FROM t LIMIT 1", "xéaAb Cd3007ababbbaab"),
        // Everything up to the end. No text is as long, and the end mustn't be too large for a number either.
        ("SELECT substring('abcdef', 2, 9223372036854775807) || substring('abcdef', i, 9223372036854775807) FROM t WHERE i = 4", "bcdefdef"),
        ("SELECT substring('abcdef', 5, 9223372036854775807 - i) || substring('abcdef', 9223372036854775807 - i, 3) || substring('abcdef', -2 - i, 9223372036854775807) FROM t WHERE i = 1", "efdef"),
        // Rows that don't matter never fail.
        ("SELECT split_part(s, ',', n) FROM t WHERE n <> 0 ORDER BY i LIMIT 1", ""),
        ("SELECT CASE WHEN n >= 0 THEN substring(s, 1, n) ELSE 'negative' END FROM t", "aé|negative||  hel|negative|the quick brown fox, which jumps over th"),
    ] {
        assert_eq!(of_query(sql).unwrap(), expected, "{sql}");
    }
    let wrong = |sql: &str| match of_query(sql) {
        Err(Error::Compiler(compiler::Error::NoResult(error))) => error,
        result => panic!("{sql}: {result:?}"),
    };
    assert_eq!(wrong("SELECT substring(s, 1, n) FROM t"), "the length of a substring is negative");
    assert_eq!(wrong("SELECT substring(s, 1, -1) FROM t"), "the length of a substring is negative");
    assert_eq!(wrong("SELECT split_part(s, ',', n) FROM t"), "the parts of `split_part` are counted from 1, so there's none with the number 0");
    assert_eq!(wrong("SELECT split_part(s, ',', 0) FROM t"), "the parts of `split_part` are counted from 1, so there's none with the number 0");
    for sql in ["repeat(s, 1000000000000)", "repeat(s, n * 100000000)", "repeat('x', 10000000000)", "repeat(s, 500000000)", "lpad(s, i * 1000000000000, 'ab')"] {
        assert_eq!(wrong(&format!("SELECT {sql} FROM t WHERE i IN (1, 6)")), "`repeat` would make a text of more than 1 GB", "{sql}");
    }
    // The text has 4 bytes, so the size would look like 4 if it was cut off after 64 bits.
    assert_eq!(wrong("SELECT repeat(s, 4611686018427387905) FROM t WHERE i = 1"), "`repeat` would make a text of more than 1 GB");
    for sql in ["trim(5)", "replace(s, 1, 'a')", "left(s, 'a')", "lpad(s, 1.5, 'a')", "trim(s, d)", "split_part(s, ',')", "repeat(s)", "concat_ws(',')", "greatest(s, i)", "concat_ws(1, s, s)"] {
        assert!(matches!(list(sql), Err(Error::Compiler(compiler::Error::Unsupported(_)))), "{sql}: {:?}", list(sql));
    }
}

#[test]
fn functions_of_numbers() {
    let numbers = [1, -7, 0, 9];
    let columns = [
        ("n", MemoryColumn::int64(&numbers)), ("m", MemoryColumn::nullable(Type::Int32, &[Some(3), None, Some(-2), Some(9)])), ("f", float_column([2.5, f64::NAN, -0.0, f64::INFINITY])),
        ("p", MemoryColumn::typed(Type::Decimal { digits: 9, scale: 2 }, &[25, 100, 0, 10_000])), ("day", MemoryColumn::nullable(Type::Date, &[Some(1), None, Some(3), Some(4)])),
        ("g", float_column([0.25, 1000.0, 0.0, -1.0])),
    ];
    let of_query = |sql: &str| column(&columns, sql).map(|values| values.join("|"));
    let list = |sql: &str| of_query(&format!("SELECT {sql} FROM t"));
    for (sql, expected) in [
        ("mod(n, 3)", "1|-1|0|0"), ("mod(p, 0.3)", "0.25|0.10|0.00|0.10"), ("sign(n)", "1|-1|0|1"), ("sign(f)", "1|0|0|1"), ("sign(g)", "1|1|0|-1"), ("sign(p - 1)", "-1|0|-1|1"), ("sign(m)", "1|NULL|-1|1"),
        ("greatest(n, m)", "3|-7|0|9"), ("least(n, m)", "1|-7|-2|9"), ("greatest(n, NULL, m, 2)", "3|2|2|9"), ("least(m, m + 1)", "3|NULL|-2|9"), ("greatest(n, 0.5)", "1.0|0.5|0.5|9.0"), ("greatest(5)", "5|5|5|5"),
        ("greatest(NULL, NULL)", "NULL|NULL|NULL|NULL"), ("greatest(f, 1)", "2.5|nan|1.0|inf"), ("least(f, 1)", "1.0|1.0|-0.0|1.0"), ("greatest(day, '1970-01-03')", "1970-01-03|1970-01-03|1970-01-04|1970-01-05"),
        ("least(n > 0, m > 0)", "true|false|false|true"), ("greatest(n, m) + least(n, m)", "4|-14|-2|18"),
        ("sqrt(p)", "0.5|1.0|0.0|10.0"), ("sqrt(abs(n))", "1.0|2.6457513110645907|0.0|3.0"), ("exp(n)", "2.718281828459045|0.0009118819655545162|1.0|8103.083927575384"), ("ln(p + 1)", "0.22314355131420976|0.6931471805599453|0.0|4.61512051684126"),
        ("ln(n * n)", "0.0|3.8918202981106265|-inf|4.394449154672439"), ("log10(p * 10)", "0.3979400086720376|1.0|-inf|3.0"), ("log(1000)", "3.0|3.0|3.0|3.0"), ("log(2, 8)", "3.0|3.0|3.0|3.0"), ("log(2, p * 4)", "0.0|2.0|-inf|8.643856189774725"),
        ("log(n * n, 81)", "inf|1.1291500681071593|-0.0|1.0"), ("log(0.5, m * m)", "-3.169925001442312|NULL|-2.0|-6.339850002884624"), ("log(NULL, n)", "NULL|NULL|NULL|NULL"), ("power(n, 2)", "1.0|49.0|0.0|81.0"), ("power(n, 3)", "1.0|-343.0|0.0|729.0"),
        ("pow(2, n)", "2.0|0.0078125|1.0|512.0"), ("power(p, 0.5)", "0.5|1.0|0.0|10.0"), ("n ^ 2 * 2", "2.0|98.0|0.0|162.0"), ("3 - 2 * -n ^ 2", "1.0|-95.0|3.0|-159.0"), ("2 ^ 3 ^ 2", "64.0|64.0|64.0|64.0"), ("power(n, -1)", "1.0|-0.14285714285714285|inf|0.1111111111111111"), ("power(m, m)", "27.0|NULL|0.25|387420489.0"),
        ("exp(f)", "12.182493960703473|nan|1.0|inf"), ("power(-8, m)", "-512.0|NULL|0.015625|-134217728.0"), ("sqrt(f)", "1.5811388300841898|nan|-0.0|inf"), ("power(0, 0)", "1.0|1.0|1.0|1.0"), ("exp(NULL)", "NULL|NULL|NULL|NULL"), ("exp(1000 * n)", "inf|0.0|1.0|inf"),
    ] {
        assert_eq!(list(sql).unwrap(), expected, "{sql}");
    }
    for (sql, expected) in [
        ("SELECT n FROM t WHERE sqrt(g) = 0.5 AND g >= 0", "1"),
        ("SELECT CASE WHEN g > 0 THEN round(ln(g), 3) END FROM t", "-1.386|6.908|NULL|NULL"),
        ("SELECT sum(sqrt(p)) FROM t", "11.5"),
        ("SELECT sqrt(sum(p) + 98.75) FROM t", "14.142135623730951"),
        ("SELECT greatest(max(n), count(*)) FROM t", "9"),
        ("SELECT greatest(n % 2, 0) AS k FROM t GROUP BY k ORDER BY k", "0|1"),
        ("SELECT greatest(0.5::DOUBLE, g) AS k FROM t GROUP BY k ORDER BY k", "0.5|1000.0"), ("SELECT least(0.5::DOUBLE, g) FROM t ORDER BY 1", "-1.0|0.0|0.25|0.5"),
        ("SELECT n FROM t WHERE greatest(n, m) = 3 OR least(n, m) = -7 ORDER BY n", "-7|1"),
        ("SELECT max(greatest(f, g)) FROM t WHERE n <> -7", "inf"),
        ("SELECT greatest(a.n, b.m) FROM t AS a, t AS b WHERE a.n = b.n ORDER BY 1", "-7|0|3|9"),
    ] {
        assert_eq!(of_query(sql).unwrap(), expected, "{sql}");
    }
    for (sql, expected) in [
        ("sqrt(n)", "a negative number has no square root"), ("sqrt(-1)", "a negative number has no square root"), ("sqrt(list_sum(string_to_array('-3,1', ',')::INTEGER[]))", "a negative number has no square root"), ("ln(g)", "a negative number has no logarithm"), ("log10(-5)", "a negative number has no logarithm"),
        ("log(n, 8)", "a negative number has no logarithm"), ("log(2, n)", "a negative number has no logarithm"), ("log(-2, p)", "a negative number has no logarithm"),
        ("power(n, 0.5)", "a negative number to a power that isn't a whole number has no real result"), ("power(-8, g)", "a negative number to a power that isn't a whole number has no real result"),
    ] {
        let result = list(sql);
        assert!(matches!(&result, Err(Error::Compiler(compiler::Error::NoResult(error))) if error == expected), "{sql}: {result:?}");
    }
    assert!(matches!(list("mod(n, 0)"), Err(Error::Compiler(compiler::Error::DivisionByZero))));
    for sql in ["sqrt('a')", "greatest(n, 'a' || 'b')", "power(day, 2)", "sign(true)", "exp()"] {
        assert!(matches!(list(sql), Err(Error::Compiler(compiler::Error::Unsupported(_)))), "{sql}: {:?}", list(sql));
    }
}

/// It's the same everywhere in a statement, and in UTC.
#[test]
fn time_of_the_statement() {
    let columns = [("n", MemoryColumn::int64(&[1, 2]))];
    let list = |sql: &str| column(&columns, sql).unwrap().join("|");
    let micros = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as i64;
    let before = micros();
    let now = list("SELECT now() FROM t WHERE n = 1");
    let after = micros();
    let now = kernels::generate::lines::parse(now.as_bytes(), Type::TimestampTz(compiler::Zone::utc())).unwrap();
    assert!((before..=after).contains(&now), "{before} {now} {after}");
    for sql in [
        "now() = current_timestamp", "current_date = now()::DATE", "current_date = today()", "now() = localtimestamp", "now() = (SELECT max(now()) FROM t)", "now() - INTERVAL '1' DAY < now()", "current_date > DATE '2024-01-01'",
        "now() IN (SELECT now() FROM t)", "current_date + 1 > current_date",
    ] {
        assert_eq!(list(&format!("SELECT {sql} FROM t")), "true|true", "{sql}");
    }
}

/// `||` comes after calculations, and before comparisons. All of these are the same in PostgreSQL, apart from the one with `->>`, which comes first in ours.
#[test]
fn what_comes_before_joining() {
    let columns = [("n", MemoryColumn::int64(&[5])), ("s", MemoryColumn::text(&[Some("b")]))];
    for (sql, expected) in [
        ("'a' || n + 2", "a7"), ("'a' || n % 4", "a1"), ("n - 2 || s", "3b"), ("'a' || n * 2 + 1 || s", "a11b"), ("-n || s", "-5b"), ("'a' || -n", "a-5"), ("'a' || n::TEXT || s", "a5b"),
        ("'a' || s = 'ab'", "true"), ("'ab' = 'a' || s", "true"), ("'a' || s < 'a'", "false"), ("NOT 'a' || s = 'ab'", "false"), ("'a' || s LIKE 'a%'", "true"),
        ("'ab' LIKE 'a' || '%'", "true"), ("'a' || s NOT LIKE '%' || 'c'", "true"), ("'a' || s IN ('x', 'a' || 'b')", "true"), ("'b' || s BETWEEN 'a' || s AND 'c' || s", "true"), ("'a' || s IS NULL", "false"),
        ("'a' || s = 'ab' AND 'a' || s <> 'b'", "true"), ("'x' || '{\"a\": 1}'::JSON ->> 'a' || 'y'", "x1y"),
    ] {
        assert_eq!(column(&columns, &format!("SELECT {sql} FROM t")).unwrap(), [expected], "{sql}");
    }
}

/// The larger one of two values is still there if an outer join finds no match for the other one.
#[test]
fn greatest_without_a_match() {
    let columns = [("n", MemoryColumn::int64(&[1, 2])), ("s", MemoryColumn::text(&[Some("1"), Some("2")]))];
    for (sql, expected) in [
        ("SELECT t.n FROM t LEFT JOIN (SELECT n FROM t WHERE n = 1) o ON o.n = t.n WHERE greatest(o.n, 5) = 5 ORDER BY 1", ["1", "2"]),
        ("SELECT t.n FROM t LEFT JOIN (SELECT s FROM t WHERE n = 1) o ON o.s = t.s WHERE greatest(o.s, '5') = '5' ORDER BY 1", ["1", "2"]),
        ("SELECT least(o.n, t.n + 5) FROM t LEFT JOIN (SELECT n FROM t WHERE n = 1) o ON o.n = t.n ORDER BY t.n", ["1", "7"]),
        // The subquery has no row for the second one.
        ("SELECT (SELECT greatest(o.n, 5) FROM t o WHERE o.n = t.n AND o.n = 1) FROM t ORDER BY n", ["5", "NULL"]),
        ("SELECT (SELECT least(o.s, '5') FROM t o WHERE o.s = t.s AND o.n = 1) FROM t ORDER BY n", ["1", "NULL"]),
    ] {
        assert_eq!(column(&columns, sql).unwrap(), expected, "{sql}");
    }
}

/// Wherever only a constant text works, it can also be put together from several ones.
#[test]
fn constants_put_together() {
    let columns = [("s", MemoryColumn::text(&[Some("dark green")])), ("k", MemoryColumn::text(&[Some("%")]))];
    for (sql, expected) in [
        ("s LIKE '%' || 'green' || '%'", "true"), ("s LIKE ('dark' || '_' || 'green')", "true"), ("s ILIKE 'DARK' || '%'", "true"),
        ("regexp_matches(s, '^d' || '.*n$')", "true"), ("regexp_replace(s, 'r' || 'k', '')", "da green"), ("btrim(s, 'd' || 'n')", "ark gree"), ("replace(s, 'a' || 'r', 'i' || 'n')", "dink green"),
        ("string_agg(s, ',' || ' ')", "dark green"), ("'{\"ab\": 1}'::JSON ->> ('a' || 'b')", "1"), ("date_part('ye' || 'ar', DATE '2026-05-06')", "2026"),
    ] {
        assert_eq!(column(&columns, &format!("SELECT {sql} FROM t")).unwrap(), [expected], "{sql}");
    }
    for sql in ["regexp_matches(s, 'a', k)", "s LIKE k ESCAPE k", "btrim(s, k)"] {
        assert!(matches!(column(&columns, &format!("SELECT {sql} FROM t")), Err(Error::Compiler(compiler::Error::Unsupported(_)))), "{sql}");
    }
}

/// The word alone doesn't make a difference.
#[test]
fn recursive_without_recursion() {
    let columns = [("n", MemoryColumn::int64(&[1, 2]))];
    let list = |sql: &str| column(&columns, sql).map(|values| values.join("|"));
    assert_eq!(list("WITH RECURSIVE a AS (SELECT n + 1 AS x FROM t), b AS (SELECT x * 2 AS y FROM a) SELECT x + y FROM a, b ORDER BY 1").unwrap(), "6|7|8|9");
    assert_eq!(list("WITH RECURSIVE a AS (WITH a AS (SELECT n FROM t) SELECT n * 5 AS n FROM a) SELECT n FROM a").unwrap(), "5|10");
    // Without the word, it's the table.
    assert_eq!(list("WITH t AS (SELECT n * 5 AS n FROM t) SELECT n FROM t").unwrap(), "5|10");
    // With it, it's the query itself, which then has to be a `UNION`.
    for sql in ["WITH RECURSIVE t AS (SELECT n FROM t) SELECT n FROM t", "WITH RECURSIVE a AS (SELECT n FROM t WHERE n IN (SELECT n FROM a)) SELECT n FROM a"] {
        let result = list(sql);
        assert!(matches!(&result, Err(Error::Compiler(compiler::Error::Unsupported(error))) if error.contains("within itself")), "{sql}: {result:?}");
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
        "1994-01-31 10:20:30Z", "0001-01-01", "1994-02-29", "1996-02-29", "1994013", "1994-01-31x", "1994-01", "1994-01-31 23:59:60", "9999-12-31 23:59:59.999999", "2300-01-01", "1994-001-31", "1994-13-01",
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
        // As in PostgreSQL, `inf` is only a number.
        let is_day = ty == "DATE" || ty.starts_with("TIMESTAMP");
        let theirs = theirs.lines().zip(&values).map(|(theirs, text)| if is_day && text.is_some_and(|text| text.ends_with("inf")) { "NULL" } else { theirs });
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
        // Without a time zone in the type, it's the time that is written there, as in DuckDB.
        ("SELECT TRY_CAST(s || '+02:00' AS TIMESTAMP) FROM t WHERE s = '1994-01-31 10:20:30' LIMIT 1", "1994-01-31 10:20:30"),
        ("SELECT CAST(s || ':00-05' AS DATE) || CAST('1994-01-31 23:00:00-05' AS TIMESTAMP) FROM t WHERE s = '1994-01-31 10:20' LIMIT 1", "1994-01-311994-01-31 23:00:00"),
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

const SPREADS: [&str; 7] = ["stddev", "stddev_pop", "variance", "var_pop", "skewness", "kurtosis", "kurtosis_pop"];

/// What these are for whole numbers, each of which stands for `unit`, and which size an error has to be compared with. The sums are exact, or for the last three, about the exact distances from
/// the average.
fn exact_spreads(numbers: &[i64], unit: f64) -> [Option<[f64; 2]>; 7] {
    let count = numbers.len() as i128;
    let distances = || numbers.iter().map(|number| *number as i128 - numbers[0] as i128);
    let squares = count * distances().map(|distance| distance * distance).sum::<i128>() - distances().sum::<i128>().pow(2);
    let variance = |least: i128, by: i128| (count >= least).then(|| squares as f64 / (count * by) as f64 * unit * unit);
    let [sample, all] = [variance(2, count - 1), variance(1, count)];
    let sum = distances().sum::<i128>();
    let average = |of: &dyn Fn(f64) -> f64| distances().map(|distance| of((distance * count - sum) as f64)).sum::<f64>() / count as f64;
    let (n, square) = (count as f64, average(&|distance| distance.powi(2)));
    let shape = |least: i128, result: &dyn Fn() -> [f64; 2]| (count >= least && squares > 0).then(result);
    let [cube, size] = [average(&|distance| distance.powi(3)), average(&|distance| distance.abs().powi(3))].map(|cube| cube / square.powf(1.5));
    let skewness = shape(3, &|| [cube, size].map(|cube| cube * (n * (n - 1.0)).sqrt() / (n - 2.0)));
    let fourth = average(&|distance| distance.powi(4)) / square.powi(2);
    let kurtosis = shape(4, &|| [(n + 1.0) * fourth - 3.0 * (n - 1.0), (n + 1.0) * fourth].map(|distance| (n - 1.0) / ((n - 2.0) * (n - 3.0)) * distance));
    let [sample_root, root] = [sample, all].map(|variance| variance.map(f64::sqrt));
    let [sample_root, root, sample, all] = [sample_root, root, sample, all].map(|result| result.map(|result| [result; 2]));
    [sample_root, root, sample, all, skewness, kurtosis, shape(2, &|| [fourth - 3.0, fourth])]
}

/// The first error is for those with squares, and the second one for the others.
fn check_spreads(context: &str, ours: &[Option<Value>], expected: [Option<[f64; 2]>; 7], errors: [f64; 2]) {
    for (number, ((ours, expected), name)) in ours.iter().zip(expected).zip(SPREADS).enumerate() {
        let error = errors[(number >= 4) as usize];
        let ours = ours.as_ref().map(|value| if let Value::Float64(float) = value { *float } else { panic!("{value} is not a float") });
        let is_close = match (ours, expected) {
            // If all values are the same, the result is exactly 0.
            (Some(ours), Some([expected, size])) => (ours - expected).abs() <= error * size,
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
                    // same direction. For the skewness and the kurtosis, all of them become floats.
                    let error = if ty.is_float() || distance > 1 << 32 { 1e-11 } else { 1e-14 };
                    all.push((name, numbers, unit, [error, if middle > 1 << 53 { 1e-4 } else { 1e-11 }]));
                }
            }
            let mut engines = grouping_engines();
            engines.iter_mut().for_each(|(_, engine)| engine.add("t", MemoryTable::new(columns.clone())));
            for (name, numbers, unit, error) in &all {
                for (distinct, filter) in [("", 1), ("DISTINCT ", 1), ("", 3)] {
                    let list = SPREADS.map(|function| format!("{function}({distinct}{name})")).join(", ");
                    let mut by_key: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
                    for (row, number) in numbers.iter().enumerate().step_by(filter) {
                        by_key.entry(keys[row]).or_default().extend(number);
                    }
                    let mut everything: Vec<i64> = by_key.values().flatten().copied().collect();
                    if !distinct.is_empty() {
                        for values in by_key.values_mut().chain([&mut everything]) {
                            values.sort();
                            values.dedup();
                        }
                    }
                    let (in_total, by_key) = (exact_spreads(&everything, *unit), by_key.into_iter().map(|(key, values)| (key.to_string(), exact_spreads(&values, *unit))).collect::<Vec<_>>());
                    for (engine_name, engine) in &engines {
                        let context = format!("{engine_name}, {rows} rows, {groups} groups, {list}, every {filter}. row");
                        let total = engine.query(&format!("SELECT {list} FROM t WHERE n % {filter} = 0")).unwrap();
                        check_spreads(&context, &total.rows.iter().next().unwrap().collect::<Vec<_>>(), in_total, *error);
                        let result = engine.query(&format!("SELECT k, {list}, count(*) FROM t WHERE n % {filter} = 0 GROUP BY k ORDER BY k")).unwrap();
                        assert_eq!(result.rows.iter().count(), by_key.len(), "{context}");
                        for (row, (key, expected)) in result.rows.iter().zip(&by_key) {
                            let row: Vec<Option<Value>> = row.collect();
                            assert_eq!(row[0].as_ref().map(|key| key.to_string()).as_ref(), Some(key), "{context}");
                            check_spreads(&format!("{context}, group {key}"), &row[1..8], *expected, *error);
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
        // Python's fractions have the same results for 1, 2, 9 and 11.
        ("SELECT round(skewness(x), 12), round(kurtosis(x), 12), round(kurtosis_pop(x), 12) FROM (VALUES (1), (2), (9), (11)) AS t (x)", "0.102512133295 -5.027192089574 -1.87029227861"),
        ("SELECT round(skewness(1e12 + x), 12), round(kurtosis(1e12 + x), 12), round(kurtosis_pop(1e12 + x), 12) FROM (VALUES (1), (2), (9), (11)) AS t (x)", "0.102512133295 -5.027192089574 -1.87029227861"),
        ("SELECT skewness(n), kurtosis(n), kurtosis_pop(n) FROM t WHERE n < 4", "0.0 NULL -1.5"),
        ("SELECT skewness(n), kurtosis(n), kurtosis_pop(n) FROM t WHERE n < 3", "NULL NULL -2.0"),
        ("SELECT skewness(n), kurtosis(n), kurtosis_pop(n) FROM t WHERE n < 2", "NULL NULL NULL"),
        ("SELECT skewness(0.1 + n * 0), kurtosis(1e15 / 3), kurtosis_pop(0) FROM t", "NULL NULL NULL"),
        ("SELECT skewness(f), kurtosis_pop(f) FROM t WHERE n <> 2", "nan nan"),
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
        let all_rows: Vec<usize> = (0..rows).collect();
        let mut rows_of: BTreeMap<Option<i64>, Vec<usize>> = BTreeMap::new();
        keys.iter().enumerate().for_each(|(row, key)| rows_of.entry(*key).or_default().push(row));
        for (engine_name, mut engine) in grouping_engines().into_iter().chain(sorting_engines()) {
            engine.add("t", MemoryTable::new(columns.clone()));
            for (name, ty, numbers) in &all {
                for distinct in ["", "DISTINCT "] {
                    let expected = |of: Option<Option<i64>>| {
                        let mut values: Vec<i64> = of.map_or(&all_rows, |of| &rows_of[&of]).iter().filter_map(|row| numbers[*row]).collect();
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
                    let result = query(&format!("SELECT {key}, median({distinct}{name}) AS m{others} FROM t GROUP BY {key}"));
                    assert_eq!(result.len(), rows_of.len(), "{context}{others} by {key}");
                    for row in &result {
                        let of = row[0].rsplit(' ').next().unwrap().parse::<i64>().ok();
                        assert_eq!(row[1], expected(Some(of)), "{context}{others} by {key}, group {of:?}");
                        if *others == ", count(*)" {
                            assert_eq!(row[2], rows_of[&of].len().to_string(), "{context}");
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

/// With only a `LIMIT`, rows after the first one with an error are left out. Functions of their text still run, so nothing in its place may be from an
/// earlier batch, whose memory could be gone.
#[test]
fn text_after_an_error() {
    let rows = 5000;
    let len = |row: usize| if row < 2048 { 500 } else { 5000 };
    let texts: Vec<Option<String>> = (0..rows).map(|row| Some("x".repeat(len(row)))).collect();
    let numbers: Vec<i64> = (0..rows).map(|row| if row == 3000 { i64::MAX } else { 1 }).collect();
    let columns = [("s", MemoryColumn::text(&texts)), ("n", MemoryColumn::int64(&numbers))];
    let list = |limit: usize| column(&columns, &format!("SELECT length(upper(s || (n * 2))) FROM t LIMIT {limit}"));
    assert_eq!(list(3000).unwrap(), (0..3000).map(|row| (len(row) + 1).to_string()).collect::<Vec<_>>());
    assert!(matches!(list(3001), Err(Error::Compiler(compiler::Error::OutOfRange))));
}
