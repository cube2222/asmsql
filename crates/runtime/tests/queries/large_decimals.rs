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
