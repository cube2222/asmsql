//! Things that PostgreSQL, DuckDB and DataFusion all do in the same way, and that `scripts/semantics/differences.py` has found missing or different here. The script asks thousands
//! more questions like these.

use crate::common::*;
use runtime::{Cancel, Engine, MemoryColumn, MemoryTable, Type};

fn tables() -> Engine {
    let mut engine = engine();
    let numbers = [Some(1), Some(2), Some(2), None];
    engine.add("t", MemoryTable::new(vec![
        ("a".into(), MemoryColumn::nullable(Type::Int32, &numbers)),
        ("b".into(), MemoryColumn::text(&["a", "b", "c", "d"].map(Some))),
        ("Price".into(), MemoryColumn::nullable(Type::Decimal { digits: 6, scale: 2 }, &[Some(1050), Some(2000), None, Some(125)])),
        ("f".into(), MemoryColumn::nullable(Type::Boolean, &[Some(1), Some(0), None, Some(0)])),
    ]));
    engine.add("u", MemoryTable::new(vec![("a".into(), MemoryColumn::nullable(Type::Int64, &numbers)), ("d".into(), MemoryColumn::text(&["x", "y", "z", "n"].map(Some)))]));
    engine
}

/// The names of the columns, and the rows.
fn run(sql: &str) -> Result<(String, String), String> {
    let mut last = None;
    tables().run_all(sql, &Cancel::new(), |result| last = Some(result)).map_err(|error| error.to_string())?;
    let result = last.expect("it returns something");
    let rows = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" "));
    Ok((result.names.join(" | "), rows.collect::<Vec<_>>().join(", ")))
}

#[track_caller]
fn check(sql: &str, expected: &str) {
    assert_eq!(run(sql).map(|(_, rows)| rows).as_deref(), Ok(expected), "{sql}");
}

#[track_caller]
fn check_names(sql: &str, expected: &str) {
    assert_eq!(run(sql).map(|(names, _)| names).as_deref(), Ok(expected), "{sql}");
}

#[track_caller]
fn check_error(sql: &str, expected: &str) {
    let result = run(sql);
    assert!(result.as_ref().is_err_and(|error| error.contains(expected)), "{sql}: {result:?}");
}

/// Words that mean something elsewhere, but can be names in PostgreSQL and DuckDB.
#[test]
fn words_as_names() {
    for word in ["cluster", "connect", "distribute", "explain", "global", "match", "minus", "open", "operator", "partition", "prewhere", "sample", "set", "settings", "sort", "start", "top", "values", "view"] {
        check(&format!("SELECT 1 AS a, {word}, q.{word} + 1 {word} FROM (SELECT 1 AS a, 2 {word}) q WHERE {word} = 2 ORDER BY {word}"), "1 2 3");
        check(&format!("SELECT {word}.a, count(*) FROM t {word} JOIN u ON u.a = {word}.a GROUP BY {word}.a ORDER BY 1"), "1 1, 2 4");
        check_names(&format!("SELECT {word}, 1 {word} FROM (SELECT 1 AS {word}) AS q"), &format!("{word} | {word}"));
    }
    check("SELECT interval, sum(interval), max(q.interval) FROM (SELECT a AS interval FROM t) q WHERE interval > 1 GROUP BY interval ORDER BY interval DESC", "2 4 2");
    check("SELECT INTERVAL '1' DAY, INTERVAL 2 HOUR, CAST('3 days' AS INTERVAL), '4 days'::INTERVAL, INTERVAL (1 + 1) DAY, map(['a'], [INTERVAL '1 day'])::MAP(VARCHAR, INTERVAL)", "1 day 02:00:00 3 days 4 days 2 days {a=1 day}");
    check("SELECT count(*) FROM (SELECT a FROM t MINUS SELECT 1)", "2");
    check("SELECT sum(x) OVER (PARTITION BY x ORDER BY x ROWS UNBOUNDED PRECEDING EXCLUDE TIES) FROM (VALUES (1), (2)) AS v(x) ORDER BY 1", "1, 2");
}

/// A column keeps the name that it has, however it's written in the query, and also in brackets.
#[test]
fn names_of_columns() {
    check_names("SELECT A, T.B, (a), ((t.a)), price, t.PRICE, \"Price\" FROM t", "a | b | a | a | Price | Price | Price");
    check_names("SELECT X, q.X, (x) FROM (SELECT 1 AS x) AS q", "x | x | x");
    check_names("SELECT A, count(*) FROM t GROUP BY a ORDER BY A", "a | count(*)");
    check_names("SELECT PRICE AS cost, price AS PRICE, -a, (a + 1), a::TEXT FROM t", "cost | PRICE | -a | (a + 1) | a::TEXT");
    check_names("SELECT D, A FROM t JOIN u USING (a)", "d | a");
    // So something around it can use that name as well.
    check("SELECT sum(a) FROM (SELECT (t.a) FROM t)", "5");
    check_names("SELECT * FROM (SELECT (PRICE), A FROM t)", "Price | a");
}

/// Constants in quotes next to numbers and booleans.
#[test]
fn numbers_in_quotes() {
    check("SELECT b FROM t WHERE a = '1'", "a");
    check("SELECT b FROM t WHERE '1' < a ORDER BY b", "b, c");
    check("SELECT b FROM t WHERE a IN ('1', '7') OR a NOT IN ('1', ' 2 ')", "a");
    check("SELECT b FROM t WHERE a BETWEEN '2' AND '5' ORDER BY b", "b, c");
    check("SELECT b FROM t WHERE price = '10.5' OR price > '19.999' ORDER BY b", "a, b");
    check("SELECT b FROM t WHERE price IN ('10.50', '1.25', '3') ORDER BY b", "a, d");
    check("SELECT b FROM t WHERE a IS DISTINCT FROM '2' ORDER BY b", "a, d");
    check("SELECT 1 = '1', '2' > 1, 1.5 = '1.50', 1 = '1.0', -5 = '-5', 5 = '+5', 9223372036854775807 < '9223372036854775808', 1 = '1e0'", "true true true true true true true true");
    check("SELECT b FROM t WHERE a = '1.5' OR a < '-99999999999999999999'", "");
    check("SELECT f = 'true', 'f' = f, f IN ('false') FROM t ORDER BY b", "true false false, false true true, NULL NULL NULL, false true true");
    check("SELECT b FROM t WHERE 'true' ORDER BY b LIMIT 1", "a");
    check("SELECT coalesce(a, '9'), greatest(a, '1'), nullif(a, '1'), CASE WHEN a = 1 THEN '5' ELSE a END FROM t ORDER BY b", "1 1 NULL 5, 2 2 2 2, 2 2 2 2, 9 1 NULL NULL");
    check("SELECT a * '2', '10' - a, price + '0.5', a % '2', a / '4' FROM t WHERE a = 1", "2 9 11.00 1 0.25");
    check("SELECT typeof(coalesce(a::SMALLINT, '5')), typeof(coalesce(a::BIGINT, '5')), typeof(coalesce(a::SMALLINT, '99999')), a::SMALLINT = '1' FROM t WHERE a = 1", "SMALLINT BIGINT INTEGER true");
    check("SELECT t.b, u.d FROM t JOIN u ON t.a = u.a AND u.a = '1'", "a x");
    check("SELECT max(a) FROM t HAVING max(a) = '2'", "2");
    for (sql, expected) in [
        ("SELECT * FROM t WHERE a = 'x'", "cannot convert 'x' to"),
        ("SELECT * FROM t WHERE a = ''", "cannot convert an empty string"),
        ("SELECT * FROM t WHERE a = '1 2'", "cannot convert '1 2' to"),
        ("SELECT * FROM t WHERE a = '.'", "cannot convert '.' to"),
        ("SELECT * FROM t WHERE a IN ('1', 'x')", "cannot convert 'x' to"),
        ("SELECT coalesce(a, 'x') FROM t", "cannot convert 'x' to"),
        ("SELECT a + 'x' FROM t", "cannot convert 'x' to"),
        ("SELECT f = 'maybe' FROM t", "cannot convert 'maybe' to"),
        // Only constants are converted, because a column with texts may have anything in it.
        ("SELECT * FROM t WHERE b = 1", "comparing"),
        ("SELECT * FROM t WHERE a = b", "comparing"),
    ] {
        check_error(sql, expected);
    }
}

/// It depends on the data whether the planner knows that a value is null. Its type must not depend on that.
#[test]
fn nulls_have_a_type() {
    const NONE: &str = "FROM t WHERE a > 5";
    check(&format!("SELECT ARRAY(SELECT b {NONE}), typeof(ARRAY(SELECT b {NONE}))"), "[] VARCHAR[]");
    check(&format!("SELECT (ARRAY(SELECT b {NONE}))[1] <> 'x', coalesce((ARRAY(SELECT b {NONE}))[1], '')"), "NULL ");
    check(&format!("SELECT ARRAY(SELECT b {NONE}) || ARRAY['x'], array_append(ARRAY(SELECT price {NONE}), 1.5)"), "[x] [1.50]");
    check(&format!("SELECT coalesce((SELECT array_agg(b) {NONE}), []) = ['x'], CASE WHEN a > 5 THEN NULL::VARCHAR[] ELSE [] END || ['x'] FROM t LIMIT 1"), "false [x]");
    check(&format!("SELECT coalesce((SELECT max(price) {NONE}), '2') + 1, coalesce((SELECT max(a)::BIGINT {NONE}), '2') + 1, coalesce((SELECT bool_or(f) {NONE}), 'true') AND true"), "3.00 3 true");
    check("SELECT typeof(NULL::DATE), typeof(coalesce(NULL::DATE, NULL)), typeof(coalesce(NULL::BIGINT, '5')), typeof(NULL)", "DATE DATE BIGINT \"NULL\"");
    check("SELECT typeof(x) FROM (SELECT NULL::BIGINT AS x UNION ALL SELECT 1) LIMIT 1", "BIGINT");
    check("SELECT typeof(5::BIGINT + NULL::DECIMAL(10, 2)), typeof(1.5::REAL / NULL::DOUBLE), typeof(2 * NULL::BIGINT), typeof(NULL::DOUBLE % 5)", "DECIMAL(22,2) DOUBLE BIGINT DOUBLE");
    // Nothing says what type a plain one has, so it fits anywhere.
    check("SELECT coalesce(x, '05'), coalesce(x, 1.5), coalesce(x, DATE '2024-05-06') FROM (SELECT NULL AS x)", "05 1.5 2024-05-06");
    check_error("SELECT coalesce(NULL::BIGINT, 'x')", "cannot convert 'x' to BIGINT");
}

#[test]
fn aggregates_with_more_words() {
    check("SELECT sum(ALL a), count(ALL a), max(b ORDER BY a), count(DISTINCT a ORDER BY a), avg(a ORDER BY b DESC), bool_or(a = 1 ORDER BY b) FROM t", "5 3 d 2 1.6666666666666667 true");
    check("SELECT sum(a ORDER BY b) FILTER (WHERE a = 2), string_agg(ALL b, '-' ORDER BY b DESC) FROM t", "4 d-c-b-a");
    check_error("SELECT sum(a ORDER BY nothing) FROM t", "`nothing`");
}

#[test]
fn hints_and_other_ways_to_write_it() {
    check("WITH q AS MATERIALIZED (SELECT a FROM t), p AS NOT MATERIALIZED (SELECT * FROM q) SELECT count(*), count(a) FROM p", "4 3");
    check("SELECT extract('year' FROM DATE '2024-05-06'), extract('MONTH' FROM DATE '2024-05-06')", "2024 5");
    // These are only in PostgreSQL and DuckDB.
    check("SELECT b FROM t WHERE a ISNULL AND NOT (b ISNULL)", "d");
    check("SELECT 'a'\n  'b' -- and\n 'c' AS x, N'd'", "abc d");
    check("SELECT b FROM t ORDER BY b COLLATE \"C\" DESC LIMIT 1", "d");
    check("TABLE u", "1 x, 2 y, 2 z, NULL n");
    check("SELECT a, d FROM u WHERE a = 1 UNION ALL (TABLE u) EXCEPT SELECT 2, 'y' ORDER BY d", "NULL n, 1 x, 2 z");
    check("WITH q AS (TABLE u) SELECT count(*) FROM q", "4");
    check("SELECT d FROM u ORDER BY u DESC", "n, z, y, x");
    check_error("SELECT b COLLATE \"de_DE\" FROM t", "COLLATE");
}

/// Wrong in all other engines as well.
#[test]
fn mistakes() {
    for (sql, expected) in [
        ("SELECT *, 1", "`*` without a table"),
        ("SELECT count(*), *", "`*` without a table"),
        ("SELECT * FROM t, t", "`t`"),
        ("SELECT * FROM t AS x JOIN u AS X ON true", "`X`"),
        ("SELECT b FROM t ORDER BY 1.5", "sorting by the constant `1.5`"),
        ("SELECT b FROM t ORDER BY 'b'", "sorting by the constant `'b'`"),
        ("SELECT b FROM t ORDER BY b, NULL", "sorting by the constant `NULL`"),
    ] {
        check_error(sql, expected);
    }
    // That's fine as long as nobody has to know which one is meant.
    check("SELECT count(*) FROM t, t", "16");
    check("SELECT row_number() OVER (ORDER BY 1), b FROM t WHERE a = 1 ORDER BY (SELECT NULL)", "1 a");
}
