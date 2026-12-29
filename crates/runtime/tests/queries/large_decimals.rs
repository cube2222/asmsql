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
    // Rounding, casts and so on.
    "SELECT k, round(sum(p), 1), round(sum(d), 0), round(-sum(p), -3), round(sum(d), -12) FROM t GROUP BY k",
    "SELECT k, floor(sum(d)), ceil(sum(d)), trunc(sum(d)), trunc(-sum(p), 2), abs(sum(d)), -sum(p) FROM t GROUP BY k",
    "SELECT k, sum(p)::DECIMAL(38, 8), sum(p)::DECIMAL(38, 1), sum(p)::DECIMAL(25, 2), sum(d)::VARCHAR, '<' || sum(p) || '>' FROM t GROUP BY k",
    "SELECT k, sum(s)::DECIMAL(18, 1), sum(s)::BIGINT, sum(s)::INTEGER, sum(p)::FLOAT, sum(p)::BOOLEAN FROM t GROUP BY k",
    "SELECT k, sum(p) % 7, sum(d) % 0.03, sum(d) % (sum(d) - 1) FROM t GROUP BY k",
    "SELECT k, greatest(sum(p), -sum(p)), least(sum(p), 5), nullif(sum(p), sum(p)), sign(sum(d)) FROM t GROUP BY k",
    "SELECT k, sum(p) IN (1, 2.5, 3) FROM t GROUP BY k",
    // Sums of sums, averages, and other aggregates of large values.
    "SELECT sum(total), avg(total), max(total) - min(total), count(DISTINCT total) FROM (SELECT k, d > 0 AS b, sum(p) AS total FROM t GROUP BY ALL)",
    "SELECT b, sum(total), avg(total) FROM (SELECT k, d > 0 AS b, sum(p) AS total FROM t GROUP BY ALL) GROUP BY b",
    "SELECT b, sum(total) FILTER (WHERE k > 3), avg(total * 2), sum(total - 1), sum(other) FROM (SELECT k, d > 0 AS b, sum(p) AS total, sum(s) AS other FROM t GROUP BY ALL) GROUP BY b",
    "SELECT b, k, sum(total), avg(total) FROM (SELECT k, d > 0 AS b, sum(p) AS total FROM t GROUP BY ALL) GROUP BY ROLLUP (b, k)",
    "SELECT arg_max(k, total), arg_max(total, k), median(k) FROM (SELECT k, sum(p) AS total FROM t GROUP BY k)",
    "SELECT stddev(total), regr_count(total, k) FROM (SELECT k, sum(p) AS total FROM t GROUP BY k)",
    "SELECT string_agg(total, '/' ORDER BY k) FROM (SELECT k, sum(p) AS total FROM t GROUP BY k)",
    // Windows.
    "SELECT k, sum(sum(p)) OVER () FROM t GROUP BY k",
    "SELECT k, sum(sum(p)) OVER (ORDER BY k), avg(sum(p)) OVER (ORDER BY k) FROM t GROUP BY k",
    "SELECT k, sum(p) * 100.0 / sum(sum(p)) OVER () FROM t GROUP BY k",
    "SELECT k, b, sum(x) OVER (PARTITION BY k ORDER BY b), max(x) OVER (PARTITION BY k), min(y) OVER (ORDER BY k, b ROWS 2 PRECEDING) FROM (SELECT k, d > 0 AS b, sum(p) AS x, sum(d) AS y FROM t GROUP BY ALL)",
    "SELECT k, sum(sum(p)) OVER (ORDER BY k ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW), avg(sum(d)) OVER (ORDER BY k ROWS 1 PRECEDING) FROM t GROUP BY k",
    "SELECT k, lag(sum(p)) OVER (ORDER BY k), lead(sum(p), 1, 0) OVER (ORDER BY k), first_value(sum(p)) OVER (ORDER BY k), sum(p) - lag(sum(p)) OVER (ORDER BY k) FROM t GROUP BY k",
    "SELECT k, rank() OVER (ORDER BY sum(p) DESC), row_number() OVER (ORDER BY sum(d), k) FROM t GROUP BY k",
    "SELECT DISTINCT k, sum(p) OVER (PARTITION BY k), sum(p) OVER () * 2, count(p) OVER (PARTITION BY k) FROM t",
    "SELECT k, total FROM (SELECT k, sum(p) AS total, sum(sum(p)) OVER () AS everything FROM t GROUP BY k) WHERE total > everything * 0.1",
    // Small and large ones in the same column.
    "SELECT k, sum(p) FROM t GROUP BY k UNION ALL SELECT k, sum(s::DECIMAL(18, 4)) FROM t GROUP BY k UNION ALL SELECT k, s::DECIMAL(18, 4) FROM t WHERE k = 2",
    "SELECT sum(x), min(x), max(x), count(*) FROM (SELECT sum(p) AS x FROM t GROUP BY k UNION ALL SELECT s FROM t)",
    "SELECT sum(p) FROM t GROUP BY k UNION SELECT sum(s::DECIMAL(18, 4)) FROM t GROUP BY k UNION SELECT NULL",
    "SELECT k, sum(p) FROM t GROUP BY k EXCEPT SELECT k, sum(p) FROM t WHERE k > 2 GROUP BY k",
    "SELECT k, upper(sum(p)::VARCHAR || 'x') FROM t GROUP BY k QUALIFY sum(sum(p)) OVER (ORDER BY k) * 2 > sum(p) + 1",
    "SELECT k, sum(sum(p)) OVER (ORDER BY k) * 2 FROM t GROUP BY k ORDER BY 2 DESC LIMIT 3",
    "SELECT k, sum(p) FROM t GROUP BY k INTERSECT SELECT k, sum(p) FROM t WHERE k > 2 GROUP BY k",
    "SELECT a.k, a.total FROM (SELECT k, sum(p) AS total FROM t GROUP BY k) a JOIN (SELECT k, max(total) OVER () AS total FROM (SELECT k, sum(p) AS total FROM t GROUP BY k)) b ON a.total = b.total",
    // Values of subqueries, which the front end only knows as constants.
    "SELECT (SELECT sum(p) FROM t), (SELECT sum(p) FROM t) + 1, (SELECT sum(p) FROM t) / 3, -(SELECT sum(p) FROM t), round((SELECT sum(p) FROM t), 1)",
    "SELECT k, s * (SELECT sum(p) FROM t) FROM t WHERE k = 1 AND abs(s) < 100000",
    "SELECT '<' || (SELECT sum(p) FROM t) || '>', (SELECT sum(p) FROM t)::VARCHAR, greatest((SELECT sum(p) FROM t), 1), (SELECT sum(p) FROM t) IN (1, 2), k FROM t WHERE k = 1 LIMIT 1",
    "SELECT * FROM (VALUES (1, (SELECT sum(p) FROM t)), (2, 3.5), (3, NULL)) v(a, b)",
    "SELECT total, unnest([k, 1]) FROM (SELECT k, sum(p) AS total FROM t GROUP BY k)",
    "SELECT k, sum(p) / (SELECT sum(p) FROM t), sum(p) - (SELECT sum(p) FROM t) FROM t GROUP BY k",
    "SELECT sum(s + (SELECT sum(p) FROM t)), avg(s + (SELECT sum(p) FROM t)) FROM t",
    "SELECT k, coalesce(CASE WHEN k = 1 THEN s END, (SELECT sum(p) FROM t)) FROM t WHERE k < 3",
    "SELECT k, sum(p) FROM t GROUP BY k HAVING sum(p) IN (SELECT sum(p) FROM t WHERE k > 3 GROUP BY k)",
    "SELECT k, (SELECT sum(b.p) FROM t b WHERE b.k = a.k) FROM t a WHERE a.k < 2",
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

/// Something is calculated from a sum before it's divided, and the number of different values is known well enough.
#[test]
fn calculated_from_sums() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::typed(Type::Decimal { digits: 38, scale: 0 }, &[i64::MAX; 5]))]));
    for (value, expected) in [
        ("(sum(x) - 1) / count(*)", "9.223372036854776e+18"),
        ("(sum(x) + sum(x)) / 10", "9.223372036854776e+18"),
        ("count(DISTINCT x) * 9000000000000000000::DECIMAL(38, 0) * 2", "18000000000000000000"),
        ("sum(DISTINCT x) - count(DISTINCT x) * (-9223372036854775808)::DECIMAL(38, 0)", "18446744073709551615"),
    ] {
        assert_eq!(rows(&engine, &format!("SELECT {value} FROM t")).unwrap().1, [expected], "{value}");
    }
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
        // Its bounds ended too early.
        assert_eq!(rows(&engine, "SELECT round(sum(x), 1) > 1000000000000000 FROM t").unwrap().1, ["true"]);
    }
}

/// Comparing large values with constants around the same limits, which the front end decides as far as possible.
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
                    (Err(runtime::Error::Compiler(_)), Err(_)) => count -= 1,
                    // DuckDB doesn't calculate anything if the start of a range is after its end.
                    (Err(runtime::Error::Compiler(compiler::Error::OutOfRange | compiler::Error::NoResult(_))), Ok(_)) if query.contains("BETWEEN") && ["BIGINT", "DECIMAL(12, 2)"].iter().any(|ty| query.contains(ty)) => count -= 1,
                    (Err(runtime::Error::Compiler(error)), _) => {
                        println!("{name}: {error}");
                        failed += 1;
                    }
                    (Err(error), _) => panic!("{name}: {error}"),
                }
            }
        }
    }
    assert!(failed == 0, "{failed} of {count} queries fail, but not in DuckDB");
}

/// What isn't possible yet is an error, and never a wrong result. Whole numbers stay at 64 bits.
#[test]
fn errors() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::typed(Type::Decimal { digits: 18, scale: 0 }, &[999_999_999_999_999_999; 20])), ("n".into(), MemoryColumn::int64(&[i64::MAX; 20]))]));
    check_errors_of(&engine, &[
        ("SELECT sum(n) FROM t", "doesn't fit in 64 bits"),
        // What's in a list has to be small.
        ("SELECT [sum(x)] FROM t", "doesn't fit in 64 bits"),
        ("SELECT [(SELECT sum(x) FROM t)]", "needs more than 64 bits"),
        ("SELECT unnest([1, (SELECT sum(x) FROM t)])", "needs more than 64 bits"),
        ("WITH RECURSIVE r AS (SELECT 1 AS n, (SELECT sum(x) FROM t) AS v UNION ALL SELECT n + 1, v + 1 FROM r WHERE n < 3) SELECT * FROM r", "needs more than 64 bits"),
        ("SELECT array_agg(s) FROM (SELECT sum(x) AS s FROM t)", "doesn't fit in 64 bits"),
        ("SELECT sum(DISTINCT s) FROM (SELECT sum(x) AS s FROM t)", "doesn't fit in 64 bits"),
        ("SELECT median(s) FROM (SELECT sum(x) AS s FROM t)", "doesn't fit in 64 bits"),
        // Too large for another type.
        ("SELECT sum(x)::BIGINT FROM t", "out of range"),
        ("SELECT sum(x)::INTEGER FROM t", "out of range"),
        ("SELECT sum(x)::DECIMAL(18, 0) FROM t", "out of range"),
        ("SELECT sum(x)::DECIMAL(20, 1) FROM t", "out of range"),
        ("SELECT sum(x)::DECIMAL(38, 20) FROM t", "more than 38 digits"),
        ("SELECT sum(x) % 0 FROM t", "divided by 0"),
        ("SELECT sum(x) * sum(x) FROM t", "more than 38 digits"),
        ("SELECT sum(x) * sum(x) * 0 FROM t", "more than 38 digits"),
    ]);
}
