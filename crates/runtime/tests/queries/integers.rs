//! Whole numbers of all sizes, and operators for their bits.

use crate::{common::*, expressions::check_rows_and_batches, lines::open};
use compiler::Error::{NoResult, NotConverted, OutOfRange, Unsupported};
use runtime::{Engine, Error::Compiler, LineFormat, MemoryColumn, Type};

/// Columns with numbers of very different sizes, for both widths.
fn numbers(random: &mut Random, bits: usize, rows: usize) -> Vec<i64> {
    let edge = i64::MAX >> (64 - bits);
    (0..rows).map(|row| match row % 9 {
        0 => [0, -1, 1, edge, -edge - 1][row / 9 % 5],
        _ => random.next() as i64 >> (64 - bits) >> random.below(bits),
    }).collect()
}

/// In filters and in results, which have code of their own, with columns and with constants.
#[test]
fn bits() {
    let mut random = Random(5);
    const ROWS: usize = 700;
    for (left_bits, right_bits) in [(32, 32), (64, 32), (32, 64), (64, 64)] {
        let (a, b) = (numbers(&mut random, left_bits, ROWS), numbers(&mut random, right_bits, ROWS));
        let by: Vec<i64> = (0..ROWS).map(|row| (row * 7 % 75) as i64 - 5).collect();
        let column = |bits, values: &[i64]| MemoryColumn::typed(if bits == 32 { Type::Int32 } else { Type::Int64 }, values);
        let of = |calculate: &dyn Fn(i64, i64, i64) -> i64| MemoryColumn::int64(&(0..ROWS).map(|row| calculate(a[row], b[row], by[row])).collect::<Vec<_>>());
        let shifted_right = |a: i64, by: i64| a >> if (0..64).contains(&by) { by } else { 63 };
        // `None` if some of them get lost.
        let shifted_left = |a: i64, by: i64| i64::try_from((a as i128) << by.clamp(0, 63)).ok().filter(|_| a == 0 || (0..64).contains(&by));
        let texts = |of: &dyn Fn(i64) -> String| MemoryColumn::text(&a.iter().map(|a| Some(of(*a))).collect::<Vec<_>>());
        let columns = [
            ("hex", texts(&|a| format!("{a:x}"))), ("digits", texts(&|a| format!("{a:b}"))), ("a", column(left_bits, &a)), ("b", column(right_bits, &b)), ("n", MemoryColumn::typed(Type::Int32, &by)), ("wide_n", MemoryColumn::int64(&by)),
            ("bits_and", of(&|a, b, _| a & b)), ("bits_or", of(&|a, b, _| a | b)), ("bits_xor", of(&|a, b, _| a ^ b)), ("flipped", of(&|a, _, _| !a)),
            ("low", of(&|a, _, _| a & 1023)), ("picked", of(&|a, _, _| a & -8 | 5)), ("right_n", of(&|a, _, by| shifted_right(a, by))), ("right_7", of(&|a, _, _| a >> 7)),
            ("right_63", of(&|a, _, _| a >> 63)), ("fits", of(&|a, _, by| shifted_left(a, by).is_some() as i64)), ("left_n", of(&|a, _, by| shifted_left(a, by).unwrap_or(0))),
            ("few", of(&|a, _, _| a % 1000)), ("left_7", of(&|a, _, _| (a % 1000) << 7)),
            ("bits", of(&|a, _, _| if left_bits == 32 { (a as i32).count_ones() } else { a.count_ones() } as i64)),
        ];
        for condition in [
            "a & b = bits_and AND a | b = bits_or", "xor(a, b) = bits_xor AND a # b = bits_xor", "~a = flipped AND ~(~b) = b", "a & 1023 = low AND 1023 & a = low", "(a & -8) | 5 = picked", "a >> n = right_n",
            "a >> wide_n = right_n", "a >> 7 = right_7 AND a >> 63 = right_63 AND a >> 64 = right_63", "CASE WHEN fits = 1 THEN a << n = left_n ELSE true END",
            "CASE WHEN fits = 1 THEN a << wide_n ELSE 0 END = left_n", "few << 7 = left_7", "bit_count(a) = bits", "to_hex(a) = hex", "to_binary(a) = digits AND '<' || to_hex(a) || '>' = '<' || hex || '>'",
        ] {
            check_rows_and_batches(&columns, condition);
        }
    }
}

/// Which operator comes first, and single values. Some don't parse in DuckDB, and others are errors only there.
#[test]
fn operators_for_bits() {
    let queries = [
        "1 | 2 + 4", "6 & 3 + 1", "1 + 2 << 2", "1 | 2 & 4", "5 & 3 = 1", "1 | 6 << 1", "7 & 3 << 1", "~1 + 1", "~2 * 3", "- 5 & 3", "2 * 3 & 4", "16 >> 1 << 1 + 1", "'a' || 2 & 3", "4 & 4 IN (4)",
        "5 & 3 BETWEEN 0 AND 1", "8 - 1 << 1 | 1", "~5 & 3", "NOT 5 & 3 = 1", "5 & NULL", "~NULL::INTEGER", "1 << 40::BIGINT", "xor(5, 3)", "8 >> 100", "8 >> -1", "0 << 5", "bit_count(5)", "bit_count(-1)",
        "bit_count((-1)::BIGINT)", "bit_count(NULL::INTEGER)", "5 & 3 IS NULL", "lower(to_hex(255))", "lower(to_hex(-1))", "to_hex(0)", "to_binary(5)", "to_binary(-1)", "to_binary(0)", "lower(to_hex(18446744073709551615))", "to_hex(NULL::INTEGER)",
    ].map(|item| format!("SELECT {item}"));
    let engine = engine();
    for (sql, expected) in queries.iter().zip(expected("", &queries)) {
        check(sql, engine.query(sql), &expected);
    }
    let value = |sql: &str| engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")).rows.iter().next().unwrap().next().unwrap().map(|value| value.to_string());
    for (sql, expected) in [("1 << 31", "2147483648"), ("1 << 62", "4611686018427387904"), ("-1 << 63", "-9223372036854775808"), ("-1 << 1", "-2"), ("0 << 1000", "0"), ("0 << -1", "0"), ("-8 >> 100", "-1"), ("5 # 3", "6"), ("5 # 3 + 1", "1")] {
        assert_eq!(value(&format!("SELECT {sql}")).as_deref(), Some(expected), "{sql}");
    }
    for sql in ["1 << 63", "3 << 62", "1 << 64", "1 << -1", "5 << (60 + 1)"] {
        let result = engine.query(&format!("SELECT {sql}"));
        assert!(matches!(result, Err(Compiler(OutOfRange))), "{sql}: {result:?}");
    }
    for sql in ["1.5 & 3", "1 | 2.0", "true & false", "~1.5", "bit_count('a')", "1::DOUBLE << 2"] {
        let result = engine.query(&format!("SELECT {sql}"));
        assert!(matches!(result, Err(Compiler(Unsupported(_)))), "{sql}: {result:?}");
    }
}

/// They can go wrong in the same places as in DuckDB, and return the same everywhere else.
#[test]
fn casts_to_small_types() {
    let engine = engine();
    let types = ["TINYINT", "SMALLINT", "UTINYINT", "USMALLINT", "UINTEGER", "INT1", "INT2", "INT16", "SHORT", "UINT8", "UINT16", "UINT32", "INT32", "INT64"];
    let edges = [i8::MAX as i64, i16::MAX as i64, i32::MAX as i64, u8::MAX as i64, u16::MAX as i64, u32::MAX as i64];
    let whole = edges.into_iter().flat_map(|edge| [edge, edge + 1, -edge, -edge - 1, -edge - 2]).chain([0, -1, 7]).map(|number| number.to_string());
    let others = ["1.5", "-0.4", "-0.6", "127.5", "'7'", "' 7 '", "'x'", "'70000'", "'-1'", "2.5::DOUBLE", "255.5::DOUBLE", "'nan'::DOUBLE", "1e30", "true", "NULL"].map(String::from);
    let values: Vec<String> = whole.map(|number| format!("({number})")).chain(others).collect();
    let mut wrong = vec![];
    for ty in types {
        let queries: Vec<String> = values.iter().flat_map(|value| [format!("SELECT CAST({value} AS {ty})"), format!("SELECT TRY_CAST({value} AS {ty})"), format!("SELECT sum(x::{ty}) FROM (VALUES ({value}), (NULL)) AS t(x)")]).collect();
        for (sql, theirs) in queries.iter().zip(results("", &queries)) {
            match (engine.query(sql), theirs) {
                (Ok(ours), Ok(theirs)) => check_any_order(sql, &ours, &theirs),
                (Err(Compiler(NoResult(_) | NotConverted(_) | OutOfRange)), Err(_)) => {}
                (ours, theirs) => wrong.push(format!("{sql}: {:?}, and in DuckDB {theirs:?}", ours.map(|result| result.rows.iter().map(|row| format!("{:?}", row.collect::<Vec<_>>())).collect::<Vec<_>>()))),
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// In a table, where some rows don't fit.
#[test]
fn small_types_in_tables() {
    let mut engine: Engine = engine();
    let values: Vec<Option<i64>> = (0..5000).map(|row| (row % 13 > 0).then_some(row * 41 % 100_000 - 20_000)).collect();
    engine.add("t", runtime::MemoryTable::new(vec![("x".into(), MemoryColumn::nullable(Type::Int64, &values))]));
    let one = |sql: &str| engine.query(sql).map(|result| result.rows.iter().next().unwrap().next().unwrap().map(|value| value.to_string()));
    let of = |is_there: &dyn Fn(i64) -> bool| values.iter().flatten().copied().filter(|value| is_there(*value)).sum::<i64>().to_string();
    let fits = |value: i64| i16::try_from(value).is_ok();
    assert_eq!(one("SELECT sum(TRY_CAST(x AS SMALLINT)) FROM t").unwrap(), Some(of(&fits)));
    assert_eq!(one("SELECT sum(x::SMALLINT) FROM t WHERE x BETWEEN -32768 AND 32767").unwrap(), Some(of(&fits)));
    assert_eq!(one("SELECT sum(x::UINTEGER) FROM t WHERE x >= 0").unwrap(), Some(of(&|value| value >= 0)));
    for sql in ["SELECT sum(x::SMALLINT) FROM t", "SELECT sum(x::UINTEGER) FROM t", "SELECT count(*) FROM t WHERE x::UTINYINT > 5"] {
        let result = one(sql);
        assert!(matches!(result, Err(Compiler(NoResult(_)))), "{sql}: {result:?}");
    }
}

/// They are types of their own, also in lists, structs and files. The result of a calculation with two of them has the same type if all others agree on that.
#[test]
fn small_types() {
    let directory = Directory::new("small-types");
    let [path, other, ours, theirs] = ["t.parquet", "other.parquet", "ours.parquet", "theirs.parquet"].map(|name| directory.0.join(name));
    let table = "SELECT x::SMALLINT AS s, x::TINYINT AS b, (x + 200)::UTINYINT AS u, (x + 60000)::USMALLINT AS w, (x + 4000000000)::UINTEGER AS i, x::INTEGER AS n, x::BIGINT AS g, DATE '2024-01-01' AS d,
        [x::SMALLINT, NULL, 7::SMALLINT] AS l, [(x + 4000000000)::UINTEGER, 3::UINTEGER] AS li, {'a': x::SMALLINT, 'b': 'z', 'c': [x::TINYINT]} AS r, [{'a': x::SMALLINT, 'b': 1}] AS lr
        FROM (SELECT nullif(range - 50, 0) AS x FROM range(101))";
    duckdb(&format!("COPY ({table}) TO '{}';\nCOPY (SELECT 100000 AS s, 5::SMALLINT AS b, 7::UTINYINT AS u) TO '{}';\n", path.display(), other.display()));
    let setup = format!("CREATE VIEW t AS SELECT * FROM read_parquet('{}');\n", path.display());
    let mut engine = engine();
    engine.add("t", engine.open(&[&path]).unwrap());

    // The type is only written there where it's another one.
    let lines: Vec<(&str, Option<&str>)> = include_str!("small_integers.sql").lines().filter(|line| !line.starts_with("--")).map(|line| line.split_once(" -- ").map_or((line, None), |(value, ty)| (value, Some(ty)))).collect();
    let queries: Vec<String> = lines.iter().map(|(value, ty)| format!("SELECT {}, {value} FROM t", ty.map_or(format!("typeof({value})"), |ty| format!("'{ty}'")))).collect();
    let mut wrong = vec![];
    for ((value, _), expected) in lines.iter().zip(expected(&setup, &queries)) {
        let sql = format!("SELECT typeof({value}), {value} FROM t");
        let compare = || check(&sql, engine.query(&sql), &expected);
        if let Err(error) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(compare)) {
            wrong.push(format!("{value}: {}", error.downcast_ref::<String>().cloned().unwrap_or_default().chars().take(500).collect::<String>()));
        }
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));

    let one = |sql: &str| engine.query(sql).map(|result| result.rows.iter().next().unwrap().next().unwrap().map(|value| value.to_string()));
    for sql in [
        "32767::SMALLINT + 1::SMALLINT", "(-32768)::SMALLINT * (-1)::SMALLINT", "abs((-32768)::SMALLINT)", "-((-32768)::SMALLINT)", "100::TINYINT + 100::TINYINT", "16384::SMALLINT << 1::SMALLINT", "(-128)::TINYINT // (-1)::TINYINT",
        "sum(s * 1000::SMALLINT)", "sum(b * b)", "[40000, 1]::SMALLINT[]", "{'a': 300}::STRUCT(a UTINYINT)", "max(b * 3::TINYINT)",
    ] {
        let result = one(&format!("SELECT {sql} FROM t"));
        assert!(matches!(result, Err(Compiler(NoResult(_)))), "{sql}: {result:?}");
    }
    // Next to a larger one, and without a sign, there's more room.
    for (sql, expected) in [
        ("32767::SMALLINT + 1", "32768"), ("max(s * 1000)", "50000"), ("200::UTINYINT + 100::UTINYINT", "300"), ("1::UINTEGER - 2::UINTEGER", "-1"), ("-(5::UTINYINT)", "-5"), ("~5::UINTEGER", "-6"), ("sum(b * b::SMALLINT)", "85850"),
        ("4294967295::UINTEGER + 1::UINTEGER", "4294967296"), ("127::TINYINT + 1::SMALLINT", "128"), ("max(b::SMALLINT * 3::TINYINT)", "150"),
    ] {
        assert_eq!(one(&format!("SELECT {sql} FROM t")).unwrap().as_deref(), Some(expected), "{sql}");
    }

    let described = |engine: &Engine, sql: &str| engine.query(sql).unwrap().rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join(", ");
    assert_eq!(described(&engine, "DESCRIBE SELECT s, s + s AS t, u, i, l, r FROM t"), "s SMALLINT, t SMALLINT, u UTINYINT, i UINTEGER, l SMALLINT[], r STRUCT(a SMALLINT, b VARCHAR, c TINYINT[])");
    // The first file says what the types are. Values of a larger type are fine if they fit.
    engine.add("two", engine.open(&[&path, &other]).unwrap());
    assert_eq!(described(&engine, "SELECT typeof(max(b)), typeof(min(u)), max(b), min(u), count(*) FROM two"), "TINYINT UTINYINT 50 7 102");
    let error = engine.query("SELECT max(s) FROM two").map(|_| ()).unwrap_err().to_string();
    assert!(error.contains("`s` is SMALLINT in") && error.contains("and INTEGER in") && error.contains("a number doesn't fit in SMALLINT"), "{error}");

    // Both write the same schema and the same bounds.
    for version in ["v1", "v2"] {
        let copy = |path: &std::path::Path| format!("COPY (SELECT * EXCLUDE d FROM t) TO '{}' (FORMAT parquet, PARQUET_VERSION {version})", path.display());
        engine.query(&copy(&ours)).unwrap();
        let [ours, theirs] = [&ours, &theirs].map(|path| {
            let queries = [
                // We only say more about integers if they are small.
                format!("SELECT name, type, num_children, CASE WHEN converted_type NOT IN ('INT_32', 'INT_64') THEN converted_type END FROM parquet_schema('{}') OFFSET 1", path.display()),
                format!("SELECT column_name, column_type FROM (DESCRIBE SELECT * FROM '{}')", path.display()),
                format!("SELECT path_in_schema, type, stats_min_value, stats_max_value, stats_null_count FROM parquet_metadata('{}')", path.display()),
                format!("SELECT * FROM '{}'", path.display()),
            ];
            expected(&format!("{setup}{};\n", copy(&theirs)), &queries)
        });
        for (ours, theirs) in ours.iter().zip(&theirs) {
            assert_eq!(ours, theirs, "{version}");
        }
    }
}

/// Those with 64 bits and no sign are stored as other numbers, so everything that isn't just about their order has to know that.
#[test]
fn unsigned_integers() {
    let directory = Directory::new("unsigned-integers");
    let path = directory.0.join("t.parquet");
    let table = "SELECT range AS id,
        CASE WHEN range % 11 = 0 THEN NULL WHEN range % 7 = 0 THEN 18446744073709551615::UBIGINT - (range % 5)::UBIGINT WHEN range % 7 = 1 THEN 9223372036854775807::UBIGINT + (range % 3)::UBIGINT WHEN range % 7 = 2 THEN range % 4 ELSE hash(range) END::UBIGINT AS u,
        (hash(range, 1) % 1000000007)::UBIGINT AS small, CASE WHEN range % 13 = 0 THEN NULL ELSE hash(range, 2) % 4294967296 END::UINTEGER AS w, (hash(range, 3) % 200)::UTINYINT AS tiny,
        CASE range % 5 WHEN 0 THEN -5 WHEN 1 THEN 9223372036854775807 WHEN 2 THEN range % 4 WHEN 3 THEN -9223372036854775808 ELSE (hash(range, 4) % 1000000007)::BIGINT - 500000000 END::BIGINT AS b,
        (hash(range, 5) % 100)::INTEGER AS n, (hash(range) % 1000)::DOUBLE / 7 AS f, hash(range % 50) AS few
        FROM range(20000)";
    duckdb(&format!("COPY ({table}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", path.display()));
    let setup = format!("CREATE VIEW t AS SELECT * FROM read_parquet('{}');\n", path.display());
    let queries: Vec<&str> = include_str!("unsigned.sql").lines().filter(|line| !line.starts_with("--")).collect();
    let (ours, theirs): (Vec<&str>, Vec<String>) = queries.iter().map(|line| line.split_once(" -- DuckDB: ").map_or((*line, line.to_string()), |(ours, theirs)| (ours, theirs.to_string()))).unzip();
    let expected = results(&setup, &theirs);
    let mut wrong = vec![];
    for (name, mut engine) in grouping_engines() {
        let t = engine.open(&[&path]).unwrap();
        engine.add("t", t);
        for (sql, expected) in ours.iter().zip(&expected) {
            let compare = || match (engine.query(sql), expected) {
                (Ok(ours), Ok(expected)) => check_any_order(sql, &ours, expected),
                (Err(Compiler(NoResult(_) | NotConverted(_) | OutOfRange | Unsupported(_))), Err(_)) => {}
                (ours, theirs) => panic!("ours: {:?}, DuckDB: {:?}", ours.err().map(|error| error.to_string()), theirs.as_ref().err()),
            };
            if let Err(error) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(compare)) {
                wrong.push(format!("{name}, {sql}: {}", error.downcast_ref::<String>().cloned().unwrap_or_default().chars().take(700).collect::<String>()));
            }
        }
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// The result is only a large number if it has to be, so the usual case is as fast as for others.
#[test]
fn unsigned_integers_only_need_128_bits_if_they_are_large() {
    let mut engine = make_engine(runtime::Options { record: true, ..options() });
    // Given what's stored, which is 2^63 smaller.
    let column = |of: fn(i64) -> i64| MemoryColumn::typed(Type::UInt64, &(0..5000).map(of).collect::<Vec<_>>());
    engine.add("t", runtime::MemoryTable::new(vec![("small".into(), column(|row| i64::MIN + row * 1000)), ("large".into(), column(|row| i64::MAX - row))]));
    let has_large = |sql: &str| {
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        (result.record.iter().any(|note| note.text.contains("128 bits")), result.rows.iter().next().unwrap().next().unwrap().map(|value| value.to_string()))
    };
    assert_eq!(has_large("SELECT sum(small) FROM t"), (false, Some("12497500000".into())));
    assert_eq!(has_large("SELECT sum(small - 7) FROM t WHERE small + 1 > 5"), (false, Some("12497465007".into())));
    assert_eq!(has_large("SELECT max(small) - 5000000 FROM t"), (false, Some("-1000".into())));
    assert_eq!(has_large("SELECT sum(large) FROM t"), (true, Some("92233720368547745577500".into())));
}

/// No digit gets lost if a column has numbers from 2^63 on, as long as none of them are negative. In a file, they can also come after the sample.
#[test]
fn unsigned_integers_in_lines() {
    let directory = Directory::new("unsigned-lines");
    let numbers = |has_negative: bool, seed: u64| {
        let mut random = Random(seed);
        let mut number = move |row: usize| match row % 5 {
            0 => (u64::MAX - random.below(1000) as u64).to_string(),
            1 => (i64::MAX as u64 + random.below(3) as u64).to_string(),
            2 if has_negative => (-(random.below(1000) as i64)).to_string(),
            2 => String::new(),
            _ => (random.next() >> random.below(64)).to_string(),
        };
        (0..3000).map(move |row| number(row)).collect::<Vec<_>>()
    };
    let (large, mixed) = (numbers(false, 1), numbers(true, 2));
    let path = directory.0.join("t.csv");
    let lines: Vec<String> = large.iter().zip(&mixed).enumerate().map(|(row, (large, mixed))| format!("{row},{large},{mixed}\n")).collect();
    let csv = format!("id,large,mixed\n{}", lines.concat());
    std::fs::write(&path, &csv).unwrap();
    let value = |text: &str| if text.is_empty() { "null".to_string() } else { text.to_string() };
    let lines: Vec<String> = large.iter().zip(&mixed).enumerate().map(|(row, (large, mixed))| format!("{{\"id\": {row}, \"large\": {}, \"mixed\": {}}}\n", value(large), value(mixed))).collect();
    let setup = format!("CREATE VIEW t AS SELECT id, large::UBIGINT AS large, mixed::DOUBLE AS mixed FROM read_csv('{}', all_varchar = true);\n", path.display()).replace("SELECT id,", "SELECT id::BIGINT AS id,");
    let queries = ["SELECT id, large, mixed FROM t ORDER BY id", "SELECT count(*), count(large), min(large), max(large), sum(large) FROM t", "SELECT id FROM t WHERE large > 18446744073709551000", "SELECT large, count(*) FROM t GROUP BY large"].map(String::from);
    let expected = expected(&setup, &queries);
    for (format, file) in [(LineFormat::Csv { delimiter: None }, csv), (LineFormat::Json, lines.concat())] {
        let mut engine = engine();
        engine.add("t", open(&engine, format, &[file], false).unwrap());
        for (sql, expected) in queries.iter().zip(&expected) {
            check(sql, engine.query(sql), expected);
        }
    }
    // The sample has only seen others.
    let mut engine = engine();
    engine.add("t", open(&engine, LineFormat::Csv { delimiter: None }, &[format!("x\n18446744073709551615\n{}-5\n", "7\n".repeat(5000))], false).unwrap());
    let error = engine.query("SELECT sum(x) FROM t").unwrap_err().to_string();
    assert!(error.contains("whole numbers that aren't negative"), "{error}");
}
