//! Whether sums of decimals have 64 or 128 bits. 64 are only enough if that's proven before anything is added up, and nothing runs twice to find out.
//!
//! What decides about that is how large the values can be, and how many rows there can be:
//!
//! ```text
//! values: statistics of a file, what was stored, or the digits of the type
//! rows:   those of the table. After joins, those of the last table, times the most matches in each of the others
//! ```
//!
//! Joins always know the most matches in time, because all other tables are stored before the last one is read. So there's no test for the case that they don't.

use crate::{
    common::*,
    conveniences::rows,
    s3_server::Server,
};
use runtime::{Engine, GroupingTables, JoinOptions, ManyPairs, MemoryColumn, MemoryTable, Optimization, OptimizerOptions, Options, S3Options, Type};
use std::path::Path;

/// 49 of these are 2^63 - 1, and 64 of the others are 2^63. Both have 18 digits.
const FITS: i64 = 188_232_082_384_791_343;
const TOO_MUCH: i64 = 144_115_188_075_855_872;

fn engine() -> Engine {
    make_engine(Options { record: true, ..options() })
}

/// The rows of a query in any order, and whether something had 128 bits. Fails if any part ran twice.
fn run(engine: &Engine, sql: &str) -> (Vec<String>, bool) {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let runs_twice = has_given_up(&result, |why| matches!(why, GaveUp::ManyPairs | GaveUp::Failed(_)));
    assert!(!runs_twice && !details(&result).any(|detail| matches!(detail, Detail::Planner(Decision::NoLargeDecimals { .. }))), "{sql}: {}", record_of(&result));
    let text = |value: Option<runtime::Value>| value.map_or("NULL".to_string(), |value| value.to_string());
    let mut rows: Vec<String> = result.rows.iter().map(|row| row.map(text).collect::<Vec<_>>().join(" ")).collect();
    rows.sort();
    (rows, has_large_decimals(&result))
}

fn check(engine: &Engine, sql: &str, expected: &[&str], is_large: bool) {
    let (rows, was_large) = run(engine, sql);
    assert_eq!(rows, expected, "{sql}");
    assert_eq!(was_large, is_large, "whether there were 128 bits in {sql}");
}

fn decimals(values: &[i64], digits: u8, scale: u8) -> MemoryColumn {
    MemoryColumn::typed(Type::Decimal { digits, scale }, values)
}

/// Runs a script with PyArrow, which gets this folder.
fn pyarrow(script: &str, folder: &Path) {
    let mut command = std::process::Command::new("uv");
    command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python", "-c", script]).arg(folder);
    assert!(command.status().unwrap().success());
}

/// The statistics of a file say how large its values are.
#[test]
fn known_values() {
    let directory = Directory::new("decimal-bits-known");
    let (path, engine) = (|name: &str| directory.0.join(format!("{name}.parquet")).display().to_string(), engine());
    let file = |name: &str, value: &str, rows: usize| duckdb(&format!("COPY (SELECT ({value})::DECIMAL(18, 0) AS x, i % 3 AS k FROM range({rows}) AS t(i)) TO '{}' (FORMAT parquet)", path(name)));
    file("small", "i", 1000);
    file("fits", &FITS.to_string(), 49);
    file("negative", &format!("-{FITS}"), 49);
    file("too_much", &TOO_MUCH.to_string(), 64);
    file("too_low", &format!("-{TOO_MUCH}"), 64);
    // The total is small, but the statistics don't say so.
    file("both", &format!("CASE WHEN i % 2 = 0 THEN {FITS} ELSE -{FITS} END"), 1000);
    for (name, total, is_large) in [
        ("small", "499500", false),
        ("fits", "9223372036854775807", false),
        ("negative", "-9223372036854775807", false),
        ("too_much", "9223372036854775808", true),
        ("too_low", "-9223372036854775808", true),
        ("both", "0", true),
    ] {
        let of = path(name);
        check(&engine, &format!("SELECT sum(x) FROM '{of}'"), &[total], is_large);
        check(&engine, &format!("SELECT sum(s) FROM (SELECT k, sum(x) AS s FROM '{of}' GROUP BY k)"), &[total], is_large);
    }
    // One more is too much, also if it's only added afterwards.
    check(&engine, &format!("SELECT sum(x) + 1 FROM '{}'", path("fits")), &["9223372036854775808"], true);
    check(&engine, &format!("SELECT sum(x) - 1 FROM '{}'", path("negative")), &["-9223372036854775808"], true);
    check(&engine, &format!("SELECT sum(x) * 2 FROM '{}'", path("fits")), &["18446744073709551614"], true);
}

/// Without statistics, and in text, the digits of the type are a limit. The rows of a text file are limited by its size.
#[test]
fn unknown_values() {
    let directory = Directory::new("decimal-bits-unknown");
    let (path, engine) = (|name: &str| directory.0.join(name).display().to_string(), engine());
    duckdb(&format!("COPY (SELECT (i % 100)::DECIMAL(10, 2) AS few, (i % 100)::DECIMAL(18, 2) AS many FROM range(1000) AS t(i)) TO '{}' (FORMAT parquet)", path("all.parquet")));
    pyarrow("import sys, pyarrow.parquet as pq\nt = pq.read_table(sys.argv[1] + '/all.parquet')\npq.write_table(t, sys.argv[1] + '/without.parquet', write_statistics=False)", &directory.0);
    let lines = |line: &dyn Fn(usize) -> String| (0..1000).map(line).collect::<String>();
    std::fs::write(path("t.csv"), format!("few,many\n{}", lines(&|i| format!("{},{}\n", i % 100, i % 100)))).unwrap();
    std::fs::write(path("t.json"), lines(&|i| format!("{{\"few\": {}, \"many\": {}}}\n", i % 100, i % 100))).unwrap();
    let types = "{'few': 'DECIMAL(10, 2)', 'many': 'DECIMAL(18, 2)'}";
    for table in [
        format!("'{}'", path("without.parquet")),
        format!("read_csv('{}', types = {types})", path("t.csv")),
        format!("read_json('{}', columns = {types})", path("t.json")),
    ] {
        check(&engine, &format!("SELECT sum(few) FROM {table}"), &["49500.00"], false);
        check(&engine, &format!("SELECT sum(many) FROM {table}"), &["49500.00"], true);
        check(&engine, &format!("SELECT few, sum(few) FROM {table} WHERE few < 2 GROUP BY few"), &["0.00 0.00", "1.00 10.00"], false);
        // Whether the values of a row could get too large is known before as well.
        check(&engine, &format!("SELECT sum(few * 3) FROM {table}"), &["148500.00"], false);
        check(&engine, &format!("SELECT sum(few * few) FROM {table}"), &["3283500.0000"], true);
        check(&engine, &format!("SELECT count(*) FROM {table} WHERE few * few * 10 > 5"), &["990"], true);
    }
}

/// A sum of whole numbers is at most as large as the largest one times the number of rows. So hardly any calculation with one needs 128 bits.
#[test]
fn sums_of_whole_numbers() {
    // Seven times this, and with three more digits, is just below 2^63.
    const MOST: i64 = 1_317_624_576_693_539;
    let mut engine = engine();
    for (name, value) in [("fits", MOST), ("negative", -MOST), ("too_much", MOST + 1), ("too_low", -MOST - 1), ("half", MOST / 2)] {
        engine.add(name, MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&[0, 1, 2, 3, 4, 5, 6])), ("x".into(), MemoryColumn::int64(&[value; 7]))]));
    }
    engine.add("twice", MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&[0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6]))]));
    for (from, total, is_large) in [
        ("fits", "9223372036854773.000", false),
        ("negative", "-9223372036854773.000", false),
        ("too_much", "9223372036854780.000", true),
        ("too_low", "-9223372036854780.000", true),
        ("half JOIN twice USING (k)", "9223372036854766.000", false),
        ("fits JOIN twice USING (k)", "18446744073709546.000", true),
    ] {
        check(&engine, &format!("SELECT sum(x) * 1.000 FROM {from}"), &[total], is_large);
        check(&engine, &format!("SELECT sum(CASE WHEN k < 9 THEN x ELSE 0 END) * 1.000 FROM {from}"), &[total], is_large);
        check(&engine, &format!("SELECT sum(s) * 1.000 FROM (SELECT k, sum(x) AS s FROM {from} GROUP BY k)"), &[total], is_large);
        check(&engine, &format!("SELECT DISTINCT sum(x) OVER () * 1.000 FROM {from}"), &[total], is_large);
    }
}

/// Products that may need 128 bits are never made if they're only added up. Both factors are split into a high and a low part for that, or only one of them if they have few digits.
#[test]
fn sums_of_products() {
    let directory = Directory::new("decimal-bits-products");
    let (path, engine) = (|name: &str| directory.0.join(name).display().to_string(), engine());
    let numbers = [(-99_999_999_999_999i64, 99_999_999_999_999i64), (99_999_999_999_999, 99_999_999_999_999), (-1, -1), (0, 5), (12_345_678, -8_388_608), (-12_345_678, 8_388_607)];
    let written = |number: i64| format!("{}{}.{:02}", if number < 0 { "-" } else { "" }, number.abs() / 100, number.abs() % 100);
    let text = |number: i128| format!("{}{}.{:04}", if number < 0 { "-" } else { "" }, number.abs() / 10_000, number.abs() % 10_000);
    // The largest number of 9 digits has 30 bits, so 32 bits of the other one fit next to it.
    for (digits, split) in [([14, 14], ">> 31"), ([18, 18], ">> 31"), ([9, 18], ">> 32")] {
        let numbers = numbers.map(|(p, q)| if digits[0] == 9 { (p % 1_000_000_000, q) } else { (p, q) });
        std::fs::write(path("t.csv"), format!("p,q,n\n{}1.5,,3\n", numbers.iter().map(|(p, q)| format!("{},{},{}\n", written(*p), written(*q), p % 1000)).collect::<String>())).unwrap();
        let total = |used: &dyn Fn(usize) -> bool| numbers.iter().enumerate().filter(|(row, _)| used(*row)).map(|(_, (p, q))| *p as i128 * *q as i128).sum::<i128>();
        let table = format!("read_csv('{}', types = {{'p': 'DECIMAL({}, 2)', 'q': 'DECIMAL({}, 2)', 'n': 'INTEGER'}})", path("t.csv"), digits[0], digits[1]);
        for (sql, expected) in [
            ("SELECT sum(p * q) FROM t", text(total(&|_| true))),
            ("SELECT sum(p * q) FILTER (WHERE q > 0) FROM t", text(total(&|row| numbers[row].1 > 0))),
            ("SELECT sum(p * q) OVER () FROM t LIMIT 1", text(total(&|_| true))),
            ("SELECT sum(p * q) FROM t WHERE n > 5000", "NULL".into()),
            ("SELECT count(*) FROM t HAVING sum(p * q) < 5", (numbers.len() + 1).to_string()),
            ("SELECT abs(avg(p * q) - sum(p * q) / count(p * q)) < 0.001 FROM t", "true".into()),
        ] {
            let sql = sql.replace("FROM t", &format!("FROM {table}"));
            check(&engine, &sql, &[&expected], true);
            // With a window, the rows run on their own, and it's decided after `EXPLAIN` how many bits there are.
            let plan = rows(&engine, &format!("EXPLAIN {sql}")).unwrap().1.join("\n");
            // Without line breaks.
            let words: Vec<&str> = plan.split_whitespace().filter(|word| *word != "│").collect();
            assert!(words.join(" ").contains(split) || sql.contains("OVER"), "{plan}");
        }
    }
}

/// With many files on S3, a query starts when only the first ones are known. So nobody knows how many rows there are, nor what's in them.
#[test]
fn many_files() {
    let directory = Directory::new("decimal-bits-many-files");
    let path = directory.0.join("x.parquet");
    duckdb(&format!("COPY (SELECT i::DECIMAL(4, 0) AS few, (i * 1000)::DECIMAL(12, 2) AS many FROM range(10) AS t(i)) TO '{}' (FORMAT parquet)", path.display()));
    let parquet = std::fs::read(&path).unwrap();
    let csv = format!("few,many\n{}", (0..10).map(|i| format!("{i},{}\n", i * 1000)).collect::<String>()).into_bytes();
    let files = (0..300).flat_map(|i| [(format!("parquet/{i:04}.parquet"), parquet.clone()), (format!("csv/{i:04}.csv"), csv.clone())]);
    let server = Server::start(files, 100);
    let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, ..Default::default() };
    let engine = make_engine(Options { s3, record: true, ..options() });
    for table in ["'s3://bucket/parquet/*.parquet'", "read_csv('s3://bucket/csv/*.csv', types = {'few': 'DECIMAL(4, 0)', 'many': 'DECIMAL(12, 2)'})"] {
        check(&engine, &format!("SELECT sum(few) FROM {table}"), &["13500"], false);
        check(&engine, &format!("SELECT sum(many) FROM {table}"), &["13500000.00"], true);
        let result = engine.query(&format!("SELECT sum(few), count(*) FROM {table}")).unwrap();
        assert!(details(&result).any(|detail| matches!(detail, Detail::WhileListing { .. })), "{}", record_of(&result));
    }
}

/// `t` has 1,000 rows, whose total is 9 * 10^17. So up to ten matches for each of them fit in 64 bits. The tables `m1`, `m2` and so on have so many rows for each of the ten keys. The names
/// of `m1` are the same as its keys.
fn tables(options: Options) -> Engine {
    let mut engine = make_engine(Options { record: true, ..options });
    let keys: Vec<i64> = (0..1000).map(|row| row % 10).collect();
    engine.add("t", MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&keys)), ("id".into(), MemoryColumn::int64(&(0..1000).collect::<Vec<_>>())), ("x".into(), decimals(&[900_000_000_000_000; 1000], 16, 0)), ("y".into(), decimals(&[10; 1000], 3, 1))]));
    for matches in [1, 2, 3, 5, 6, 10, 11] {
        let keys: Vec<i64> = (0..10 * matches).map(|row| row % 10).collect();
        let names: Vec<String> = keys.iter().map(|key| format!("a name that isn't short {key}")).collect();
        engine.add(&format!("m{matches}"), MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&keys)), ("name".into(), MemoryColumn::text(&names.iter().map(Some).collect::<Vec<_>>())), ("one".into(), MemoryColumn::int64(&vec![1; keys.len()]))]));
    }
    engine
}

/// Without groups before the joins, unless a test is about them. These know more about their sums.
fn without_groups() -> OptimizerOptions {
    OptimizerOptions { without: [Optimization::GroupingFirst].into(), ..Default::default() }
}

#[test]
fn joins() {
    let engine = tables(Options { optimizer: without_groups(), ..options() });
    let of = |matches: i128| (900_000_000_000_000_000 * matches).to_string();
    for (joined, matches, is_large) in [
        ("JOIN m1 USING (k)", 1, false),
        ("JOIN m10 USING (k)", 10, false),
        ("JOIN m11 USING (k)", 11, true),
        // Several joins multiply their matches.
        ("JOIN m1 USING (k) JOIN m10 USING (k)", 10, false),
        ("JOIN m2 USING (k) JOIN m5 USING (k)", 10, false),
        ("JOIN m2 USING (k) JOIN m6 USING (k)", 12, true),
        ("JOIN m2 ON m2.k = t.k JOIN m5 ON m5.k = m2.k", 10, false),
        ("JOIN m3 ON m3.k = t.k JOIN m5 ON m5.k = m3.k", 15, true),
        // Whoever only asks for a match has no more rows.
        ("WHERE k IN (SELECT k FROM m11)", 1, false),
        ("SEMI JOIN m11 USING (k)", 1, false),
        ("LEFT JOIN m10 USING (k)", 10, false),
        ("LEFT JOIN m11 USING (k)", 11, true),
        // None of these have a match. Then there's one row for each, whatever the others have.
        ("LEFT JOIN m10 ON m10.k = t.k + 100", 1, false),
        ("LEFT JOIN (SELECT k, count(*) AS n FROM m11 GROUP BY k) AS g USING (k)", 1, false),
    ] {
        check(&engine, &format!("SELECT sum(x) FROM t {joined}"), &[&of(matches)], is_large);
        // By the rows of the other table instead of its names.
        if joined == "JOIN m10 USING (k)" || joined == "JOIN m11 USING (k)" {
            let each = 90_000_000_000_000_000i128 * matches;
            let expected: Vec<String> = (0..10).map(|key| format!("a name that isn't short {key} {each}")).collect();
            check(&engine, &format!("SELECT name, sum(x) FROM t {joined} GROUP BY name"), &expected.iter().map(|row| &row[..]).collect::<Vec<_>>(), is_large);
        }
    }
    // Rows without a match come on top: here, 1,000 with ten matches each, and all of `t` once more.
    for kind in ["LEFT", "FULL"] {
        check(&engine, &format!("SELECT sum(t.x) FROM t {kind} JOIN m10 ON m10.k = t.k AND m10.one + t.id > 0"), &[&of(10)], false);
    }
    check(&engine, "SELECT sum(t.x) FROM m11 RIGHT JOIN t USING (k)", &[&of(11)], true);
    check(&engine, "SELECT sum(t.x), count(*) FROM m1 LEFT JOIN t ON t.k = m1.k + 5", &["450000000000000000 505"], false);
    // As a value, and for something that other queries read.
    check(&engine, "SELECT (SELECT sum(x) FROM t JOIN m11 USING (k)) - (SELECT sum(x) FROM t JOIN m10 USING (k))", &["900000000000000000"], true);
    check(&engine, "SELECT count(*) FROM t WHERE x < (SELECT sum(x) FROM t JOIN m11 USING (k))", &["1000"], true);
    check(&engine, "SELECT m1.k, s FROM m1 JOIN (SELECT k, sum(x) AS s FROM t JOIN m11 USING (k) GROUP BY k) USING (k) WHERE k < 2", &["0 990000000000000000", "1 990000000000000000"], true);
}

/// All of these have the same limit of ten matches.
#[test]
fn calculated_from_sums() {
    let engine = tables(Options { optimizer: without_groups(), ..options() });
    let queries: [(&str, &dyn Fn(i128) -> Vec<String>); 11] = [
        ("SELECT sum(s) FROM (SELECT k, sum(x) AS s FROM t JOIN m USING (k) GROUP BY k)", &|n| vec![(n * 900_000_000_000_000_000).to_string()]),
        ("SELECT min(s), max(s) FROM (SELECT k, sum(x) AS s FROM t JOIN m USING (k) GROUP BY k)", &|n| vec![format!("{0} {0}", n * 90_000_000_000_000_000)]),
        ("SELECT sum(sum(x)) OVER () FROM t JOIN m USING (k) GROUP BY k LIMIT 1", &|n| vec![(n * 900_000_000_000_000_000).to_string()]),
        ("SELECT DISTINCT sum(x) OVER () FROM t JOIN m USING (k)", &|n| vec![(n * 900_000_000_000_000_000).to_string()]),
        ("SELECT max(s) FROM (SELECT sum(x) OVER (PARTITION BY k ORDER BY id ROWS UNBOUNDED PRECEDING) AS s FROM t JOIN m USING (k))", &|n| vec![(n * 90_000_000_000_000_000).to_string()]),
        ("SELECT k, sum(x) FROM t JOIN m USING (k) WHERE k < 2 GROUP BY GROUPING SETS ((k), ())", &|n| vec![format!("0 {}", n * 90_000_000_000_000_000), format!("1 {}", n * 90_000_000_000_000_000), format!("NULL {}", n * 180_000_000_000_000_000)]),
        ("SELECT sum(x * one) FROM t JOIN m USING (k)", &|n| vec![(n * 900_000_000_000_000_000).to_string()]),
        ("SELECT sum(x) / count(*) FROM t JOIN m USING (k)", &|_| vec!["900000000000000.0".into()]),
        ("SELECT count(*) FROM (SELECT k FROM t JOIN m USING (k) GROUP BY k HAVING sum(x) > 100)", &|_| vec!["10".into()]),
        ("SELECT sum(DISTINCT x), sum(x) FROM t JOIN m USING (k)", &|n| vec![format!("900000000000000 {}", n * 900_000_000_000_000_000)]),
        ("SELECT sum(x) FILTER (WHERE id >= 500) FROM t JOIN m USING (k)", &|n| vec![(n * 450_000_000_000_000_000).to_string()]),
    ];
    for (sql, expected) in queries {
        for matches in [1, 10, 11] {
            let expected = expected(matches);
            let sql = sql.replace(" m ", &format!(" m{matches} "));
            check(&engine, &sql, &expected.iter().map(|row| &row[..]).collect::<Vec<_>>(), matches == 11);
        }
    }
    // One group could have nearly everything, and another one the same below 0.
    check(&engine, "SELECT max(s) - min(s) FROM (SELECT k, sum(x) AS s FROM t JOIN m10 USING (k) GROUP BY k)", &["0"], true);
    check(&engine, "SELECT max(s) - min(s) FROM (SELECT k, sum(x) AS s FROM t JOIN m5 USING (k) GROUP BY k)", &["0"], false);
    // Signs don't matter for how large something can be, so `2 - one` counts as up to 3.
    check(&engine, "SELECT sum(x * (2 - one)) FROM t JOIN m3 USING (k)", &["2700000000000000000"], false);
    check(&engine, "SELECT sum(x * (2 - one)) FROM t JOIN m5 USING (k)", &["4500000000000000000"], true);
    // Each side fits, but not both together. They are read in place or stored, and each of them is a join.
    for (left, right, is_large) in [(5, 5, false), (5, 6, true), (1, 11, true)] {
        let sql = format!("SELECT sum(x) FROM (SELECT x FROM t JOIN m{left} USING (k) UNION ALL SELECT x FROM t JOIN m{right} USING (k))");
        check(&engine, &sql, &[&(900_000_000_000_000_000 * (left + right) as i128).to_string()], is_large);
        let sql = format!("SELECT sum(s) FROM (SELECT sum(x) AS s FROM t JOIN m{left} USING (k) UNION ALL SELECT sum(x) FROM t JOIN m{right} USING (k))");
        check(&engine, &sql, &[&(900_000_000_000_000_000 * (left + right) as i128).to_string()], is_large);
    }
}

/// A file gets the right type for its column, although that's only known at the end.
#[test]
fn copies() {
    let directory = Directory::new("decimal-bits-copies");
    let engine = tables(Options { optimizer: without_groups(), ..options() });
    for format in ["parquet", "csv"] {
        for (matches, is_large) in [(10, false), (11, true)] {
            let path = directory.0.join(format!("{matches}.{format}")).display().to_string();
            check(&engine, &format!("COPY (SELECT k, sum(x) AS s FROM t JOIN m{matches} USING (k) GROUP BY k) TO '{path}'"), &["10"], is_large);
            let total = (900_000_000_000_000_000 * matches as i128).to_string();
            assert_eq!(rows(&engine, &format!("SELECT sum(s::DECIMAL(38, 0)) FROM '{path}'")).unwrap().1, [total], "{path}");
        }
    }
}

/// Groups before a join are stored, so it's known how large their sums are. Nothing may run again either, whatever is grouped.
#[test]
fn groups_before_joins() {
    let of = |matches: i128| (900_000_000_000_000_000 * matches).to_string();
    for seed in 0..12 {
        let engine = tables(Options { optimizer: OptimizerOptions { grouping: GroupingTables::Always(seed), ..Default::default() }, ..options() });
        for matches in [1, 10, 11] {
            assert_eq!(run(&engine, &format!("SELECT sum(x) FROM t JOIN m{matches} USING (k)")).0, [of(matches)]);
            assert_eq!(run(&engine, &format!("SELECT sum(x * m{matches}.one), sum(x) FROM t JOIN m{matches} USING (k) JOIN m2 USING (k)")).0, [format!("{0} {0}", of(2 * matches))]);
            assert_eq!(run(&engine, &format!("SELECT max(s) FROM (SELECT t.k, sum(x) AS s FROM t LEFT JOIN m{matches} USING (k) LEFT JOIN m3 USING (k) GROUP BY t.k)")).0, [(90_000_000_000_000_000 * 3 * matches).to_string()]);
        }
    }
}

/// Random tables whose totals are close to the limit, in all kinds of files. They're compared with sums that always have 128 bits.
#[test]
fn close_to_the_limit() {
    let mut sizes = [0; 2];
    for seed in random::seeds("DECIMAL_BITS_SEED", "DECIMAL_BITS_COUNT", 12) {
        let mut random = Random(7000 + seed);
        let directory = Directory::new(&format!("decimal-bits-random-{seed}"));
        let count = 1 + random.below(300);
        let matches = 1 + random.below(5);
        // With so many matches, they fit exactly, or a few of them are too many.
        let most = (i64::MAX as i128 / (count * matches) as i128).min(999_999_999_999_999_999) as i64;
        let near = [most, most, most - 1, most + 1, most / 2, most / 1000 + 1].map(|value| value.min(999_999_999_999_999_999));
        let (size, is_positive) = (*random.pick(&near), random.below(2) == 0);
        let value = |random: &mut Random| match random.below(4) {
            0 if !is_positive => -size,
            1 => random.next() as i64 % size.max(1),
            2 if random.below(4) == 0 => 0,
            _ => size,
        };
        let x: Vec<Option<i64>> = (0..count).map(|_| (random.below(15) > 0).then(|| value(&mut random))).collect();
        let small: Vec<Option<i64>> = (0..count).map(|_| Some(random.below(10_000) as i64)).collect();
        let keys: Vec<Option<i64>> = (0..count).map(|_| Some(random.below(6) as i64)).collect();
        let t = vec![TestColumn::new("k", Type::Int64, keys, false), TestColumn::new("x", Type::Decimal { digits: 18, scale: 2 }, x, true), TestColumn::new("s", Type::Decimal { digits: 9, scale: 1 }, small, false)];
        let others: Vec<Option<i64>> = (0..6 * matches).map(|row| Some(row as i64 % 6)).collect();
        let factors = (0..others.len()).map(|_| Some(random.below(3) as i64)).collect();
        let u = vec![TestColumn::new("k", Type::Int64, others, false), TestColumn::new("f", Type::Int64, factors, false)];

        let setup = [create_named_table("t", &t, &directory.0), create_named_table("u", &u, &directory.0)].concat();
        let path = |name: &str| directory.0.join(name).display().to_string();
        const FILES: usize = 40;
        let copies = ["t", "u"].iter().flat_map(|name| ["parquet", "csv", "json"].map(|format| format!("COPY {name} TO '{}' (FORMAT {format})", path(&format!("{name}.{format}")))));
        let parts = (0..FILES).map(|part| format!("COPY (SELECT * FROM t WHERE rowid % {FILES} = {part}) TO '{}' (FORMAT parquet)", path(&format!("part-{part:02}.parquet"))));
        outputs(&setup, &copies.chain(parts).collect::<Vec<_>>()).into_iter().for_each(|copied| _ = copied.unwrap());
        pyarrow("import sys, pyarrow.parquet as pq\npq.write_table(pq.read_table(sys.argv[1] + '/t.parquet'), sys.argv[1] + '/without.parquet', write_statistics=False)", &directory.0);
        let server = Server::start((0..FILES).map(|part| format!("part-{part:02}.parquet")).map(|name| (name.clone(), std::fs::read(directory.0.join(name)).unwrap())), 10);

        let types = "{'k': 'BIGINT', 'x': 'DECIMAL(18, 2)', 's': 'DECIMAL(9, 1)'}";
        let sources = [
            ("t".to_string(), "u".to_string()),
            (format!("'{}'", path("t.parquet")), format!("'{}'", path("u.parquet"))),
            (format!("'{}'", path("without.parquet")), "u".into()),
            (format!("read_csv('{}', types = {types})", path("t.csv")), format!("'{}'", path("u.csv"))),
            (format!("read_json('{}', columns = {types})", path("t.json")), format!("'{}'", path("u.json"))),
            ("'s3://bucket/*.parquet'".into(), "u".into()),
        ];
        let engine = |only_large_decimals: bool, grouping: GroupingTables| {
            let many_pairs = ManyPairs { enough: usize::MAX, ..Default::default() };
            let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, ..Default::default() };
            let optimizer = OptimizerOptions { only_large_decimals, grouping, ..Default::default() };
            let mut engine = make_engine(Options { record: true, optimizer, joins: JoinOptions { many_pairs, ..Default::default() }, s3, ..options() });
            engine.add("t", crate::memory::table(&t));
            engine.add("u", crate::memory::table(&u));
            engine
        };
        let (small, large) = ([engine(false, GroupingTables::Adaptive), engine(false, GroupingTables::Always(seed))], engine(true, GroupingTables::Adaptive));
        for _ in 0..12 {
            let value = *random.pick(&["x", "x", "x", "-x", "x * 2", "x + s", "x - s", "s * s", "x * s", "x * -s", "x * f", "s * f", "greatest(x, s)", "abs(x)", "CASE WHEN s > 100 THEN x ELSE s END"]);
            let is_joined = value.contains("* f") || random.below(3) > 0;
            let from = match random.below(5) {
                _ if !is_joined => "[t]",
                0 => "[t] LEFT JOIN [u] USING (k)",
                1 => "[u] RIGHT JOIN [t] USING (k)",
                2 => "[t] JOIN [u] USING (k) JOIN [v] USING (k)",
                _ => "[t] JOIN [u] USING (k)",
            };
            let value = value.replace("* f", "* u.f");
            let sql = match random.below(11) {
                9 => format!("SELECT k, sum({value}) FILTER (WHERE s > 5000), count({value}) FROM {from} GROUP BY k"),
                10 => format!("SELECT DISTINCT k, sum({value}) OVER (PARTITION BY k), sum(DISTINCT {value}) OVER () FROM {from}"),
                0 => format!("SELECT sum({value}) FROM {from}"),
                1 => format!("SELECT k, sum({value}) FROM {from} GROUP BY k"),
                2 => format!("SELECT sum(v), max(v) FROM (SELECT k, sum({value}) AS v FROM {from} GROUP BY k)"),
                3 => format!("SELECT k, sum({value}), sum({value}) * 2 - 1 FROM {from} GROUP BY ROLLUP (k)"),
                4 => format!("SELECT DISTINCT k, sum({value}) OVER (PARTITION BY k) FROM {from}"),
                5 => format!("SELECT sum(v) FROM (SELECT {value} AS v FROM {from} UNION ALL SELECT x FROM [t])"),
                6 => format!("SELECT sum(v) FROM (SELECT sum({value}) AS v FROM {from} UNION ALL SELECT sum(x) FROM [t])"),
                7 => format!("SELECT k, sum({value}) FROM {from} GROUP BY k HAVING sum({value}) > 1000"),
                _ => format!("SELECT k, x FROM [t] WHERE x < (SELECT sum({value}) FROM {from})"),
            };
            for (t, u) in &sources {
                let sql = sql.replace("[t]", &format!("{t} AS t")).replace("[u]", &format!("{u} AS u")).replace("[v]", &format!("{u} AS v"));
                let expected = run(&large, &sql).0;
                for (way, engine) in small.iter().enumerate() {
                    let (rows, is_large) = run(engine, &sql);
                    assert_eq!(rows, expected, "{}DECIMAL_BITS_SEED={seed}: {sql}, way {way}", random::repeat());
                    sizes[is_large as usize] += 1;
                }
            }
        }
    }
    println!("{} with 64 bits, {} with 128", sizes[0], sizes[1]);
    assert!(sizes.iter().all(|count| *count > 200), "{sizes:?}");
}
