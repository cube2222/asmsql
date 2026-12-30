//! `SUMMARIZE`. Everything in there is compared with queries for each of its columns, and some of it with DuckDB.

use crate::{common::*, conveniences::check_errors_of, memory::table, subqueries::compare_fixed};
use runtime::{Engine, Filtering, Options, Type};

/// The cells of a result as texts.
fn cells(engine: &Engine, sql: &str) -> Vec<Vec<String>> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{error}: {sql}"));
    result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect()
}

/// The last digits of a sum of floats depend on the order.
fn is_same(ours: &str, expected: &str) -> bool {
    let [a, b] = [ours, expected].map(str::parse::<f64>);
    ours == expected || a.is_ok_and(|a| b.is_ok_and(|b| (a - b).abs() <= 1e-9 * a.abs().max(b.abs())))
}

/// With so few rows, nothing is only approximate. There are more columns than a single query can have, and structs and maps need groups.
#[test]
fn all_columns() {
    let engine = |threads: usize, filtering| Engine::new(Options { threads, filtering, ..Default::default() });
    for seed in random::seeds("SUMMARY_SEED", "SUMMARY_TABLES", 4) {
        let rows = *Random(seed).pick(&[0, 1, 300, 3000]);
        let columns = columns(rows, seed);
        for mut engine in [engine(1, Filtering::Adaptive), engine(3, Filtering::First), engine(4, Filtering::Together)] {
            engine.add("t", table(&columns));
            let more = [
                ("days", "DATE '2024-01-01' + small32_some"), ("moments", "TIMESTAMP '2024-01-01' + to_hours(small32_some)"), ("zoned", "(TIMESTAMP '2024-01-01' + to_hours(small32_some))::TIMESTAMPTZ"), ("times", "TIME '10:00' + to_minutes(small32_some)"),
                ("intervals", "to_hours(small32_some)"), ("decimals", "small32_some::DECIMAL(12, 3) / 7"), ("large", "small32_some::DECIMAL(38, 2)"), ("small", "small32_some::SMALLINT"), ("lists", "[small32_some, 5]"), ("structs", "{'a': small32_some, 'b': random_text_never}"),
                ("maps", "MAP {'a': small32_some}"), ("json", "json_object('a', small32_some)"), ("nothing", "NULL::INTEGER"),
            ];
            let names: Vec<&str> = columns.iter().map(|column| &column.name[..]).chain(more.iter().map(|(name, _)| *name)).collect();
            let more: Vec<String> = more.iter().map(|(name, value)| format!("{} AS {name}", value.replace("random_text_never", &columns.iter().find(|column| column.ty == Type::Text).unwrap().name))).collect();
            // All of them twice.
            let again: Vec<String> = names.iter().map(|name| format!("{name} AS {name}_again")).collect();
            let view = format!("CREATE VIEW v AS SELECT *, {} FROM (SELECT *, {} FROM t); ", again.join(", "), more.join(", "));
            for filter in ["", " WHERE small32_some > 20"] {
                let summary = cells(&engine, &format!("{view}SUMMARIZE SELECT * FROM v{filter}"));
                assert_eq!(summary.len(), 2 * names.len());
                assert!(summary.iter().zip(names.iter().map(|name| name.to_string()).chain(names.iter().map(|name| format!("{name}_again")))).all(|(row, name)| row[0] == name));
                let types = cells(&engine, &format!("{view}DESCRIBE SELECT * FROM v"));
                assert!(summary.iter().zip(&types).all(|(row, described)| row[..2] == described[..]));
                for (row, again) in summary.iter().zip(&summary[names.len()..]) {
                    assert!(row[1..].iter().zip(&again[1..]).all(|(a, b)| is_same(a, b)), "seed {seed}{filter}: {row:?} and {again:?}");
                    let (name, ty) = (&row[0], &row[1][..]);
                    let is_number = ["TINYINT", "SMALLINT", "INTEGER", "BIGINT", "UBIGINT", "FLOAT", "DOUBLE"].contains(&ty) || ty.starts_with("DECIMAL");
                    let average = match ty {
                        "DATE" | "TIMESTAMP" => "make_timestamp(avg(epoch_us(x::TIMESTAMP))::BIGINT)",
                        "TIMESTAMP WITH TIME ZONE" => "make_timestamp(avg(epoch_us(x))::BIGINT) AT TIME ZONE 'UTC'",
                        _ if is_number || ty == "TIME" => "avg(x)",
                        _ => "NULL",
                    };
                    let quantiles = if average == "NULL" { ["NULL"; 3] } else { ["approx_quantile(x, 0.25)", "approx_quantile(x, 0.5)", "approx_quantile(x, 0.75)"] };
                    let spread = if is_number { "stddev(x)" } else { "NULL" };
                    let of_values = [&["min(x)", "max(x)", "count(DISTINCT x)", average, spread][..], &quantiles, &["count(*)", "round(100 * (count(*) - count(x)) / nullif(count(*), 0), 2)::DECIMAL(9, 2)"]].concat();
                    let expected = cells(&engine, &format!("{view}SELECT {} FROM (SELECT {name} AS x FROM v{filter})", of_values.iter().map(|value| format!("({value})::VARCHAR")).collect::<Vec<_>>().join(", ")));
                    assert!(row[2..].iter().zip(&expected[0]).all(|(ours, expected)| is_same(ours, expected)), "seed {seed}, {name}{filter}: {row:?} instead of {expected:?}");
                }
            }
        }
    }
}

/// Wherever a query can be. The other columns are about random numbers in DuckDB.
#[test]
fn within_others() {
    // Our files have other types of whole numbers.
    let exact = "column_name, min, max, count, null_percentage";
    let queries = [
        format!("SELECT {exact} FROM (SUMMARIZE a)"),
        format!("SELECT {exact} FROM (SUMMARIZE SELECT * FROM a WHERE x > 5)"),
        format!("SELECT {exact} FROM (SUMMARIZE SELECT k, count(*) AS n, max(s) FROM a GROUP BY k)"),
        format!("SELECT {exact} FROM (SUMMARIZE (SELECT a.x, b.s FROM a JOIN b ON a.k = b.k))"),
        format!("WITH t AS (SELECT * FROM b), u AS (SUMMARIZE t) SELECT {exact} FROM u WHERE null_percentage > 5"),
        "SELECT a.id, s.max FROM a, (SUMMARIZE SELECT x FROM b) AS s WHERE a.x = s.max::INTEGER".into(),
        "SELECT count(*) FROM (SUMMARIZE a) AS s JOIN (SUMMARIZE b) AS t ON s.column_name = t.column_name AND s.min = t.min".into(),
        "SELECT id, (SELECT count(*) FROM (SUMMARIZE a) WHERE count > b.id) FROM b".into(),
    ];
    compare_fixed("summaries", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// What DuckDB doesn't have, or only in another way.
#[test]
fn other_ways_to_write_it() {
    let engine = Engine::new(Options { threads: 2, ..Default::default() });
    let run = |sql: &str| cells(&engine, sql);
    let numbers = [["a", "INTEGER", "1", "3", "3", "2.0", "1.0", "2", "2", "2", "4", "25.00"]];
    let values = "(VALUES (1), (2), (3), (NULL)) AS t (a)";
    for sql in [
        format!("SUMMARIZE {values}"), format!("SUMMARIZE FROM {values}"), format!("summarize SELECT * FROM {values}"), format!("(SUMMARIZE {values})"), format!("FROM (SUMMARIZE {values})"), format!("CREATE VIEW v AS SUMMARIZE {values}; FROM v"),
        format!("CREATE VIEW v AS FROM {values}; SUMMARIZE v"), format!("SUMMARIZE WITH q AS (FROM {values}) FROM q"),
    ] {
        assert_eq!(run(&sql), numbers, "{sql}");
    }
    assert_eq!(run(&format!("SUMMARIZE {values} WHERE a > 1 LIMIT 1"))[0][2..5], ["2", "2", "1"]);
    assert_eq!(run(&format!("SUMMARIZE (SUMMARIZE {values})")).len(), 12);
    assert_eq!(run(&format!("DESCRIBE SUMMARIZE {values}"))[11], ["null_percentage", "DECIMAL(9,2)"]);
    assert_eq!(run("SELECT summarize, count(summarize) FROM (SELECT 5 AS summarize) GROUP BY 1"), [["5", "1"]]);
    check_errors_of(&engine, &[("SUMMARIZE", "SUMMARIZE"), ("SUMMARIZE nothing", "there is no table `nothing`"), ("SUMMARIZE SELECT x", "there is no column `x`")]);
}
