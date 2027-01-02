//! `PIVOT` and `UNPIVOT`, and other ways to turn columns into rows. Compared with DuckDB.

use crate::{common::*, conveniences::{check_errors_of, rows}, subqueries::compare_fixed};
use runtime::{Cancel, Engine, MemoryColumn, MemoryTable, Type};

#[test]
fn values_as_columns() {
    compare_fixed("pivots", &[
        "SELECT * FROM (SELECT k, m, x FROM a) PIVOT (sum(x) FOR m IN (0, 1, 2, 7))",
        "SELECT * FROM (SELECT k, s, money FROM a) PIVOT (max(money) AS best, count(*) FOR s IN ('one' AS first, 'x', ''))",
        "SELECT * FROM a PIVOT (min(day), avg(y) AS y FOR k IN (1, 2) m IN (3, 4, 5) GROUP BY s)",
        "SELECT * FROM a PIVOT (count(x) FOR m IN (1, 2) GROUP BY k, s) AS p WHERE p.k > 2",
        "SELECT p.a, p.b, c.x FROM (SELECT k, m, x FROM a) PIVOT (sum(x) FOR m IN (0, 1)) AS p (key, a, b) JOIN c ON c.id = p.key",
        "FROM b PIVOT (sum(y) FILTER (WHERE x > 3) FOR s IN ('x', 'two') GROUP BY k)",
        // Which values there are comes first.
        "PIVOT (SELECT k, m, x FROM a WHERE m IS NOT NULL) ON m USING sum(x)",
        "PIVOT a ON s USING count(*) GROUP BY k",
        "PIVOT a ON k USING max(day) AS last, sum(money) / 2 AS half GROUP BY m, s",
        "PIVOT b ON k, m IN (1, 2) USING sum(x) GROUP BY s",
        "PIVOT b ON x > 10 USING count(*) GROUP BY k",
        "PIVOT b ON date_trunc('month', day) USING count(*), min(id) GROUP BY m",
        "PIVOT (SELECT s, k FROM a) ON k",
        "PIVOT a ON money::VARCHAR USING count(*) GROUP BY k",
        "WITH t AS (SELECT * FROM a WHERE x > 5), p AS (PIVOT t ON m USING sum(x) GROUP BY k) SELECT count(*), sum(k) FROM p",
        "SELECT count(*) FROM (PIVOT a ON m USING sum(x) GROUP BY k) p JOIN (PIVOT b ON s USING count(*) GROUP BY k) q ON p.k = q.k",
        "SELECT id, (SELECT count(*) FROM (PIVOT c ON m USING sum(x) GROUP BY k) p WHERE p.k = a.k) FROM a",
        // No row at all.
        "PIVOT (SELECT * FROM a WHERE x > 1000) ON m USING sum(x) GROUP BY k",
    ]);
}

#[test]
fn columns_as_rows() {
    compare_fixed("unpivots", &[
        "SELECT * FROM (SELECT id, x, k FROM a) UNPIVOT (value FOR name IN (x, k))",
        "SELECT * FROM (SELECT id, x, k, y FROM a) UNPIVOT INCLUDE NULLS (value FOR name IN (x AS 'the x', k, y))",
        "SELECT name, count(*), sum(value) FROM (UNPIVOT a ON k, m, x, y INTO NAME name VALUE value) GROUP BY name",
        "UNPIVOT (SELECT id, s FROM a) ON s",
        "UNPIVOT (SELECT id, k, m, y FROM a) ON COLUMNS(* EXCLUDE (id)) INTO NAME n VALUE v",
        "UNPIVOT (SELECT id, k, m, x, y FROM a) ON (k, m) AS first, (x, y) AS second INTO NAME n VALUE v, w",
        "SELECT * FROM (UNPIVOT (SELECT id, k, m FROM a) ON k, m INTO NAME n VALUE v) PIVOT (max(v) FOR n IN ('k', 'm'))",
        "PIVOT (UNPIVOT (SELECT id, k, m FROM a) ON k, m INTO NAME n VALUE v) ON n USING max(v) GROUP BY id",
        // In standard SQL.
        "SELECT a.id, v.name, v.value FROM a CROSS JOIN LATERAL (VALUES ('x', a.x), ('k', a.k), ('both', a.x + a.k)) AS v(name, value)",
        "SELECT v.name, sum(v.value), count(*) FROM a, LATERAL (VALUES ('x', x), ('k', k)) AS v(name, value) WHERE v.value > 3 GROUP BY v.name",
        "SELECT a.id, v.value FROM a LEFT JOIN LATERAL (VALUES (a.x), (a.k)) AS v(value) ON v.value > 7",
        "SELECT a.id, v.value, w.other FROM a CROSS JOIN LATERAL (VALUES (a.x + 1)) AS v(value) CROSS JOIN LATERAL (VALUES (v.value * 2), (NULL)) AS w(other)",
        "SELECT a.id, b.id, v.value FROM a JOIN b ON a.k = b.k CROSS JOIN LATERAL (VALUES (a.x), (b.x)) AS v(value) WHERE v.value % 3 = 0",
        "SELECT id, (SELECT max(v) FROM (VALUES (a.x), (a.k), (a.m)) AS t(v)) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b, LATERAL (VALUES (b.x), (a.x)) AS v(v) WHERE b.k = a.k AND v.v > 20)",
    ]);
}

fn tables() -> Engine {
    let mut engine = engine();
    let quarters = ["Q2", "Q1", "Q2", "Q3", "Q1"].map(Some);
    engine.add("sales", MemoryTable::new(vec![
        ("name".into(), MemoryColumn::text(&["ann", "ann", "bob", "bob", "ann"].map(Some))),
        ("quarter".into(), MemoryColumn::text(&quarters)),
        ("Amount".into(), MemoryColumn::nullable(Type::Int32, &[Some(5), Some(7), None, Some(1), Some(2)])),
    ]));
    engine.add("wide", MemoryTable::new(vec![
        ("id".into(), MemoryColumn::int64(&[1, 2])),
        ("a".into(), MemoryColumn::nullable(Type::Int32, &[Some(5), None])),
        ("b".into(), MemoryColumn::nullable(Type::Int32, &[Some(6), Some(7)])),
        ("s".into(), MemoryColumn::text(&["x", "y"].map(Some))),
    ]));
    engine
}

#[test]
fn names() {
    let engine = tables();
    for (sql, expected, values) in [
        ("PIVOT sales ON quarter USING sum(amount) ORDER BY name", "name Q1 Q2 Q3", ["ann 9 5 NULL", "bob NULL NULL 1"]),
        ("PIVOT sales ON quarter USING sum(amount) AS total, count(*) GROUP BY name ORDER BY name", "name Q1_total Q1_count(*) Q2_total Q2_count(*) Q3_total Q3_count(*)", ["ann 9 2 5 1 NULL 0", "bob NULL 0 NULL 1 1 1"]),
        ("SELECT * FROM sales PIVOT (sum(amount) AS total FOR quarter IN ('Q1' AS first, 'Q9')) ORDER BY name", "name first_total Q9_total", ["ann 9 NULL", "bob NULL NULL"]),
        ("SELECT * FROM sales PIVOT (sum(amount) FOR quarter IN ('Q1', 'Q3') DEFAULT ON NULL (0)) ORDER BY name", "name Q1 Q3", ["ann 9 0", "bob 0 1"]),
        ("SELECT * FROM sales PIVOT (sum(amount) FOR quarter IN (ANY ORDER BY quarter)) ORDER BY name", "name Q1 Q2 Q3", ["ann 9 5 NULL", "bob NULL NULL 1"]),
        ("SELECT * FROM sales PIVOT (sum(amount) FOR quarter IN (SELECT DISTINCT quarter FROM sales WHERE quarter > 'Q1')) ORDER BY name", "name Q2 Q3", ["ann 5 NULL", "bob NULL 1"]),
        // In the order of the values. DuckDB sorts them as texts, so 12 would come before 5.
        ("PIVOT (SELECT name, 'all' AS \"all\", amount + 5 AS n FROM sales WHERE amount > 0) ON n USING count(*) ORDER BY name", "name all 6 7 10 12", ["ann all 0 1 1 1", "bob all 1 0 0 0"]),
        ("UNPIVOT wide ON a, b ORDER BY id, name LIMIT 2", "id s name value", ["1 x a 5", "1 x b 6"]),
        ("SELECT * EXCLUDE (s) FROM wide UNPIVOT (v FOR n IN (a, b)) AS u WHERE u.id = 1 ORDER BY u.n", "id n v", ["1 a 5", "1 b 6"]),
    ] {
        let (names, rows) = rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!((&names[..], &rows[..]), (expected, &values.map(String::from)[..]), "{sql}");
    }
    // The columns are only known once the values are.
    let mut results = vec![];
    engine.run_all("CREATE VIEW v AS PIVOT sales ON quarter USING sum(amount); SELECT \"Q3\" FROM v WHERE \"Q1\" IS NULL", &Cancel::new(), |result| results.push(result.rows.len())).unwrap();
    assert_eq!(results, [1]);
    let plan = rows(&engine, "EXPLAIN PIVOT sales ON quarter USING sum(amount)").unwrap().1.join("\n");
    assert!(plan.contains("quarter"), "{plan}");
    // All of it is a normal name otherwise.
    assert_eq!(rows(&engine, "SELECT pivot + 1 AS unpivot FROM (SELECT 1 AS pivot) AS t").unwrap().1, ["2"]);
}

#[test]
fn errors() {
    check_errors_of(&tables(), &[
        ("PIVOT sales ON quarter USING amount", "must be an aggregate"),
        ("PIVOT sales ON nothing USING sum(amount)", "nothing"),
        ("PIVOT sales ON quarter USING sum(amount) GROUP BY nothing", "nothing"),
        ("DESCRIBE PIVOT sales ON quarter USING sum(amount)", "without a list of values"),
        ("PIVOT (SELECT i, i AS j FROM generate_series(1, 5000) AS t(i)) ON j USING count(*)", "more than 2000 columns"),
        ("UNPIVOT wide ON a, s", "choosing between"),
        ("UNPIVOT wide ON (a, b), s INTO NAME n VALUE v, w", "1 columns for 2 values"),
        ("SELECT * FROM sales PIVOT (sum(amount))", "FOR"),
        ("SELECT * FROM wide, LATERAL (VALUES (nothing)) AS v(x)", "nothing"),
    ]);
}
