//! Benchmarks. Usage: `cargo run --release -- <compare|filter|filter-kernels|decompress|group|probe|strings>`

use poc::{datafusion, duck, filter::{self, Plan}, group::{self, KEY_SHAPES, Probe, Strategy, Table}, par, parquet::{Page, ParquetFile}, strings::{self, Search}};
use std::{hint::black_box, time::Instant};

const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../local/data");
const THREADS: usize = 10;
const RUNS: usize = 7;

const HITS: [u32; 10] = [0, 10, 20, 30, 40, 50, 60, 70, 80, 90];

/// Milliseconds: the best run and the median.
#[derive(Clone, Copy)]
struct Time {
    best: f64,
    median: f64,
}

fn summarize(mut times: Vec<f64>) -> Time {
    times.sort_by(f64::total_cmp);
    Time { best: times[0], median: times[times.len() / 2] }
}

/// One warmup run, then `RUNS` measured ones.
fn time<R>(mut f: impl FnMut() -> R) -> Time {
    black_box(f());
    summarize((0..RUNS).map(|_| { let start = Instant::now(); black_box(f()); start.elapsed().as_secs_f64() * 1000.0 }).collect())
}

fn cell(t: Time) -> String {
    format!("{:.1} ({:.1})", t.best, t.median)
}

fn row(cells: &[String]) {
    println!("| {} |", cells.join(" | "));
}

fn header(cells: &[&str]) {
    println!("\n| {} |\n|{}", cells.join(" | "), "---|".repeat(cells.len()));
}

const PLANS: [(&str, Plan); 4] = [
    ("fused 4", Plan::Fused { step: 4 }),
    ("fused 8", Plan::Fused { step: 8 }),
    ("fused 16", Plan::Fused { step: 16 }),
    ("split", Plan::Split),
];

fn ints(name: &str) -> ParquetFile {
    ParquetFile::open(format!("{DATA}/ints_{name}.parquet"))
}

fn filter_bench() {
    let memory = filter::Source::Memory(filter::load(&ints("plain")));
    for (wide, select) in [(false, "sum(v), count(*)"), (true, "sum(v), sum(b::bigint * k), min(v), max(b), count(*)")] {
        println!("\n{select}, {THREADS} threads, 20M rows. Best (median) ms.");
        header(&["source", "selected", "fused 4", "fused 8", "fused 16", "split"]);
        for name in ["memory", "plain", "delta"] {
            for percent in [1, 10, 50, 90] {
                let limit = percent * 10_000;
                let mut cells = vec![name.to_string(), format!("{percent}%")];
                // Like the engines, open the file again for every run.
                cells.extend(PLANS.map(|(_, plan)| cell(time(|| match name {
                    "memory" => filter::run(&memory, limit, wide, plan, 2048, THREADS),
                    file => filter::run(&filter::Source::Parquet(ints(file)), limit, wide, plan, 2048, THREADS),
                }))));
                row(&cells);
            }
        }
    }
}

/// How long only decompressing takes, as a lower bound for each Parquet query.
fn decompress_bench() {
    println!("\nDecompression only, {THREADS} threads. Best (median) ms.");
    header(&["file", "columns", "compressed MB", "uncompressed MB", "time"]);
    let cases: [(&str, Vec<ParquetFile>, &[&str]); 6] = [
        ("ints plain", vec![ints("plain")], &["a", "v"]),
        ("ints plain", vec![ints("plain")], &["k", "v"]),
        ("ints delta", vec![ints("delta")], &["a", "v"]),
        ("ints delta", vec![ints("delta")], &["k", "v"]),
        ("hits", hits(), &["URL"]),
        ("hits", hits(), &["SearchPhrase"]),
    ];
    for (name, files, columns) in &cases {
        let pages: Vec<_> = files
            .iter()
            .flat_map(|f| (0..f.row_groups.len()).flat_map(move |rg| columns.iter().flat_map(move |c| f.pages(rg, f.column(c)))))
            .collect();
        let megabytes = |f: fn(&Page) -> usize| format!("{:.0}", pages.iter().map(f).sum::<usize>() as f64 / 1e6);
        let t = time(|| {
            par::run(THREADS, pages.len(), |queue| {
                let mut buf = Vec::new();
                while let Some(i) = queue.next() {
                    black_box(pages[i].values(&mut buf));
                }
            })
        });
        row(&[name.to_string(), columns.join(", "), megabytes(|p| p.compressed_len()), megabytes(|p| p.uncompressed_len), cell(t)]);
    }
}

/// One thread, so that memory bandwidth isn't the limit.
fn filter_kernels() {
    let memory = filter::Source::Memory(filter::load(&ints("plain")));
    for wide in [false, true] {
        println!("\nwide = {wide}, from memory, 1 thread. Best (median) ms.");
        header(&["selected", "fused 4", "fused 8", "fused 16", "split"]);
        for percent in [1, 5, 10, 20, 30, 50, 90] {
            let mut cells = vec![format!("{percent}%")];
            cells.extend(PLANS.map(|(_, plan)| cell(time(|| filter::run(&memory, percent * 10_000, wide, plan, 2048, 1)))));
            row(&cells);
        }
    }
    const CACHED: usize = 4096;
    let all = filter::load(&ints("plain"));
    let cached = filter::Source::Memory(filter::Ints {
        a: all.a[..CACHED].to_vec(), b: all.b[..CACHED].to_vec(), v: all.v[..CACHED].to_vec(), k: all.k[..CACHED].to_vec(),
    });
    println!("\nThe same {CACHED} cached rows over and over, 1 thread. Best (median) ns per 100 rows.");
    header(&["aggregates", "selected", "fused 4", "fused 8", "fused 16", "split"]);
    for (name, wide) in [("narrow", false), ("wide", true)] {
        for percent in [1, 10, 30, 50, 90] {
            let mut cells = vec![name.to_string(), format!("{percent}%")];
            cells.extend(PLANS.map(|(_, plan)| {
                const REPEAT: usize = 2000;
                let t = time(|| for _ in 0..REPEAT { black_box(filter::run(&cached, percent * 10_000, wide, plan, 2048, 1)); });
                let scale = 1e8 / (REPEAT * CACHED) as f64;
                cell(Time { best: t.best * scale, median: t.median * scale })
            }));
            row(&cells);
        }
    }
    let delta = filter::Source::Parquet(ints("delta"));
    println!("\nBatch size: wide, delta-packed Parquet, 1 thread. Best (median) ms.");
    header(&["batch rows", "fused 8, 50%", "split, 10%"]);
    for batch in [128, 256, 512, 1024, 2048, 4096, 8192, 16384] {
        row(&[
            batch.to_string(),
            cell(time(|| filter::run(&delta, 500_000, true, Plan::Fused { step: 8 }, batch, 1))),
            cell(time(|| filter::run(&delta, 100_000, true, Plan::Split, batch, 1))),
        ]);
    }
}

fn group_sql(table: &str, key: &str) -> String {
    format!("SELECT count(*), max(s), min(s), sum(s::double * n) FROM (SELECT sum(v) AS s, count(*) AS n FROM {table} GROUP BY {key})")
}

fn group_bench() {
    let columns = filter::load(&ints("plain"));
    println!("\nGROUP BY, {THREADS} threads, 20M rows, split probe with prefetch. Best (median) ms.");
    header(&["source", "keys", "partition 256", "partition 1024", "pre-agg 4K slots", "pre-agg 64K slots", "adaptive 64K slots", "shared"]);
    let run = |group: &dyn Fn(Strategy) -> group::Summary, groups: usize| {
        let strategies = [
            Strategy::Partition { bits: 8 },
            Strategy::Partition { bits: 10 },
            Strategy::PreAggregate { bits: 8, slots: 1 << 12 },
            Strategy::PreAggregate { bits: 8, slots: 1 << 16 },
            Strategy::Adaptive { bits: 8, slots: 1 << 16 },
            Strategy::Shared { groups },
        ];
        strategies.map(|s| cell(time(|| group(s))))
    };
    for shape in KEY_SHAPES {
        let keys = group::shape_keys(shape, &columns.k, &columns.v);
        let source = group::Source::Memory { keys: &keys, values: &columns.v };
        let groups = group::run(&source, Strategy::Partition { bits: 8 }, Probe::Split, THREADS).groups;
        let mut cells = vec!["memory".to_string(), format!("{shape} ({groups})")];
        cells.extend(run(&|s| group::run(&source, s, Probe::SplitPrefetch, THREADS), groups as usize));
        row(&cells);
    }
    for name in ["plain", "delta"] {
        let mut cells = vec![name.to_string(), "high".to_string()];
        let group = |s| group::run(&group::Source::Parquet(&ints(name)), s, Probe::SplitPrefetch, THREADS);
        cells.extend(run(&group, 2_000_000));
        row(&cells);
    }
}

/// One thread and one table, over 8M random keys.
fn probe_bench() {
    const ROWS: usize = 8_000_000;
    println!("\nHash table updates, 1 thread. Best (median) ns per row.");
    header(&["groups", "table size", "fused", "split", "split + prefetch"]);
    let mut state = 1u64;
    let mut random = || { state ^= state << 13; state ^= state >> 7; state ^= state << 17; state };
    let random: Vec<u64> = (0..ROWS).map(|_| random() >> 16).collect();
    let values = vec![1i64; ROWS];
    for bits in [9, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22] {
        let groups = 1u64 << bits;
        let keys: Vec<i32> = random.iter().map(|r| (r % groups) as i32).collect();
        let mut cells = vec![groups.to_string(), format!("{} KB", (groups * 2).max(4096) * 16 / 1024)];
        cells.extend([Probe::Fused, Probe::Split, Probe::SplitPrefetch].map(|probe| {
            let mut table = Table::new(groups as usize + 1024);
            let t = time(|| table.add_rows(&keys, &values, probe));
            cell(Time { best: t.best * 1e6 / ROWS as f64, median: t.median * 1e6 / ROWS as f64 })
        }));
        row(&cells);
    }
}

fn hits() -> Vec<ParquetFile> {
    HITS.map(|i| ParquetFile::open(format!("{DATA}/hits/hits_{i}.parquet"))).into_iter().collect()
}

fn strings_bench() {
    println!("\nWHERE URL LIKE '%google%', {THREADS} threads, 10M rows. Best (median) ms.");
    header(&["source", "per value", "whole page"]);
    let memory = strings::load(&hits(), "URL");
    let like = |source: &strings::Source, search| strings::count_like(source, "URL", "google", search, THREADS);
    let searches = [Search::PerValue, Search::WholePage];
    let mut cells = vec!["memory".to_string()];
    cells.extend(searches.map(|s| cell(time(|| like(&memory, s)))));
    row(&cells);
    let mut cells = vec!["parquet".to_string()];
    cells.extend(searches.map(|s| cell(time(|| like(&strings::Source::Parquet(hits()), s)))));
    row(&cells);
}

/// The best variant of each query against both engines. Pauses before every measurement, because
/// a hot laptop slows down enough to change the results.
fn compare_bench() {
    let cool = || std::thread::sleep(std::time::Duration::from_millis(1500));
    let ints_db = format!("{DATA}/ints.db");
    let hits_db = format!("{DATA}/hits.db");
    let compare = |name: &str, source: &str, database: Option<&str>, setup: &str, [duck_sql, df_sql]: [&str; 2], ours: &dyn Fn()| {
        cool();
        let duck = summarize(duck::time(database, THREADS, RUNS, duck_sql));
        cool();
        let df = summarize(datafusion::time(setup, THREADS, RUNS, df_sql));
        cool();
        row(&[name.to_string(), source.to_string(), cell(duck), cell(df), cell(time(ours))]);
    };

    println!("\n{THREADS} threads. Best (median) ms.");
    header(&["query", "source", "DuckDB", "DataFusion", "hand-written"]);

    let columns = filter::load(&ints("plain"));
    let (k, v) = (columns.k.clone(), columns.v.clone());
    let memory = filter::Source::Memory(columns);
    let plan = Plan::Fused { step: 8 };
    // Run at the start and at the end. If the times differ, the machine got slower in between.
    let control = || cell(time(|| filter::run(&filter::Source::Parquet(ints("plain")), 500_000, true, plan, 2048, THREADS)));
    let control_before = control();

    for (name, wide, select) in [
        ("filter, 2 aggregates", false, "sum(v), count(*)"),
        ("filter, 5 aggregates", true, "sum(v), sum(b::bigint * k), min(v), max(b), count(*)"),
    ] {
        let sql = |table: &str| format!("SELECT {select} FROM {table} WHERE a < 500000");
        let load = format!("CREATE TABLE ints AS SELECT * FROM '{DATA}/ints_plain.parquet';");
        compare(name, "memory", Some(&ints_db), &load, [&sql("ints"); 2], &|| { black_box(filter::run(&memory, 500_000, wide, plan, 2048, THREADS)); });
        for file in ["plain", "delta"] {
            let sql = sql(&format!("'{DATA}/ints_{file}.parquet'"));
            compare(name, file, None, "", [&sql; 2], &|| { black_box(filter::run(&filter::Source::Parquet(ints(file)), 500_000, wide, plan, 2048, THREADS)); });
        }
    }

    let load = format!("CREATE TABLE keys AS SELECT * FROM '{DATA}/keys.parquet';");
    let strategy = Strategy::Adaptive { bits: 8, slots: 1 << 16 };
    for shape in KEY_SHAPES {
        let keys = group::shape_keys(shape, &k, &v);
        let source = group::Source::Memory { keys: &keys, values: &v };
        let sql = group_sql("keys", shape);
        compare(&format!("group by, {shape} keys"), "memory", Some(&ints_db), &load, [&sql; 2], &|| { black_box(group::run(&source, strategy, Probe::SplitPrefetch, THREADS)); });
    }
    for file in ["plain", "delta"] {
        let sql = group_sql(&format!("'{DATA}/ints_{file}.parquet'"), "k");
        compare("group by, high keys", file, None, "", [&sql; 2], &|| { black_box(group::run(&group::Source::Parquet(&ints(file)), strategy, Probe::SplitPrefetch, THREADS)); });
    }

    let list = HITS.map(|i| format!("'{DATA}/hits/hits_{i}.parquet'")).join(", ");
    let duck_files = format!("read_parquet([{list}], binary_as_string = true)");
    let external = format!(
        "SET datafusion.execution.parquet.binary_as_string = true;
         CREATE EXTERNAL TABLE hits_files STORED AS PARQUET LOCATION '{DATA}/hits/';");
    let like = |table: &str| format!("SELECT count(*) FROM {table} WHERE \"URL\" LIKE '%google%'");
    let top = |table: &str| format!("SELECT \"SearchPhrase\", count(*) AS c FROM {table} WHERE \"SearchPhrase\" <> '' GROUP BY \"SearchPhrase\" ORDER BY c DESC LIMIT 10");
    let run_like = |s: &strings::Source| { black_box(strings::count_like(s, "URL", "google", Search::WholePage, THREADS)); };
    let run_top = |s: &strings::Source| { black_box(strings::top_counts(s, "SearchPhrase", 10, THREADS)); };
    let queries: [(&str, &str, &dyn Fn(&str) -> String, &dyn Fn(&strings::Source)); 2] =
        [("URL LIKE '%google%'", "URL", &like, &run_like), ("top 10 SearchPhrase", "SearchPhrase", &top, &run_top)];
    for (name, column, sql, run) in queries {
        let load = format!("{external}\nCREATE TABLE hits AS SELECT \"{column}\" FROM hits_files;");
        let memory = strings::load(&hits(), column);
        compare(name, "memory", Some(&hits_db), &load, [&sql("hits"); 2], &|| run(&memory));
        compare(name, "parquet", None, &external, [&sql(&duck_files), &sql("hits_files")], &|| run(&strings::Source::Parquet(hits())));
    }

    cool();
    println!("\nControl query: {control_before} ms at the start, {} ms at the end.", control());
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("compare") => compare_bench(),
        Some("filter") => filter_bench(),
        Some("filter-kernels") => filter_kernels(),
        Some("decompress") => decompress_bench(),
        Some("group") => group_bench(),
        Some("probe") => probe_bench(),
        Some("strings") => strings_bench(),
        _ => panic!("expected one of: compare, filter, filter-kernels, decompress, group, probe, strings"),
    }
}
