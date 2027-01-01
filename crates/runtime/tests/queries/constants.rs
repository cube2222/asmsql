//! Texts that are a part of a query, in a result that other parts of the statement read. By then, the code that had them is gone.

use super::{common::*, conveniences::rows, memory::table};
use runtime::{Engine, Options, ResultOptions, Type};

const ROWS: i64 = 3000;
const KEYS: i64 = 700;
const PLACES: [&str; 3] = ["the first one of its key", "it comes right after the first one", "it comes after several others"];

/// Each query returns `k`, `v` and a text `s`, and `v` is different in all rows. Every way in which a result can be made is there, with texts of more than 12 bytes, because shorter ones are in the row itself.
fn queries() -> Vec<String> {
    let case = |value: &str| format!("CASE {value} WHEN 1 THEN '{}' WHEN 2 THEN '{}' ELSE '{}' END AS s", PLACES[0], PLACES[1], PLACES[2]);
    let (of_groups, of_rows) = (case("count(*) - 3"), case("v // 1000 + 1"));
    let part = |n: &str| format!("substring('some words that are a part of the query', ({n})::BIGINT) AS s");
    let window = "OVER (PARTITION BY k ORDER BY v)";
    let of_window = case(&format!("row_number() {window}"));
    vec![
        // Groups, also by several sets of keys, over others, and if only some of them are needed.
        format!("SELECT k, max(v) AS v, {of_groups} FROM t GROUP BY k"),
        "SELECT k, max(v) AS v, 'always the same long text' AS s FROM t GROUP BY k".into(),
        format!("SELECT k, max(v) AS v, {} FROM t GROUP BY k", part("count(*)")),
        "SELECT k, max(v) AS v, coalesce(max(CASE WHEN v > 2500 THEN 'a large one: ' || v END), 'all of them are small') AS s FROM t GROUP BY k".into(),
        format!("SELECT k, max(v) + 10000 * grouping(k) AS v, {of_groups} FROM t GROUP BY ROLLUP (k)"),
        format!("SELECT n AS k, max(v) AS v, {} FROM (SELECT k, count(DISTINCT v % 5) AS n, max(v) AS v FROM t GROUP BY k) GROUP BY n", case("count(*) % 3")),
        format!("SELECT k, max(v) AS v, {of_groups} FROM t GROUP BY k HAVING count(*) > 4"),
        format!("SELECT k, max(v) AS v, {of_groups} FROM t GROUP BY k ORDER BY v DESC LIMIT 300"),
        format!("SELECT k, max(v) AS v, {of_groups} FROM t GROUP BY k LIMIT 700"),
        // All rows together.
        format!("SELECT 1 AS k, max(v) AS v, {} FROM t", case("count(*) - 2999")),
        // Rows, also sorted ones.
        format!("SELECT k, v, {of_rows} FROM t"),
        format!("SELECT k, v, {} FROM t", part("v % 20 + 1")),
        format!("SELECT k, v, {of_rows} FROM t ORDER BY k DESC, v LIMIT 2000"),
        format!("SELECT k, v, {of_rows} FROM t ORDER BY k, v DESC LIMIT 1000 OFFSET 100"),
        format!("SELECT k, v, {of_rows} FROM t LIMIT 2500"),
        // Each side has code of its own.
        format!("SELECT k, v, {of_rows} FROM t UNION ALL SELECT k, v + 10000, 'from the second one of both' FROM t WHERE v < 1000"),
        format!("SELECT k, max(v) AS v, {of_groups} FROM t GROUP BY k UNION ALL SELECT k, -max(v) - 1, 'from the second one of both' FROM t GROUP BY k"),
        "SELECT k, max(v) AS v, CASE WHEN min(s) = max(s) THEN 'only one of both' ELSE 'there are several of them' END AS s FROM (SELECT k, v, 'from the first' AS s FROM t UNION ALL SELECT k, v, 'from the second' FROM t WHERE k < 100) GROUP BY k".into(),
        // Joins, also if groups are made before or after them.
        format!("SELECT t.k, t.v, {} FROM t LEFT JOIN (SELECT * FROM t WHERE v < 1000) AS u ON t.v = u.v + 500", case("u.v // 400 + 1")),
        format!("SELECT t.k, max(t.v) AS v, {} FROM t JOIN t AS u ON t.k = u.k GROUP BY t.k", case("count(*) // 8 - 1")),
        "SELECT t.k, t.v, coalesce(u.s, 'there is none on the other side') AS s FROM t LEFT JOIN (SELECT k, 'there is one on the other side' AS s FROM t WHERE v < 300) AS u ON t.k = u.k".into(),
        // Window functions.
        format!("SELECT k, v, {of_window} FROM t"),
        format!("SELECT k, v, coalesce(lag('the one before it is ' || v) {window}, 'nothing comes before this one') AS s FROM t"),
        format!("SELECT k, v, 'always the same long text' AS s FROM (SELECT *, row_number() {window} AS n FROM t) WHERE n > 0"),
        format!("SELECT k, max(v) AS v, {} FROM t GROUP BY k", case("row_number() OVER (PARTITION BY k % 10 ORDER BY max(v))")),
        format!("SELECT k, v, {} FROM t", case("rank() OVER (ORDER BY v // 1000)")),
        // The best rows of each group.
        format!("SELECT k, v, {of_rows} FROM t QUALIFY row_number() OVER (PARTITION BY k ORDER BY v DESC) = 1"),
        "SELECT k, max(v) AS v, arg_max(CASE WHEN v % 2 = 0 THEN 'the largest one is even' ELSE 'the largest one is odd' END, v) AS s FROM t GROUP BY k".into(),
        // A recursion, with and without rows that are left out.
        "SELECT * FROM (WITH RECURSIVE r (k, v, s) AS (SELECT 0::BIGINT, 0::BIGINT, 'this is where it starts' UNION ALL SELECT k, v + 1, CASE WHEN v % 2 = 0 THEN 'after an even number' ELSE 'after an odd number' END FROM r WHERE v < 200) SELECT * FROM r)".into(),
        "SELECT * FROM (WITH RECURSIVE r (k, v, s) AS (SELECT 0::BIGINT, 0::BIGINT, 'this is where it starts' UNION SELECT t.k, t.v, CASE WHEN r.v = 0 THEN 'right after the start' ELSE 'some steps after that' END FROM r JOIN t ON t.v = r.v + 7) SELECT * FROM r)".into(),
    ]
}

#[test]
fn constants_that_others_read() {
    let column = |name, value: &dyn Fn(i64) -> i64| TestColumn::new(name, Type::Int64, (0..ROWS).map(|row| Some(value(row))).collect(), false);
    let columns = [column("k", &|row| row % KEYS), column("v", &|row| row)];
    let mut engines: Vec<(&str, InTime)> = sorting_engines().into_iter().chain(grouping_engines()).collect();
    // With many chunks, and with each of them on disk.
    let results = ResultOptions { chunk: 64, gathered: 0, ..Default::default() };
    engines.push(("small chunks", Engine::new(Options { results, ..options() }).into()));
    engines.push(("small chunks on disk", Engine::new(Options { results, spill: all_on_disk(1), ..options() }).into()));
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", table(&columns)));
    let mut plain = Engine::new(options());
    plain.add("t", table(&columns));
    for query in queries() {
        // Without anybody else who reads them.
        let expected = rows(&plain, &format!("SELECT k, v, s FROM ({query}) ORDER BY v")).unwrap_or_else(|error| panic!("{query}: {error}")).1;
        assert!(!expected.is_empty() && !expected.iter().any(|row| row.contains("??")), "{query}: {expected:?}");
        let readers = [
            "SELECT k, v, s FROM w WHERE (SELECT count(*) FROM w) > 0 ORDER BY v",
            "SELECT w.k, w.v, o.s FROM w JOIN w AS o ON o.v = w.v WHERE (SELECT max(s) FROM w) > '' ORDER BY w.v",
            "SELECT k, v, s FROM w WHERE v <= (SELECT max(v) FROM w) AND s IN (SELECT s FROM w) ORDER BY v",
        ];
        for (name, engine) in &engines {
            for reader in readers {
                let sql = format!("WITH w AS ({query}) {reader}");
                let found = rows(engine, &sql).unwrap_or_else(|error| panic!("{name}: {sql}: {error}")).1;
                let different = found.iter().zip(&expected).find(|(found, expected)| found != expected);
                assert!(found.len() == expected.len() && different.is_none(), "{name}: {sql}: {} rows instead of {}, and {different:?}", found.len(), expected.len());
            }
        }
    }
    // What they should be, in two of them.
    let first = |query: &str| rows(&plain, query).unwrap().1;
    assert_eq!(first(&format!("SELECT s, count(*) FROM ({}) GROUP BY s ORDER BY s", queries()[0])), [format!("{} 200", PLACES[1]), format!("{} 500", PLACES[0])]);
    assert_eq!(first(&format!("SELECT s, count(*) FROM ({}) GROUP BY s ORDER BY s", queries()[21])), [format!("{} 1600", PLACES[2]), format!("{} 700", PLACES[1]), format!("{} 700", PLACES[0])]);
}
