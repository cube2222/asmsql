//! Groups that rows find by the codes of their keys, see `groups/by_code.rs` in `runtime`. Random files with groups are in `random_files.rs`.

use crate::common::*;
use runtime::{ByCode, Engine, GroupOptions, Options, rows_by_code};

/// Everything about keys that have codes: several of them, nulls, entries without rows, codes that get wider within a row group, and what can't be done by code.
#[test]
fn groups_by_code() {
    let directory = Directory::new("groups-by-code-test");
    let path = |name: &str| directory.0.join(format!("{name}.parquet")).display().to_string();
    // In `wide`, new values keep coming, so later pages have wider codes. `late` has none at first, and `rare` only a few values that aren't null.
    let columns = "i, i % 5 AS k, CASE WHEN i % 7 > 0 THEN i % 5 END AS n, CASE WHEN i >= 3000 THEN i % 3 END AS late, CASE WHEN i % 1000 = 7 THEN i // 1000 END AS rare,
        sqrt(i)::INTEGER AS wide, i % 1500 AS many, (i * 7919) % 100000 AS different, (i % 9) / 4 AS f, DATE '2024-01-01' + (i % 400)::INTEGER AS day,
        CASE i % 6 WHEN 3 THEN 'three' WHEN 4 THEN NULL WHEN 5 THEN 'a text that is longer than others' ELSE (i % 6)::VARCHAR END AS s, 'number ' || sqrt(i)::INTEGER AS wide_text, i % 100 AS v";
    duckdb(&format!("COPY (SELECT {columns} FROM range(30000) AS r(i)) TO '{}' (ROW_GROUP_SIZE 8192); COPY (SELECT {columns} FROM range(30000) AS r(i)) TO '{}' (ROW_GROUP_SIZE 30000, PARQUET_VERSION v2, COMPRESSION zstd);", path("small"), path("large")));

    let by_code = [
        "SELECT k, count(*), sum(v) FROM t GROUP BY k",
        "SELECT n, count(*), sum(v), min(v), max(v), avg(v) FROM t GROUP BY n",
        "SELECT late, count(*), sum(v) FROM t GROUP BY late",
        "SELECT rare, count(*) FROM t GROUP BY rare",
        "SELECT wide, count(*), sum(v) FROM t GROUP BY wide",
        "SELECT f, count(*), sum(v) FROM t GROUP BY f",
        "SELECT s, count(*), min(i), max(day) FROM t GROUP BY s",
        "SELECT wide_text, sum(v), sum(v / 4) FROM t GROUP BY wide_text",
        "SELECT many, stddev(v), bit_or(v) FROM t GROUP BY many",
        // Several keys, of different types.
        "SELECT k, s, count(*), sum(v) FROM t GROUP BY k, s",
        "SELECT s, n, late, count(*) FROM t GROUP BY s, n, late",
        "SELECT rare, s, k, n, count(*), sum(v) FROM t GROUP BY rare, s, k, n",
        // They are calculated, or only a part of something.
        "SELECT k + 1, k * 2, count(*) FROM t GROUP BY k + 1, k * 2",
        "SELECT date_trunc('month', day), s, count(*) FROM t GROUP BY ALL",
        "SELECT upper(s), length(s), s, count(*) FROM t GROUP BY ALL",
        "SELECT k + n, count(*) FROM t GROUP BY k + n",
        "SELECT coalesce(n, k), count(*) FROM t GROUP BY 1",
        // With filters, also about a text that's a key, and with entries that no row has anymore.
        "SELECT k, s, count(*) FROM t WHERE i % 5 <> 2 AND v < 50 GROUP BY k, s",
        "SELECT s, count(*), sum(v) FROM t WHERE s <> 'three' GROUP BY s",
        "SELECT s, count(*) FROM t WHERE length(s) > 1 AND i < 9000 GROUP BY s",
        "SELECT k, count(*) FROM t WHERE i BETWEEN 8000 AND 8200 GROUP BY k",
        "SELECT many, count(*) FROM t WHERE v = 3 GROUP BY many",
        // Different values, and groups of groups.
        "SELECT count(DISTINCT wide) FROM t",
        "SELECT count(DISTINCT s), min(s) FROM (SELECT DISTINCT s FROM t)",
        "SELECT DISTINCT s, k FROM t",
        "SELECT k, count(DISTINCT s) FROM t GROUP BY k",
        "SELECT s, count(DISTINCT k), sum(v) FROM t GROUP BY s",
        "SELECT n, count(*) FROM (SELECT many, count(*) AS n FROM t GROUP BY many) GROUP BY n",
        "SELECT k, s, count(*), sum(v) FROM t GROUP BY ROLLUP (k, s)",
        "SELECT k, count(*) AS n FROM t GROUP BY k HAVING sum(v) > 100",
    ];
    let others = [
        // The key is also a value, the values need their texts or the order of the rows, or there are too many places.
        "SELECT k, sum(k), sum(v) FROM t GROUP BY k",
        "SELECT n, count(n), count(*) FROM t GROUP BY n",
        "SELECT count(DISTINCT wide), count(DISTINCT s) FROM t",
        "SELECT k, count(*) FROM t WHERE k < 3 GROUP BY k",
        "SELECT k, min(s), max(wide_text) FROM t GROUP BY k",
        "SELECT s, max(s), count(*) FROM t GROUP BY s",
        "SELECT k, string_agg(DISTINCT s, ',' ORDER BY s) FROM t GROUP BY k",
        "SELECT k, median(v) FROM t GROUP BY k",
        "SELECT many, wide, s, count(*) FROM t GROUP BY many, wide, s",
        "SELECT different, count(*), sum(v) FROM t GROUP BY different",
        "SELECT i, count(*) FROM t GROUP BY i HAVING i < 10",
        "SELECT different // 7, k, sum(v) FROM t GROUP BY 1, 2",
    ];
    let all: Vec<String> = by_code.iter().chain(&others).map(|sql| sql.to_string()).collect();
    let expected = expected(&format!("CREATE TABLE t AS SELECT * FROM '{}';\n", path("small")), &all);
    for file in ["small", "large"] {
        for (when, threads) in [(ByCode::Always, 1), (ByCode::Always, 3), (ByCode::Adaptive, 1), (ByCode::Never, 1)] {
            let mut engine = Engine::new(Options { threads, groups: GroupOptions { by_code: when, ..Default::default() }, ..Default::default() });
            engine.add("t", engine.open(&[path(file)]).unwrap());
            let mut unused = vec![];
            for (number, (sql, expected)) in all.iter().zip(&expected).enumerate() {
                let before = rows_by_code();
                check(&format!("{sql} -- {file}, {when:?}, {threads} threads"), engine.query(sql), expected);
                // Other tests can run at the same time.
                unused.extend((number < by_code.len() && rows_by_code() == before).then_some(sql));
            }
            assert!(when != ByCode::Always || unused.is_empty(), "these don't use codes in {file}: {unused:#?}");
            // A key that can't be calculated is only an error if a row has it.
            let error = engine.query("SELECT s::INTEGER, count(*) FROM t WHERE i % 6 < 4 GROUP BY 1").unwrap_err().to_string();
            assert!(error.contains("three"), "{error}");
            let sql = "SELECT s::INTEGER, count(*) FROM t WHERE i % 6 < 3 GROUP BY 1";
            assert_eq!(rows(&engine.query(sql).unwrap()).len(), 3);
            // So is a sum that's too large.
            assert!(engine.query("SELECT k, sum(i * 1000000000000000) FROM t GROUP BY k").is_err());
        }
    }
}
