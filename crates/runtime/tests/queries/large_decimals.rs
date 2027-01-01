//! Decimals that need more than 64 bits.

use crate::{common::*, conveniences::{check_errors_of, rows}, memory::table};
use compiler::large;
use runtime::{MemoryColumn, MemoryTable, Optimization, OptimizerOptions, Type};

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
    // Of different ones.
    "SELECT sum(DISTINCT total), avg(DISTINCT total), count(DISTINCT total), sum(total) FROM (SELECT k, sum(p) AS total FROM t GROUP BY k UNION ALL SELECT k, sum(p) FROM t GROUP BY k)",
    "SELECT b, sum(DISTINCT total), avg(DISTINCT total), sum(DISTINCT k), max(total) FROM (SELECT k, d > 0 AS b, sum(p) AS total FROM t GROUP BY ALL UNION ALL SELECT k, k > 3, sum(p) FROM t GROUP BY k) GROUP BY b",
    "SELECT b, k, sum(DISTINCT total), count(DISTINCT total), sum(DISTINCT total * 2) FILTER (WHERE k > 1), sum(DISTINCT other), sum(other) FROM (SELECT k, d > 0 AS b, sum(p) AS total, sum(d) AS other FROM t GROUP BY ALL) GROUP BY CUBE (b, k)",
    "SELECT k, sum(DISTINCT x::DECIMAL(38, 4)), avg(DISTINCT y::DECIMAL(38, 2)) FROM (SELECT k, p::DECIMAL(38, 4) * 1000 AS x, d::DECIMAL(38, 2) * 100 AS y FROM t) GROUP BY k",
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

/// A join can return more rows than each of its tables has. That's known before it adds anything up, and with groups before the join, even from the start.
#[test]
fn more_rows_than_expected() {
    let values = vec![9_000_000_000_000_000i64; 1000];
    let total = 9_000_000_000_000_000i128 * 3_000_000;
    for without in [vec![Optimization::GroupingFirst], vec![]] {
        let optimizer = OptimizerOptions { without: without.into_iter().collect(), ..options().optimizer };
        let mut engine = make_engine(runtime::Options { record: true, optimizer, ..options() });
        engine.add("t", MemoryTable::new(vec![("k".into(), MemoryColumn::int32(&[1; 1000])), ("x".into(), MemoryColumn::typed(Type::Decimal { digits: 16, scale: 0 }, &values))]));
        let result = engine.query("SELECT sum(a.x) FROM t a JOIN t b ON a.k = b.k JOIN (SELECT 1 AS k FROM t LIMIT 3) c ON a.k = c.k").unwrap();
        assert!(result.record.iter().any(|note| note.text.contains("128 bits")), "{:?}", result.record);
        let row: Vec<String> = result.rows.iter().next().unwrap().map(|value| value.unwrap().to_string()).collect();
        assert_eq!(row, [total.to_string()]);
    }
    assert_eq!(large::from_bytes(&large::to_bytes(total)), total);
}

/// Decimals only have 128 bits if they could need them: a total of 9 * 10^17 fits in 64 bits, but ten or a thousand of them don't.
#[test]
fn only_where_needed() {
    let mut engine = make_engine(runtime::Options { record: true, ..options() });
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

/// The columns `a` and `b` have any numbers with up to 34 and 20 digits, and `d` has a few with up to 38. All in `c` fit in 64 bits.
const OF_FILES: &str = "SELECT i AS id, (hash(i) % 7)::INTEGER AS k,
    CASE WHEN hash(i, 1) % 9 > 0 THEN (sign(hash(i, 2) % 2 - 0.5)::INTEGER || right(hash(i, 3) || '0123456789' || hash(i, 4), 1 + (hash(i, 5) % 30)::INTEGER) || '.' || hash(i, 6) % 10000)::DECIMAL(38, 4) END AS a,
    ((hash(i, 7) % 1000000000000000000)::HUGEINT * ((hash(i, 8) % 199)::BIGINT - 99) / 100)::DECIMAL(20, 2) AS b,
    ((hash(i, 9) % 1000000000)::BIGINT - 500000000)::DECIMAL(38, 0) AS c,
    [NULL, 1, -1, 99999999999999999999999999999999999999, -39614081257132168796771975167, 39614081257132168796771975168, 9223372036854775808, 0][1 + (hash(i, 10) % 8)::INTEGER]::DECIMAL(38, 0) AS d
    FROM range(20000) t(i)";

const QUERIES_OF_FILES: &[&str] = &[
    "SELECT id, a, b, c, d FROM t WHERE id % 100 = 1",
    "SELECT count(*), count(a), sum(a), avg(a), min(a), max(a), min(b), max(b), sum(b), sum(c), min(d), max(d), max(c), avg(c) FROM t",
    "SELECT k, sum(a), max(b), min(d), sum(c), count(DISTINCT d) FROM t GROUP BY k",
    "SELECT d, count(*), sum(b) FROM t GROUP BY d",
    "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) > 1",
    "SELECT DISTINCT d, k FROM t",
    "SELECT id, a * 2, a + b, b - a, a - c, a / 3, -a, abs(a), a % 1000, a::DOUBLE, a::VARCHAR FROM t WHERE id % 50 = 0",
    "SELECT id, round(a, 1), floor(b), ceil(a), trunc(a), sign(d), b::DECIMAL(38, 5), b::DECIMAL(25, 1) FROM t WHERE id % 50 = 0",
    "SELECT count(*) FROM t WHERE a > b",
    "SELECT count(*), sum(a) FROM t WHERE a > 0",
    "SELECT count(*), sum(a) FROM t WHERE a < 1000.5 AND b > -100000",
    "SELECT count(*) FROM t WHERE d = 1 OR d IS NULL",
    "SELECT count(*) FROM t WHERE b BETWEEN -5000000000 AND 1000000 OR a IN (1, 2.5)",
    "SELECT id, a FROM t ORDER BY a, id LIMIT 10",
    "SELECT id, b FROM t WHERE k > 2 ORDER BY b DESC, id LIMIT 10 OFFSET 5",
    "SELECT max(b) FROM t WHERE k = 3 AND id > 15000",
    "SELECT count(*), sum(x.b) FROM t x JOIN t y ON x.d = y.d AND x.id < 100",
    "SELECT x.id, y.id FROM t x LEFT JOIN t y ON x.a = y.a AND y.id > 10 WHERE x.id < 100",
    "SELECT x.id, y.k FROM t x JOIN (SELECT k, max(b) AS most FROM t GROUP BY k) y ON x.b = y.most",
    "SELECT id, sum(a) OVER (PARTITION BY k ORDER BY id), lag(a) OVER (ORDER BY id), rank() OVER (ORDER BY b) FROM t WHERE id < 500",
    "SELECT k, sum(b) OVER (PARTITION BY k ORDER BY id ROWS 3 PRECEDING) * 2 FROM t WHERE id < 500",
    "SELECT id FROM t WHERE a IN (SELECT max(a) FROM t GROUP BY k)",
    "SELECT id FROM t x WHERE b > (SELECT max(b) * 0.99 FROM t y WHERE y.k = x.k)",
    // DuckDB would leave out what comes after the point next to `DECIMAL(38, 0)`.
    "SELECT a FROM t WHERE id < 10 UNION ALL SELECT b FROM t WHERE id < 10 UNION ALL SELECT id FROM t WHERE id < 10",
    "SELECT c FROM t WHERE id < 10 UNION ALL SELECT d FROM t WHERE id < 10",
    "SELECT d FROM t UNION SELECT c FROM t WHERE id < 5",
    "SELECT d FROM t WHERE k > 1 EXCEPT SELECT d FROM t WHERE d > 5",
    "SELECT id, CASE WHEN id % 2 = 0 THEN a ELSE b END, coalesce(a, 0), nullif(b, 5), greatest(a, b), least(b, 5) FROM t WHERE id % 50 = 0",
    "WITH w AS (SELECT * FROM t WHERE k < 3) SELECT count(*), sum(w.a), max(v.b) FROM w JOIN w v ON w.id = v.id + 1",
    "SELECT arg_max(id, b), arg_max(b, id), arg_min(d, id) FROM t WHERE d IS NOT NULL",
    "SELECT k, string_agg(b, ',' ORDER BY id) FROM t WHERE id < 100 GROUP BY k",
    "SELECT id, b FROM t WHERE id < 5000 QUALIFY row_number() OVER (PARTITION BY k ORDER BY b DESC, id) = 1",
    "SELECT k, sum(b * 0.5), sum(a - b), avg(a * 2) FROM t WHERE id < 5000 GROUP BY ROLLUP (k)",
    "SELECT count(*) FROM (SELECT b FROM t LIMIT 100)",
    "SELECT min(c), max(c), count(d) FROM t",
];

/// With more than 18 digits to leave out, it takes several steps, which must not round twice.
#[test]
fn rounding_many_digits() {
    let numbers = ["1.5", "-2.4999999999999999999999999", "2.5", "1234567890123.9999999999999999999999999", "-0.0000000000000000000000001", "-999.5"];
    for mut engine in [engine(), with_large_decimals()] {
        engine.add("t", MemoryTable::new(vec![("s".into(), MemoryColumn::text(&numbers.map(Some)))]));
        for (expr, expected) in [
            ("round(x)", ["2", "-2", "3", "1234567890124", "0", "-1000"]),
            ("floor(x)", ["1", "-3", "2", "1234567890123", "-1", "-1000"]),
            ("ceil(x)", ["2", "-2", "3", "1234567890124", "0", "-999"]),
            ("trunc(x)", ["1", "-2", "2", "1234567890123", "0", "-999"]),
            ("trunc(x, 3)", ["1.500", "-2.499", "2.500", "1234567890123.999", "0.000", "-999.500"]),
            ("round(x, 5)", ["1.50000", "-2.50000", "2.50000", "1234567890124.00000", "0.00000", "-999.50000"]),
            ("round(x, -2)", ["0", "0", "0", "1234567890100", "0", "-1000"]),
        ] {
            let of_columns = rows(&engine, &format!("SELECT {expr} FROM (SELECT s::DECIMAL(38, 25) AS x FROM t)")).unwrap().1;
            assert_eq!(of_columns, expected, "{expr}");
            for (number, expected) in numbers.iter().zip(expected) {
                assert_eq!(rows(&engine, &format!("SELECT {}", expr.replace('x', &format!("{number}::DECIMAL(38, 25)")))).unwrap().1, [expected], "{expr} of {number}");
            }
        }
    }
}

/// Files of DuckDB and PyArrow, also with other encodings, and without statistics.
#[test]
fn columns_of_files() {
    let directory = Directory::new("large-decimals-files");
    let path = |name: &str| directory.0.join(name).display().to_string();
    duckdb(&format!("COPY ({OF_FILES}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 5000);\n", path("duckdb.parquet")));
    let script = "import sys, pyarrow.parquet as pq\n\
        t, other = pq.read_table(sys.argv[1]), lambda name, **more: pq.write_table(t, sys.argv[1].replace('duckdb', name), row_group_size=7000, data_page_size=10000, **more)\n\
        other('pyarrow', compression='zstd')\n\
        other('without', write_statistics=False, use_dictionary=False, compression='none')\n\
        other('split', use_dictionary=False, column_encoding={name: 'BYTE_STREAM_SPLIT' for name in 'abcd'})\n\
        other('delta', use_dictionary=False, column_encoding={name: 'DELTA_BYTE_ARRAY' for name in 'abcd'})";
    let mut command = std::process::Command::new("uv");
    command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python", "-c", script]).arg(path("duckdb.parquet"));
    assert!(command.status().unwrap().success());

    let queries: Vec<String> = QUERIES_OF_FILES.iter().map(|query| query.to_string()).collect();
    let setup = format!("CREATE TABLE t AS {OF_FILES};\n");
    let expected = expected(&setup, &queries);
    for file in ["duckdb", "pyarrow", "without", "split", "delta"] {
        for (name, mut engine) in [("default", engine()), ("only large decimals", with_large_decimals())] {
            engine.add("t", engine.open(&[path(&format!("{file}.parquet"))]).unwrap());
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query}, {file}, {name}"), engine.query(query), expected);
            }
            let plan = rows(&engine, "EXPLAIN SELECT id FROM t WHERE a > 12345678901234567890.5").unwrap().1.join("\n");
            assert!(plan.contains("a > 12345678901234567890.5000"), "{plan}");
        }
    }

    // And back into a file.
    let (mut engine, copy) = (engine(), path("copy.csv"));
    engine.add("t", engine.open(&[path("pyarrow.parquet")]).unwrap());
    engine.query(&format!("COPY (SELECT id, a, b, d FROM t) TO '{copy}'")).unwrap();
    let copied = format!("read_csv('{copy}', columns = {{id: 'BIGINT', a: 'DECIMAL(38, 4)', b: 'DECIMAL(20, 2)', d: 'DECIMAL(38, 0)'}})");
    let same = format!("SELECT count(*) FROM (SELECT * FROM {copied} INTERSECT SELECT id, a, b, d FROM t)");
    assert_eq!(super::common::expected(&setup, &[same]), [vec![vec![Some(Cell::Number(20_000))]]]);
}

/// The sides of a union are read in place, so nothing else looks at what's calculated there.
#[test]
fn sides_of_unions() {
    for mut engine in [engine(), with_large_decimals()] {
        engine.add("t", MemoryTable::new(vec![("b".into(), MemoryColumn::int64(&[i64::MAX, 1])), ("u".into(), MemoryColumn::typed(Type::UInt64, &[i64::MAX, i64::MIN]))]));
        for (sql, expected) in [
            ("SELECT b::DECIMAL(19, 0) * 10 AS x FROM t UNION ALL SELECT 5 FROM t", &["10", "5", "5", "92233720368547758070"][..]),
            ("SELECT u AS x FROM t UNION ALL SELECT b FROM t", &["0", "1", "18446744073709551615", "9223372036854775807"]),
            ("SELECT u AS x FROM t UNION ALL SELECT -b FROM t", &["-1", "-9223372036854775807", "0", "18446744073709551615"]),
            ("SELECT b AS x FROM t WHERE b::DECIMAL(19, 0) * 10 > 50 UNION ALL SELECT 5 WHERE false", &["9223372036854775807"]),
            ("SELECT sum(x) AS x FROM (SELECT b::DECIMAL(19, 0) * 10 AS x FROM t UNION ALL SELECT u FROM t)", &["110680464442257309695"]),
            ("SELECT x + 1 AS x FROM (SELECT b::DECIMAL(19, 0) * 10 AS x FROM t UNION ALL SELECT b FROM t WHERE b = 1) WHERE x > 1", &["11", "92233720368547758071"]),
            ("SELECT a.x FROM (SELECT b::DECIMAL(19, 0) * 10 AS x, b FROM t UNION ALL SELECT 7, 7) a JOIN t ON a.b = t.b", &["10", "92233720368547758070"]),
        ] {
            let mut found = rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1;
            found.sort();
            assert_eq!(found, expected, "{sql}");
        }
    }
}

/// What's stored for a `UBIGINT` is 2^63 smaller, so each of these also adds that. Together with other constants, it's a single one.
#[test]
fn constants_are_added_up() {
    for mut engine in [engine(), with_large_decimals()] {
        engine.add("t", MemoryTable::new(vec![("u".into(), MemoryColumn::typed(Type::UInt64, &[i64::MAX, 5])), ("n".into(), MemoryColumn::int64(&[i64::MAX, i64::MIN]))]));
        for (sql, expected) in [
            ("u + 0", ["18446744073709551615", "9223372036854775813"]),
            ("u + 5 - 7", ["18446744073709551613", "9223372036854775811"]),
            ("5 - u", ["-18446744073709551610", "-9223372036854775808"]),
            ("u - 18446744073709551615", ["0", "-9223372036854775802"]),
            ("u + n", ["27670116110564327422", "5"]),
            ("u + n + 1 - u", ["9223372036854775808", "-9223372036854775807"]),
            ("n::DECIMAL(38, 0) + 29999999999999999999999999999999999999 - 29999999999999999999999999999999999998", ["9223372036854775808", "-9223372036854775807"]),
            ("n::DECIMAL(38, 0) * n", ["85070591730234615847396907784232501249", "85070591730234615865843651857942052864"]),
            ("(u + 1) * 3 - 3", ["55340232221128654845", "27670116110564327439"]),
        ] {
            assert_eq!(rows(&engine, &format!("SELECT {sql} FROM t")).unwrap_or_else(|error| panic!("{sql}: {error}")).1, expected, "{sql}");
        }
        check_errors_of(&engine, &[("SELECT n + 99999999999999999999999999999999999999 FROM t WHERE n > 0", "more than 38 digits")]);
    }
}

/// Texts with up to 34 digits before the point in `long`, others that fit in 64 bits in `short`, and some that aren't numbers in `mixed`. The floats `f` have all sizes, and `m` is
/// an amount of money.
const VALUES: &str = "SELECT i AS id, (hash(i) % 7)::INTEGER AS k,
    (CASE WHEN hash(i, 1) % 2 = 0 THEN '-' ELSE '' END) || right(hash(i, 3) || '0123456789' || hash(i, 4), 1 + (hash(i, 5) % 34)::INTEGER) || CASE WHEN hash(i, 6) % 4 = 0 THEN '' ELSE '.' || hash(i, 6) % 100000 END AS long,
    ((hash(i, 7) % 2000000)::BIGINT - 1000000)::VARCHAR || '.' || hash(i, 8) % 1000 AS short,
    CASE hash(i, 9) % 5 WHEN 0 THEN 'x' WHEN 1 THEN '' WHEN 2 THEN '1.2.3' WHEN 3 THEN hash(i, 10) || '00000000000000000000' ELSE hash(i, 11)::VARCHAR END AS mixed,
    ((hash(i, 12) % 1000000)::DOUBLE - 500000) * power(10, (hash(i, 13) % 25)::INTEGER - 6) AS f,
    (hash(i, 14) // 3)::BIGINT AS n,
    (((hash(i, 15) % 20000000000)::BIGINT - 10000000000) / 100)::DECIMAL(16, 2) AS m
    FROM (SELECT i FROM range(3000) t(i)) t";

/// Ours, and the same for DuckDB if it needs to be another one: there, products of decimals with up to 18 digits can't have more either.
const CASTS: &[(&str, &str)] = &[
    ("SELECT id, long::DECIMAL(38, 4), short::DECIMAL(38, 2), short::DECIMAL(20, 3) FROM t", ""),
    ("SELECT sum(short::DECIMAL(38, 2)), max(long::DECIMAL(38, 0)), min(long::DECIMAL(38, 1)), avg(short::DECIMAL(30, 1)) FROM t", ""),
    ("SELECT id, TRY_CAST(long AS DECIMAL(20, 2)), TRY_CAST(mixed AS DECIMAL(38, 5)), TRY_CAST(mixed AS DECIMAL(38, 0)) FROM t", ""),
    ("SELECT id, short::DECIMAL(38, 25), TRY_CAST(mixed AS DECIMAL(38, 30)) FROM t", ""),
    ("SELECT id, f::DECIMAL(38, 4), f::DECIMAL(35, 10), TRY_CAST(f AS DECIMAL(19, 3)), f::FLOAT::DECIMAL(38, 1) FROM t", ""),
    ("SELECT id, n::DECIMAL(38, 10), TRY_CAST(n AS DECIMAL(38, 21)), TRY_CAST(n AS DECIMAL(19, 1)), TRY_CAST(m AS DECIMAL(19, 1)), TRY_CAST(m AS DECIMAL(38, 38)) FROM t", ""),
    ("SELECT id, TRY_CAST(k AS DECIMAL(38, 36)), TRY_CAST(k * 1000 AS DECIMAL(38, 36)), TRY_CAST(k AS DECIMAL(38, 2)), TRY_CAST(k > 3 AS DECIMAL(38, 37)), TRY_CAST(5 AS DECIMAL(38, 30)), 5::DECIMAL(38, 30), TRY_CAST(12345678901234567890 AS DECIMAL(38, 30)) FROM t WHERE id < 50", ""),
    ("SELECT id, long::DECIMAL(38, 4)::BIGINT FROM t WHERE length(long) < 15", ""),
    ("SELECT id, CASE WHEN k > 3 THEN long WHEN k = 1 THEN '0.5' ELSE short END::DECIMAL(38, 4), coalesce(nullif(long, '5'), '12345678901234567890')::DECIMAL(38, 4) FROM t", ""),
    ("SELECT id, (j->'a')::DECIMAL(38, 4), TRY_CAST(j->'a' AS DECIMAL(20, 1)), TRY_CAST(j->'b' AS DECIMAL(38, 3)), (j->'c')::DECIMAL(38, 1) FROM (SELECT id, ('{\"a\": \"' || long || '\", \"b\": \"' || mixed || '\", \"c\": ' || id || '}')::JSON AS j FROM t)", ""),
    ("SELECT id, round(long::DECIMAL(38, 4), 2), long::DECIMAL(38, 4)::DECIMAL(38, 1), long::DECIMAL(38, 4)::DOUBLE, long::DECIMAL(38, 4)::VARCHAR || '!' FROM t", ""),
    ("SELECT count(*), sum(m) FROM t WHERE long::DECIMAL(38, 4) > 12345678901234567890.5", ""),
    ("SELECT count(*) FROM t WHERE long::DECIMAL(38, 4) IN (1, 12345678901234567890.5) OR short::DECIMAL(38, 0) = 5", ""),
    ("SELECT k, sum(long::DECIMAL(38, 2)), count(DISTINCT short::DECIMAL(38, 1)) FROM t GROUP BY k", ""),
    ("SELECT id, long::DECIMAL(38, 4) FROM t ORDER BY long::DECIMAL(38, 4), id LIMIT 10", ""),
    ("SELECT id, short::DECIMAL(38, 20)::VARCHAR, short::DECIMAL(38, 22) * 2 FROM t WHERE length(short) < 9", ""),
    ("SELECT id, short::DECIMAL(38, 25)::DECIMAL(10, 1), short::DECIMAL(38, 25)::INTEGER FROM t WHERE id % 10 = 1", ""),
    ("SELECT id, m * m, m * m * 2.5, -m * m, m * n FROM t", "SELECT id, m::DECIMAL(38, 2) * m, m::DECIMAL(38, 2) * m * 2.5, -m::DECIMAL(38, 2) * m, m::DECIMAL(38, 2) * n FROM t"),
    ("SELECT k, sum(m * m), max(m * m), sum(m * m * m) FROM t GROUP BY k", "SELECT k, sum(m::DECIMAL(38, 2) * m), max(m::DECIMAL(38, 2) * m), sum(m::DECIMAL(38, 2) * m * m) FROM t GROUP BY k"),
    ("SELECT count(*) FROM t WHERE m * m > 10000000000000", "SELECT count(*) FROM t WHERE m::DECIMAL(38, 2) * m > 10000000000000"),
    ("SELECT id, 12345678901234567890.5 + id, id * -12345678901234567890, 99999999999999999999999999999999999999 - id, 0.0000000000000000000000000000000000001 FROM t WHERE id < 3", ""),
    ("SELECT -9223372036854775808, 9223372036854775808, -9223372036854775809 + id, 1234567890123456789012345678901234567890.5 FROM t WHERE id < 2", ""),
    ("SELECT id, CASE WHEN id = 1 THEN 12345678901234567890.123 ELSE m END, coalesce(NULL, 12345678901234567890), greatest(m, 12345678901234567890) FROM t WHERE id < 3", ""),
    ("SELECT '12345678901234567890.55'::DECIMAL(38, 1), 1e25::DECIMAL(38, 2), TRY_CAST('x' AS DECIMAL(38, 2)), TRY_CAST('123456789012345678901' AS DECIMAL(20, 0))", ""),
    ("SELECT * FROM (VALUES (1, 12345678901234567890.5), (2, 3), (3, NULL)) v(a, b)", ""),
    ("SELECT count(*) FROM t WHERE f > 12345678901234567890.5 OR n < 12345678901234567890.5 AND f < 0", ""),
];

#[test]
fn casts_and_constants() {
    let directory = Directory::new("large-decimals-casts");
    let path = directory.0.join("t.parquet").display().to_string();
    duckdb(&format!("COPY ({VALUES}) TO '{path}' (FORMAT parquet);\n"));
    let queries: Vec<String> = CASTS.iter().map(|(ours, theirs)| if theirs.is_empty() { ours } else { theirs }.to_string()).collect();
    let expected = expected(&format!("CREATE TABLE t AS SELECT * FROM '{path}';\n"), &queries);
    for (name, mut engine) in [("default", engine()), ("only large decimals", with_large_decimals())] {
        engine.add("t", engine.open(&[&path]).unwrap());
        for ((query, _), expected) in CASTS.iter().zip(&expected) {
            check(&format!("{query}, {name}"), engine.query(query), expected);
        }
        check_errors_of(&engine, &[
            ("SELECT mixed::DECIMAL(38, 2) FROM t", "cannot convert"),
            ("SELECT long::DECIMAL(20, 2) FROM t", "cannot convert"),
            ("SELECT coalesce(nullif(long, '5'), 'x')::DECIMAL(38, 2), coalesce(NULL, 'x', long)::DECIMAL(38, 2) FROM t", "cannot convert"),
            ("SELECT f::DECIMAL(19, 4) FROM t", "out of range"),
            ("SELECT 'x'::DECIMAL(38, 2)", "cannot convert 'x' to DECIMAL(38, 2)"),
            ("SELECT m * m * m * m * m * m * m FROM t", "more than 38 digits"),
        ]);
    }
}

/// Two constants are only compared once all numbers have become large ones, and `string_agg` asked for that as if there were a column. So it crashed while planning.
#[test]
fn comparisons_of_constants() {
    let most = "9".repeat(38);
    let [least, most] = [format!("CAST('-{most}' AS DECIMAL(38, 0))"), format!("CAST('{most}' AS DECIMAL(38, 0))")];
    for engine in [engine(), with_large_decimals()] {
        for (query, expected) in [
            (format!("SELECT string_agg(CASE WHEN {least} = {most} THEN 'a' ELSE 'b' END, '' ORDER BY i) FROM generate_series(1, 3) AS t(i)"), "bbb"),
            (format!("SELECT string_agg(CASE WHEN {least} < {most} THEN 'a' ELSE 'b' END, '' ORDER BY i DESC) FROM generate_series(1, 3) AS t(i)"), "aaa"),
            (format!("SELECT string_agg(CASE WHEN c THEN '1' ELSE '0' END, '' ORDER BY i) FROM (VALUES (0, {least} = {most}), (1, {least} = {least}), (2, false)) AS t(i, c)"), "010"),
        ] {
            assert_eq!(rows(&engine, &query).unwrap().1, [expected], "{query}");
        }
    }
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

/// With 128 bits, a calculation is made for all rows before anything else runs. So what it's made from must not fail for rows that don't need it.
#[test]
fn only_fails_for_rows_that_need_it() {
    let mut engine = engine();
    let numbers = |name: &str, ty: Type, value: &dyn Fn(i64) -> Option<i64>| (name.to_string(), MemoryColumn::nullable(ty, &(1..=3000).map(value).collect::<Vec<_>>()));
    let decimal = Type::Decimal { digits: 18, scale: 4 };
    let d = |i: i64| Some(if i > 2000 { 427_803_537_133_613_426 } else { i * 1000 });
    let texts = |has_bad: bool| MemoryColumn::text(&(1..=3000).map(|i| if i <= 2000 { Some(format!("{i}.5")) } else { has_bad.then(|| "no".into()) }).collect::<Vec<Option<String>>>());
    engine.add("t", MemoryTable::new(vec![
        numbers("i", Type::Int64, &|i| Some(i)),
        numbers("few", Type::Int64, &|i| (i <= 2000).then_some(1)),
        numbers("e", decimal, &|_| Some(640_152_898_314_057_508)),
        numbers("d", decimal, &d),
        ("s".into(), texts(true)),
        // The same without anything that fails.
        numbers("good_d", decimal, &|i| d(i).filter(|_| i <= 2000)),
        ("good_s".into(), texts(false)),
    ]));
    for value in [
        "CAST($d AS DECIMAL(18, 6)) + e",
        "CAST($d AS DECIMAL(18, 6)) + 1",
        "CAST($s AS DECIMAL(18, 4)) + e",
        "CAST($s AS DECIMAL(18, 4)) * CAST($d AS DECIMAL(18, 6))",
        "abs(CAST($d AS DECIMAL(18, 6)) - e)",
        // With 128 bits, the result itself can be too large as well.
        "$d * $d * $d * $d",
        "CASE WHEN i % 3 = 0 THEN $d * $d * $d * $d ELSE CAST($d AS DECIMAL(18, 6)) + e END * 2",
        "greatest(CAST($d AS DECIMAL(18, 6)), e) + 1",
        "round(CAST($d AS DECIMAL(18, 6)) + e, 2)",
    ] {
        let with = |sql: &str, [d, s]: [&str; 2]| sql.replace("VALUE", value).replace("$d", d).replace("$s", s);
        for from in [
            "SELECT max(VALUE) FROM t WHERE i <= 2000",
            "SELECT count(*), min(i) FROM t WHERE i > 2000 OR VALUE > 100",
            "SELECT count(*), min(i) FROM t WHERE VALUE > 100 AND i <= 2000",
            "SELECT count(*), min(i) FROM t WHERE NOT (i <= 2000 AND VALUE <= 100)",
            // Null is as good as false here, so nobody needs the other side either.
            "SELECT count(*), min(i) FROM t WHERE few = 1 AND VALUE > 100 OR i = 2500",
            "SELECT count(*), min(i) FROM t WHERE NOT (few <> 1 OR VALUE <= 100)",
            "SELECT count(*), min(i) FROM t WHERE CASE WHEN i > 2000 THEN i % 2 = 0 ELSE VALUE > 100 END",
            "SELECT sum(CASE WHEN i <= 2000 THEN VALUE ELSE 0 END), count(CASE WHEN i > 2000 THEN NULL ELSE VALUE END) FROM t",
            "SELECT sum(VALUE) FILTER (WHERE i <= 2000), max(VALUE) FILTER (WHERE i <= 2000) FROM t",
            "SELECT i % 7 AS k, sum(CASE WHEN i <= 2000 THEN VALUE END) FROM t GROUP BY k ORDER BY k",
            "SELECT CASE WHEN i > 2000 THEN 'large' WHEN VALUE > 100 THEN 'some' ELSE (VALUE)::VARCHAR END AS r FROM t ORDER BY i",
            "SELECT count(*), sum(other) FROM t JOIN (SELECT i AS other FROM t) AS u ON t.i = u.other AND (t.i > 2000 OR VALUE > 100)",
            "SELECT count(*), count(other) FROM t LEFT JOIN (SELECT i AS other FROM t) AS u ON t.i = u.other AND CASE WHEN other > 2000 THEN false ELSE VALUE > 100 END",
        ] {
            let result = |columns: [&str; 2]| engine.query(&with(from, columns)).map(|result| cells(&result)).unwrap_or_else(|error| panic!("{}: {error}", with(from, columns)));
            assert_eq!(result(["d", "s"]), result(["good_d", "good_s"]), "{}", with(from, ["d", "s"]));
        }
    }
}
