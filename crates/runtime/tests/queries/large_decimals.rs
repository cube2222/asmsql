//! Decimals that need more than 64 bits.

use crate::{common::*, conveniences::{check_errors_of, rows}, memory::table};
use compiler::large;
use runtime::{Engine, MemoryColumn, MemoryTable, Type};

/// Numbers with up to 18 digits, of which some are as large as possible, in groups `k`.
fn columns(rows: usize, random: &mut Random) -> Vec<TestColumn> {
    let most = 999_999_999_999_999_999;
    let large = (0..rows).map(|_| (random.below(20) > 0).then(|| if random.below(4) == 0 { *random.pick(&[most, -most, most - 1, 1, 0]) } else { random.next() as i64 % most })).collect();
    let positive = (0..rows).map(|_| Some(most - random.below(1000) as i64)).collect();
    let small = (0..rows).map(|_| Some(random.below(2_000_000) as i64 - 1_000_000)).collect();
    let column = |name: &str, ty, values: Vec<Option<i64>>| TestColumn::new(name, ty, values, true);
    vec![
        column("k", Type::Int32, (0..rows).map(|_| Some(random.below(7) as i64)).collect()),
        column("d", Type::Decimal { digits: 18, scale: 2 }, large),
        column("p", Type::Decimal { digits: 18, scale: 4 }, positive),
        column("s", Type::Decimal { digits: 9, scale: 3 }, small),
    ]
}

const QUERIES: &[&str] = &[
    "SELECT sum(d), sum(p), sum(s), avg(p), count(*) FROM t",
    "SELECT k, sum(d), sum(p), avg(d) FROM t GROUP BY k",
    "SELECT k, sum(p) FROM t GROUP BY k ORDER BY sum(p) DESC",
    "SELECT k, sum(d) AS total FROM t GROUP BY k ORDER BY total, k LIMIT 3",
    "SELECT sum(p) FROM t WHERE k > 100",
    "SELECT k, sum(p) FILTER (WHERE d > 0) FROM t GROUP BY k",
    "SELECT sum(DISTINCT p), sum(DISTINCT d) FROM t",
    "SELECT k, sum(DISTINCT p) FROM t GROUP BY k",
    "SELECT k, d > 0, sum(p) FROM t GROUP BY GROUPING SETS ((k), (d > 0), ())",
    // Passed on by other queries.
    "SELECT a.k, a.total, b.total FROM (SELECT k, sum(p) AS total FROM t GROUP BY k) a LEFT JOIN (SELECT k, sum(d) AS total FROM t WHERE k < 4 GROUP BY k) b ON a.k = b.k",
    "SELECT max(total), min(total), count(total), count(*) FROM (SELECT k, sum(d) AS total FROM t GROUP BY k)",
    "WITH w AS (SELECT k, sum(p) AS total FROM t GROUP BY k) SELECT a.k, b.total FROM w a JOIN w b ON a.k = b.k + 1 ORDER BY b.total",
    "SELECT total, count(*) FROM (SELECT k % 2, sum(p) AS total FROM t GROUP BY 1) GROUP BY total",
    "SELECT (SELECT sum(p) FROM t), k FROM t WHERE k = 1 LIMIT 1",
    "SELECT k, sum(s) FROM t GROUP BY k HAVING sum(s) < (SELECT sum(p) FROM t)",
    "SELECT k, sum(s) FROM t GROUP BY k HAVING sum(s) * 10 > (SELECT -sum(p) FROM t)",
    // Calculations.
    "SELECT sum(p) * 2, sum(p) + sum(d), sum(p) - sum(d), sum(s) - sum(p), sum(p) * 0.001 FROM t",
    "SELECT k, sum(p) * 3 - sum(s) FROM t GROUP BY k ORDER BY 2",
    "SELECT sum(p)::DOUBLE, sum(p) / 7, sum(d) / count(*), sum(p) IS NULL FROM t",
    "SELECT k, CASE WHEN k > 2 THEN sum(p) ELSE -sum(p) END, CASE WHEN k > 3 THEN sum(d) END FROM t GROUP BY k",
    "SELECT k, coalesce(sum(d), 0) FROM t GROUP BY k",
    "SELECT k FROM t GROUP BY k HAVING sum(p) > sum(d)",
    "SELECT k, sum(p) > 5, sum(p) = sum(p) FROM t GROUP BY k",
];

/// Also with groups in all kinds of ways, and with 128 bits for everything.
#[test]
fn sums() {
    for (seed, rows) in [(1, 5000), (2, 40), (3, 1)] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("large-decimals-{seed}"));
        let columns = columns(rows, &mut random);
        let queries: Vec<String> = QUERIES.iter().map(|query| query.to_string()).collect();
        let expected = expected(&create_table(&columns, &directory.0), &queries);
        for (name, mut engine) in all_grouping_engines() {
            engine.add("t", table(&columns));
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query}, {rows} rows, {name}"), engine.query(query), expected);
            }
        }
    }
}

/// The largest sums that fit in 64 bits, and the smallest ones that don't.
#[test]
fn around_64_bits() {
    let half = i64::MAX / 2;
    for (values, expected) in [
        (vec![half, half, 1], "9223372036854775807"),
        (vec![half, half, 2], "9223372036854775808"),
        (vec![-half, -half, -2], "-9223372036854775808"),
        (vec![-half, -half, -3], "-9223372036854775809"),
        (vec![i64::MAX; 5], "46116860184273879035"),
        (vec![i64::MIN + 1; 5], "-46116860184273879035"),
    ] {
        for mut engine in [engine(), with_large_decimals()] {
            engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::typed(Type::Decimal { digits: 38, scale: 0 }, &values))]));
            for sql in ["SELECT sum(x) FROM t", "SELECT sum(x) FROM t GROUP BY x IS NULL", "SELECT sum(x + 1) - count(*) FROM t"] {
                assert_eq!(rows(&engine, sql).unwrap().1, [expected], "{sql} of {values:?}");
            }
        }
    }
}

/// A join can return more rows than each of its tables has. Then the query runs again.
#[test]
fn more_rows_than_expected() {
    let mut engine = Engine::new(runtime::Options { record: true, ..options() });
    let values = vec![9_000_000_000_000_000i64; 1000];
    engine.add("t", MemoryTable::new(vec![("k".into(), MemoryColumn::int32(&[1; 1000])), ("x".into(), MemoryColumn::typed(Type::Decimal { digits: 16, scale: 0 }, &values))]));
    let result = engine.query("SELECT sum(a.x) FROM t a JOIN t b ON a.k = b.k JOIN (SELECT 1 AS k FROM t LIMIT 3) c ON a.k = c.k").unwrap();
    assert!(result.record.iter().any(|note| note.text.contains("It runs again with 128 bits")), "{:?}", result.record);
    let row: Vec<String> = result.rows.iter().next().unwrap().map(|value| value.unwrap().to_string()).collect();
    assert_eq!(row, [(9_000_000_000_000_000i128 * 3_000_000).to_string()]);
    assert_eq!(large::from_bytes(&large::to_bytes(9_000_000_000_000_000i128 * 3_000_000)), 9_000_000_000_000_000i128 * 3_000_000);
}

/// Decimals only have 128 bits if they could need them: a total of 9 * 10^17 fits in 64 bits, but ten or a thousand of them don't.
#[test]
fn only_where_needed() {
    let mut engine = Engine::new(runtime::Options { record: true, ..options() });
    let keys: Vec<i32> = (0..1000).map(|i| i % 100).collect();
    engine.add("t", MemoryTable::new(vec![("k".into(), MemoryColumn::int32(&keys)), ("x".into(), MemoryColumn::typed(Type::Decimal { digits: 16, scale: 0 }, &[900_000_000_000_000; 1000]))]));
    let sums = "(SELECT k, sum(x) AS s FROM t GROUP BY k)";
    for (sql, is_large) in [
        ("SELECT sum(x) FROM t", false),
        ("SELECT sum(x) * 10 FROM t", false),
        ("SELECT sum(x) * 11 FROM t", true),
        // Each row counts once, however often it's added up.
        (&format!("SELECT sum(s), max(s) FROM {sums}"), false),
        (&format!("SELECT k % 2, sum(s) FROM {sums} GROUP BY 1"), false),
        (&format!("SELECT k % 2, sum(s) FROM (SELECT * FROM {sums} UNION ALL SELECT * FROM {sums} UNION ALL SELECT * FROM {sums}) GROUP BY 1"), false),
        ("SELECT k, sum(x) FROM t GROUP BY GROUPING SETS ((k), ())", false),
        ("SELECT sum(s) FROM (SELECT k, sum(x) AS s FROM t GROUP BY GROUPING SETS ((k), (), (), (), (), (), (), (), (), (), ()))", true),
        // The sum of larger values isn't possible yet, but a larger sum of these is.
        (&format!("SELECT sum(s * 11) FROM {sums}"), true),
    ] {
        let result = engine.query(sql).unwrap();
        let notes: Vec<&str> = result.record.iter().map(|note| &note.text[..]).filter(|note| note.contains("128 bits")).collect();
        assert_eq!(!notes.is_empty(), is_large, "{sql}: {notes:?}");
        assert!(notes.iter().all(|note| !note.contains("isn't possible")), "{sql}: {notes:?}");
    }
    for (sql, is_large) in [("SELECT sum(x * 5) FROM t", false), ("SELECT sum(x * 50) FROM t", true)] {
        let plan = rows(&engine, &format!("EXPLAIN {sql}")).unwrap().1.join("\n");
        assert_eq!(plan.contains("with 128 bits"), is_large, "{plan}");
    }
}

/// Sums around the limits of 64 bits, or far beyond them, in groups `k`. The `w` have 64 bits, but a type that could also have more, and go up to the limits as well.
fn totals_around_limits(random: &mut Random) -> (Vec<TestColumn>, Vec<i128>) {
    let limit = i64::MAX as i128;
    let (mut keys, mut parts, mut totals) = (vec![], vec![], vec![]);
    for key in 0..12 {
        let size = *random.pick(&[limit, limit, limit + 1, 2 * limit, 5 * limit, limit / 10, limit / 1000]) + random.below(5) as i128 - 2;
        let total = if random.below(2) == 0 { size } else { -size };
        totals.push(total);
        let mut left = total;
        while left != 0 {
            let part = left.clamp(-999_999_999_999_999_999, 999_999_999_999_999_999);
            left -= part;
            keys.push(Some(key));
            parts.push(Some(part as i64));
        }
    }
    let near = |_| Some(if random.below(3) == 0 { *random.pick(&[i64::MAX, i64::MAX - 1, -i64::MAX, 0]) } else { random.next() as i64 % 1_000_000 });
    let wide = (0..keys.len()).map(near).collect();
    let column = |name: &str, ty, values: Vec<Option<i64>>| TestColumn::new(name, ty, values, true);
    (vec![column("k", Type::Int32, keys), column("p", Type::Decimal { digits: 18, scale: 2 }, parts), column("w", Type::Decimal { digits: 38, scale: 2 }, wide)], totals)
}

/// The front end used to replace a constant that doesn't fit in 64 bits by the last number that does. The bounds of `round` made the same mistake.
#[test]
fn constants_beyond_64_bits() {
    for mut engine in [engine(), with_large_decimals()] {
        engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::typed(Type::Decimal { digits: 18, scale: 4 }, &[999_999_999_999_999_999; 300]))]));
        for (condition, expected) in [
            ("BETWEEN 0 AND 100000000000000000", "true"),
            ("< 100000000000000000", "true"),
            ("> 100000000000000000", "false"),
            ("= 100000000000000000", "false"),
            ("<> 100000000000000000", "true"),
            ("> 922337203685477.5807", "true"),
            ("<= 922337203685477.5807", "false"),
            (">= 922337203685477.5807", "true"),
            ("- 1000 > 922337203685477", "true"),
            ("IN (29999999999999999.97, 100000000000000000)", "true"),
            ("NOT IN (1, 100000000000000000)", "true"),
            ("< (SELECT sum(x) + 0.0001 FROM t)", "true"),
            ("= (SELECT sum(x) * 1.00 FROM t)", "true"),
            ("> 1e15", "true"),
            ("> 1e17", "false"),
            ("::DOUBLE / 10 > 1e14", "true"),
        ] {
            assert_eq!(rows(&engine, &format!("SELECT sum(x) {condition} FROM t")).unwrap().1, [expected], "{condition}");
            assert_eq!(rows(&engine, &format!("SELECT count(*) FROM t HAVING sum(x) {condition}")).unwrap().1.len(), (expected == "true") as usize, "{condition}");
        }
        // These aren't possible yet, but they were false before anything was calculated.
        for sql in ["SELECT round(sum(x), 1) > 1000000000000000 FROM t", "SELECT 1 FROM t HAVING round(sum(x), 1) > 1000000000000000"] {
            assert!(!matches!(rows(&engine, sql), Ok((_, rows)) if rows.is_empty() || rows == ["false"]), "{sql}");
        }
    }
}

/// Comparing large values with constants around the same limits, which the front end decides as far as possible. Whatever fails has to be something that isn't possible yet.
#[test]
fn comparisons() {
    let (mut count, mut failed) = (0, 0);
    for seed in 0..6 {
        let mut random = Random(seed);
        let (columns, totals) = totals_around_limits(&mut random);
        let constant = |random: &mut Random| {
            // As it's stored with two digits after the point, and then written with another number of them.
            let near = *random.pick(&totals) + *random.pick(&[-100, -1, 0, 0, 1, 100]);
            let whole = near / 100;
            match random.below(9) {
                0 => format!("{whole}"),
                1 => format!("{}.{}", whole / 1000, random.below(10)),
                2 => format!("{}.{:02}", whole / 100, random.below(100)),
                3 => "0.00001".into(),
                4 => format!("{whole}::BIGINT"),
                5 => format!("{whole}e0"),
                6 => format!("(SELECT sum(p) FROM t WHERE k = {})", random.below(12)),
                7 => format!("(SELECT sum(p) * {} FROM t WHERE k = {})", random.pick(&["0.1", "0.5", "1.000", "10"]), random.below(12)),
                _ => format!("{}", if random.below(2) == 0 { whole * 100 } else { -whole }),
            }
        };
        let mut queries = vec![];
        for _ in 0..120 {
            let random = &mut random;
            let sum = "sum(p)";
            let value = match random.below(12) {
                0 => format!("-{sum}"),
                1 => format!("abs({sum})"),
                2 => format!("{sum} * {}", random.pick(&["3", "0.5", "-1"])),
                3 => format!("{sum} {} {}", random.pick(&["+", "-"]), random.pick(&["1000", "0.5", "count(*)"])),
                4 => format!("round({sum}, {})", random.pick(&["1", "0", "-2"])),
                5 => format!("{sum}::{}", random.pick(&["DOUBLE", "BIGINT", "DECIMAL(38, 4)", "DECIMAL(38, 1)", "DECIMAL(12, 2)"])),
                6 => "max(w)".into(),
                7 => "sum(w)".into(),
                _ => sum.to_string(),
            };
            let op = *random.pick(&["=", "<>", "<", "<=", ">", ">="]);
            // With a float among several constants, DuckDB makes floats of all of them.
            let exact = |random: &mut Random| std::iter::repeat_with(|| constant(random)).find(|constant| !constant.ends_with("e0")).unwrap();
            let (any, a, b, c) = (constant(random), exact(random), exact(random), exact(random));
            let condition = match random.below(7) {
                0 => format!("{any} {op} {value}"),
                1 => format!("{value} BETWEEN {a} AND {b}"),
                2 => format!("{value} NOT IN ({a}, {b}, {c})"),
                3 => format!("CASE {value} WHEN {a} THEN true WHEN {b} THEN false ELSE k > 5 END"),
                4 => format!("NOT ({value} {op} {a} OR {value} > {b})"),
                _ => format!("{value} {op} {any}"),
            };
            queries.push(match random.below(6) {
                0 => format!("SELECT k, {condition} FROM t GROUP BY k"),
                1 => format!("SELECT k FROM (SELECT k, sum(p) AS s, max(w) AS m FROM t GROUP BY k) WHERE {}", condition.replace("sum(p)", "s").replace("max(w)", "m").replace("sum(w)", "m").replace("count(*)", "k").replace("SELECT s", "SELECT sum(p)")),
                2 => format!("SELECT count(*) FROM t WHERE {}", condition.replace("sum(p) FROM", "sum(q) FROM").replace("sum(p) *", "sum(q) *").replace("sum(p)", "w").replace("sum(w)", "w").replace("max(w)", "w").replace("count(*)", "k").replace("sum(q)", "sum(p)")),
                3 => format!("SELECT a.k, b.k FROM (SELECT k, {value} AS v FROM t GROUP BY k) a JOIN (SELECT k, {} AS v FROM t GROUP BY k) b ON a.v {op} b.v", random.pick(&["sum(p)", "-sum(p)", "max(w)"])),
                _ => format!("SELECT k FROM t GROUP BY k HAVING {condition}"),
            });
        }
        let directory = Directory::new(&format!("large-decimals-comparisons-{seed}"));
        let expected = results(&create_table(&columns, &directory.0), &queries);
        for (name, mut engine) in [("default", engine()), ("only large decimals", with_large_decimals())] {
            engine.add("t", table(&columns));
            for (query, expected) in queries.iter().zip(&expected) {
                let name = format!("{query}, seed {seed}, {name}");
                count += 1;
                match (engine.query(query), expected) {
                    (Ok(ours), Ok(expected)) => check(&name, Ok(ours), expected),
                    // DuckDB can't have more than 38 digits either, also in between.
                    (Ok(_), Err(error)) => assert!(error.contains("Out of Range") || error.contains("Conversion Error"), "{name}: {error}"),
                    (Err(runtime::Error::Compiler(compiler::Error::OutOfRange | compiler::Error::SumOverflow | compiler::Error::Unsupported(_))), Err(_)) => count -= 1,
                    (Err(runtime::Error::Compiler(error @ (compiler::Error::OutOfRange | compiler::Error::SumOverflow | compiler::Error::Unsupported(_)))), _) => {
                        println!("{name}: {error}");
                        failed += 1;
                    }
                    (Err(error), _) => panic!("{name}: {error}"),
                }
            }
        }
    }
    println!("{failed} of {count} aren't possible yet");
    assert!(failed * 3 < count, "{failed} of {count} aren't possible yet");
}

/// What isn't possible yet is an error, and never a wrong result. Whole numbers stay at 64 bits.
#[test]
fn errors() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::typed(Type::Decimal { digits: 18, scale: 0 }, &[999_999_999_999_999_999; 20])), ("n".into(), MemoryColumn::int64(&[i64::MAX; 20]))]));
    check_errors_of(&engine, &[
        ("SELECT sum(n) FROM t", "doesn't fit in 64 bits"),
        ("SELECT sum(sum(x)) OVER () FROM t", "doesn't fit in 64 bits"),
        ("SELECT round(sum(x), -2) FROM t", "doesn't fit in 64 bits"),
        // The sum has 128 bits right away, but what it adds up can't yet.
        ("SELECT sum(x * 100) FROM t", "out of range"),
        ("SELECT n, sum(x * 100) FROM t GROUP BY n", "out of range"),
        ("SELECT sum(x) * sum(x) FROM t", "more than 38 digits"),
        ("SELECT sum(x) * sum(x) * 0 FROM t", "more than 38 digits"),
    ]);
}
