//! Approximate counts. With few different values, they are exact, and otherwise they have to be close.

use crate::{common::*, memory::table};
use runtime::{Engine, Filtering, MemoryColumn, MemoryTable, OptimizerOptions, Options, Type};
use std::collections::HashSet;

/// Engines that count with sketches, no matter how few rows there are.
fn engines() -> Vec<Engine> {
    let engine = |threads: usize, filtering| Engine::new(Options { threads, filtering, optimizer: OptimizerOptions { sketch_from: Some(0), ..Default::default() }, ..Default::default() });
    vec![engine(1, Filtering::Adaptive), engine(3, Filtering::First), engine(4, Filtering::Together)]
}

fn numbers(engine: &Engine, sql: &str) -> Vec<Vec<i64>> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string().parse().unwrap()).collect()).collect()
}

/// Of all types, with nulls and filters, and next to other aggregates.
#[test]
fn few_values_are_exact() {
    for seed in random::seeds("SKETCH_SEED", "SKETCH_TABLES", 5) {
        let mut random = Random(seed);
        let rows = *random.pick(&[0, 1, 300, 3000, 4000]);
        let columns = columns(rows, seed);
        for mut engine in engines() {
            engine.add("t", table(&columns));
            for column in &columns {
                for filter in ["", " WHERE small32_some > 20"] {
                    let name = &column.name;
                    let sql = |count: &str| format!("SELECT {count}({name}), count(*), approx_count_distinct(small32_some), min(small64_none) FROM t{filter}");
                    let result = engine.query(&sql("approx_count_distinct")).unwrap();
                    let exact: Vec<i64> = result.rows.iter().next().unwrap().take(3).map(|value| value.unwrap().to_string().parse().unwrap()).collect();
                    let expected = numbers(&engine, &format!("SELECT count(DISTINCT {name}), count(*), count(DISTINCT small32_some) FROM t{filter}"));
                    assert_eq!([exact], expected[..], "seed {seed}, {name}{filter}");
                }
            }
        }
    }
}

/// Quantiles of a sample. As long as all values are in there, they are exact.
#[test]
fn quantiles_of_few_values_are_exact() {
    for seed in random::seeds("SKETCH_SEED", "SKETCH_TABLES", 5) {
        let mut random = Random(seed);
        let rows = *random.pick(&[0, 1, 2, 300, 5000]);
        let columns = columns(rows, seed);
        for mut engine in engines() {
            engine.add("t", table(&columns));
            for column in columns.iter().filter(|column| !matches!(column.ty, Type::Text | Type::Boolean)) {
                for filter in ["", " WHERE small32_some > 20"] {
                    let text = |result: runtime::QueryResult| result.rows.iter().next().unwrap().map(|value| value.map(|value| value.to_string())).collect::<Vec<_>>();
                    let name = &column.name;
                    let sampled = format!("SELECT approx_quantile({name}, [0, 0.1, 0.5, 0.75, 1])::VARCHAR, approx_median({name})::VARCHAR, count(*), max(small64_none) FROM t{filter}");
                    // Something that needs groups makes all of them exact.
                    let exact = sampled.replace("count(*)", "count(*), string_agg('')");
                    let [sampled, exact] = [&sampled, &exact].map(|sql| text(engine.query(&sql.replace("string_agg('')", "string_agg('', '')")).unwrap()));
                    assert_eq!([&sampled[..3], &sampled[3..]].concat(), [&exact[..3], &exact[4..]].concat(), "seed {seed}, {name}{filter}");
                }
            }
        }
    }
}

/// The rank is hardly ever off by more than 1%.
#[test]
fn quantiles_of_many_values_are_close() {
    const ROWS: i64 = 1_000_000;
    let column = |value: &dyn Fn(i64) -> i64| MemoryColumn::typed(Type::Int64, &(0..ROWS).map(value).collect::<Vec<_>>());
    let columns = vec![("sorted".to_string(), column(&|row| row)), ("mixed".into(), column(&|row| row * 7919 % ROWS))];
    for mut engine in engines() {
        engine.add("t", MemoryTable::new(columns.clone()));
        for name in ["sorted", "mixed"] {
            for (part, filter, most) in [(0.5, "", 1.0), (0.01, "", 1.0), (0.99, "", 1.0), (0.5, " WHERE mixed % 10 = 3", 1.0), (0.5, " WHERE sorted < 500000", 0.5), (0.9, " WHERE mixed < 20000", 0.02)] {
                let found = numbers(&engine, &format!("SELECT approx_quantile({name}, {part}) FROM t{filter}"))[0][0];
                // If the filter is about the other column, all of this one can come.
                let most = if filter.contains(name) { most } else { 1.0 };
                let error = found as f64 / (ROWS as f64 * most) - part;
                assert!(error.abs() < if most < 0.1 || filter.contains("20000") { 0.03 } else { 0.012 }, "{name}, {part}{filter}: {found}");
            }
        }
    }
}

/// The error is hardly ever above 3%, which is almost four times the usual one.
#[test]
fn many_values_are_close() {
    const ROWS: i64 = 300_000;
    let column = |value: &dyn Fn(i64) -> i64| MemoryColumn::typed(Type::Int64, &(0..ROWS).map(value).collect::<Vec<_>>());
    let texts: Vec<Option<String>> = (0..ROWS).map(|row| (row % 3 > 0).then(|| format!("https://example.com/{}", row / 2))).collect();
    let different = texts.iter().flatten().collect::<HashSet<_>>().len() as i64;
    let columns = vec![("row".to_string(), column(&|row| row)), ("half".into(), column(&|row| row / 2 * 1000)), ("s".into(), MemoryColumn::text(&texts))];
    let mut results = vec![];
    for mut engine in engines() {
        engine.add("t", MemoryTable::new(columns.clone()));
        let result = numbers(&engine, "SELECT approx_count_distinct(row), approx_count_distinct(half), approx_count_distinct(s), approx_count_distinct(row % 1000), sum(row) FROM t");
        for (estimate, exact) in result[0].iter().zip([ROWS, ROWS / 2, different]) {
            assert!((estimate - exact).abs() * 100 < exact * 3, "{estimate} instead of {exact}");
        }
        assert_eq!(result[0][3..], [1000, ROWS * (ROWS - 1) / 2]);
        results.push(result);
        // It's an ordinary number for everything around it.
        assert_eq!(numbers(&engine, "SELECT approx_count_distinct(row) + 1, (SELECT approx_count_distinct(row) FROM t) + 1 FROM t WHERE row < 100"), [[101, results[0][0][0] + 1]]);
        assert_eq!(numbers(&engine, "SELECT count(*) FROM t WHERE row < (SELECT approx_count_distinct(row) FROM t WHERE row < 1000)"), [[1000]]);
        // With groups, and next to exact counts, it's exact.
        assert_eq!(numbers(&engine, "SELECT row % 2 AS k, approx_count_distinct(half) FROM t GROUP BY k ORDER BY k"), [[0, ROWS / 2], [1, ROWS / 2]]);
        assert_eq!(numbers(&engine, "SELECT approx_count_distinct(row), count(DISTINCT half) FROM t"), [[ROWS, ROWS / 2]]);
        assert_eq!(numbers(&engine, "SELECT max(n) FROM (SELECT approx_count_distinct(row) AS n FROM t) AS u"), [[ROWS]]);
        // Over a join, an outer join, several tables, and an order, it's about the same values.
        for from in ["t AS a JOIN t AS b ON b.row = a.row", "(SELECT row FROM t WHERE row % 2 = 0 UNION ALL SELECT row FROM t WHERE row % 2 = 1) AS a", "(SELECT row FROM t ORDER BY s, row) AS a", "t AS a LEFT JOIN (SELECT half, count(*) AS n FROM t GROUP BY half) AS b ON b.half = a.row"] {
            assert_eq!(numbers(&engine, &format!("SELECT approx_count_distinct(a.row), count(*) FROM {from}")), [[results[0][0][0], ROWS]], "{from}");
        }
        // An estimate can be larger than the number of rows, and nothing may rely on the opposite.
        let mut larger = 0;
        for rows in [20_000, 50_000, 90_000, 150_000, 210_000, 250_000] {
            let estimate = numbers(&engine, &format!("SELECT approx_count_distinct(row) FROM t WHERE row < {rows}"))[0][0];
            larger += (estimate > rows) as usize;
            let sql = format!("WITH some AS (SELECT row FROM t WHERE row < {rows}) SELECT count(*), (SELECT approx_count_distinct(row) FROM some) > {rows} FROM t WHERE row < (SELECT approx_count_distinct(row) FROM some)");
            let result = engine.query(&sql).unwrap();
            let row: Vec<String> = result.rows.iter().next().unwrap().map(|value| value.unwrap().to_string()).collect();
            assert_eq!(row, [estimate.to_string(), (estimate > rows).to_string()], "{rows} rows");
        }
        assert!(larger > 0);
    }
    // It doesn't depend on how threads share the rows.
    assert!(results.windows(2).all(|pair| pair[0] == pair[1]), "{results:?}");
}
