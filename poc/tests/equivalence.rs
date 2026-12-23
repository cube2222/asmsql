//! Every query, plan and source must give the same result as DuckDB.

use poc::{duck, filter::{self, Plan}, group::{self, Probe, Strategy}, parquet::ParquetFile, strings::{self, Search}};
use std::{path::PathBuf, process::Command, sync::OnceLock};

const ROWS: usize = 300_007;

/// Generates a small dataset once per test run.
fn dir() -> &'static str {
    static DIR: OnceLock<String> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("data").display().to_string();
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/gen_data.sh");
        assert!(Command::new(script).args([&dir, &ROWS.to_string()]).output().unwrap().status.success());
        // `edge` has values that end in 'g' right before one whose length, 103, is also a 'g'.
        // Strings with short values, empty values, matches at both ends, and matches that only
        // appear across two neighboring values. One column has few distinct values, one has many.
        duck::query(None, &format!(
            "COPY (SELECT
                ['', 'google', 'goo', 'gle', 'xgoogle', 'googlegoogle', 'a longer string with google in it', 'ggooglee', 'nothing'][1 + (i * 7919 % 9)] AS few,
                few || CASE WHEN i % 3 = 0 THEN '' ELSE repeat('g', (i % 40)::int) || i END AS many,
                CASE WHEN i % 5 = 0 THEN 'key ' || (i * i % 1000) ELSE '' END AS phrase,
                CASE WHEN i % 2 = 0 THEN i || 'g' ELSE lpad(i::varchar, 103, 'x') END AS edge
            FROM range({ROWS}) r(i)) TO '{dir}/strings.parquet' (format parquet, compression snappy)"));
        dir
    })
}

fn ints(name: &str) -> ParquetFile {
    ParquetFile::open(format!("{}/ints_{name}.parquet", dir()))
}

fn int_sources() -> Vec<(&'static str, filter::Source)> {
    vec![
        ("memory", filter::Source::Memory(filter::load(&ints("plain")))),
        ("plain", filter::Source::Parquet(ints("plain"))),
        ("delta", filter::Source::Parquet(ints("delta"))),
    ]
}

#[test]
fn filter_and_aggregate() {
    let table = format!("'{}/ints_plain.parquet'", dir());
    let plans = [Plan::Fused { step: 4 }, Plan::Fused { step: 8 }, Plan::Fused { step: 16 }, Plan::Split];
    for limit in [1, 10_000, 500_000, 2_000_000] {
        let row = &duck::query(None, &format!(
            "SELECT coalesce(sum(v), 0), coalesce(sum(b::bigint * k), 0), coalesce(min(v), {}), coalesce(max(b), {}), count(*) FROM {table} WHERE a < {limit}", i64::MAX, i32::MIN))[0];
        let expected: Vec<i64> = row.iter().map(|v| v.parse().unwrap()).collect();
        for (name, source) in int_sources() {
            for plan in plans {
                for batch in [32, 1024, 4096] {
                    let context = format!("{name} {plan:?} limit {limit} batch {batch}");
                    let r = filter::run(&source, limit, true, plan, batch, 3);
                    assert_eq!(vec![r.sum_v, r.sum_bk, r.min_v, r.max_b as i64, r.count], expected, "wide {context}");
                    let r = filter::run(&source, limit, false, plan, batch, 3);
                    assert_eq!([r.sum_v, r.count], [expected[0], expected[4]], "narrow {context}");
                }
            }
        }
    }
}

const STRATEGIES: [Strategy; 6] = [
    Strategy::Adaptive { bits: 6, slots: 4096 },
    Strategy::Adaptive { bits: 6, slots: 65536 },
    Strategy::Partition { bits: 6 },
    Strategy::PreAggregate { bits: 1, slots: 4096 },
    Strategy::PreAggregate { bits: 6, slots: 65536 },
    Strategy::Shared { groups: ROWS },
];

fn check_groups(source: &group::Source, table: &str, key: &str, database: Option<&str>) {
    let row = &duck::query(database, &format!(
        "SELECT count(*), max(s), min(s), sum(s::hugeint * n) FROM (SELECT sum(v) AS s, count(*) AS n FROM {table} GROUP BY {key})"))[0];
    let expected: Vec<i128> = row.iter().map(|v| v.parse().unwrap()).collect();
    for strategy in STRATEGIES {
        for probe in [Probe::Fused, Probe::Split, Probe::SplitPrefetch] {
            let r = group::run(source, strategy, probe, 4);
            let actual = vec![r.groups as i128, r.max_sum as i128, r.min_sum as i128, r.sum_products];
            assert_eq!(actual, expected, "{table} {key} {strategy:?} {probe:?}");
        }
    }
}

#[test]
fn group_by_integer() {
    let database = format!("{}/ints.db", dir());
    let plain = ints("plain");
    let columns = filter::load(&plain);
    for shape in group::KEY_SHAPES {
        let keys = group::shape_keys(shape, &columns.k, &columns.v);
        check_groups(&group::Source::Memory { keys: &keys, values: &columns.v }, "keys", shape, Some(&database));
    }
    for file in [plain, ints("delta")] {
        check_groups(&group::Source::Parquet(&file), "ints", "k", Some(&database));
    }
}

fn check_strings(paths: &[String], column: &str, needle: &str) {
    let list = paths.iter().map(|p| format!("'{p}'")).collect::<Vec<_>>().join(",");
    let table = format!("read_parquet([{list}], binary_as_string = true)");
    let files = || paths.iter().map(ParquetFile::open).collect::<Vec<_>>();
    let expected: usize = duck::query(None, &format!("SELECT count(*) FROM {table} WHERE {column} LIKE '%{needle}%'"))[0][0].parse().unwrap();
    let top = duck::query(None, &format!(
        "SELECT hex({column}), count(*) AS c FROM {table} WHERE {column} <> '' GROUP BY {column} ORDER BY c DESC, {column} LIMIT 10"));
    for source in [strings::load(&files(), column), strings::Source::Parquet(files())] {
        for search in [Search::PerValue, Search::WholePage] {
            assert_eq!(strings::count_like(&source, column, needle, search, 3), expected, "{column} {search:?}");
        }
        let actual: Vec<_> = strings::top_counts(&source, column, 10, 3)
            .into_iter()
            .map(|(s, c)| vec![s.bytes().map(|b| format!("{b:02X}")).collect::<String>(), c.to_string()])
            .collect();
        assert_eq!(actual, top, "{column}");
    }
}

#[test]
fn synthetic_strings() {
    let path = format!("{}/strings.parquet", dir());
    for column in ["few", "many", "phrase", "edge"] {
        check_strings(std::slice::from_ref(&path), column, "google");
        check_strings(std::slice::from_ref(&path), column, "gg");
    }
}

/// Needs the ClickBench partitions in local/data/hits. See the README.
#[test]
fn clickbench_strings() {
    let paths = [0, 50].map(|i| format!("{}/../local/data/hits/hits_{i}.parquet", env!("CARGO_MANIFEST_DIR")));
    check_strings(&paths, "URL", "google");
    check_strings(&paths, "SearchPhrase", "google");
}
