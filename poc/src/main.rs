//! Benchmarks. Usage: `cargo run --release -- <compare|filter|filter-kernels|decompress|snappy|group|probe|strings>`

use poc::{datafusion, duck, filter::{self, Plan}, group::{self, KEY_SHAPES, Probe, Strategy, Table}, par, parquet::{Page, ParquetFile}, snappy::{self, Job}, strings::{self, Search}};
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
    header(&["file", "columns", "compressed MB", "uncompressed MB", "Rust snap", "C++ snappy", "ours, 3 pages"]);
    let cases: [(&str, Vec<ParquetFile>, &[&str]); 8] = [
        ("ints plain", vec![ints("plain")], &["a", "v"]),
        ("ints plain", vec![ints("plain")], &["k", "v"]),
        ("ints delta", vec![ints("delta")], &["a", "v"]),
        ("ints delta", vec![ints("delta")], &["k", "v"]),
        ("hits", hits(), &["URL"]),
        ("hits", hits(), &["SearchPhrase"]),
        ("lineitem", vec![tpch("lineitem_duckdb")], &["l_orderkey", "l_partkey", "l_extendedprice"]),
        ("lineitem", vec![tpch("lineitem_duckdb")], &["l_comment"]),
    ];
    for (name, files, columns) in &cases {
        // Column by column, so that pages that are decompressed together are alike.
        let pages: Vec<_> = columns
            .iter()
            .flat_map(|c| files.iter().flat_map(move |f| (0..f.row_groups.len()).flat_map(move |rg| f.pages(rg, f.column(c)))))
            .collect();
        let megabytes = |f: fn(&Page) -> usize| format!("{:.0}", pages.iter().map(f).sum::<usize>() as f64 / 1e6);
        let mut cells = vec![name.to_string(), columns.join(", "), megabytes(|p| p.compressed_len()), megabytes(|p| p.uncompressed_len)];
        let variants: [fn(&[Job]); 3] = [|j| each(j, snappy::rust), |j| each(j, snappy::cpp), snappy::interleaved::<3>];
        for decompress in variants {
            cells.push(cell(time(|| {
                par::run(THREADS, pages.len().div_ceil(3), |queue| {
                    let mut bufs = [vec![], vec![], vec![]];
                    while let Some(i) = queue.next() {
                        let pages = &pages[i * 3..pages.len().min(i * 3 + 3)];
                        let jobs: Vec<Job> = pages.iter().zip(&mut bufs).map(|(page, buf): (_, &mut Vec<u8>)| {
                            let size = page.uncompressed_len + snappy::SLACK;
                            if buf.len() < size {
                                buf.resize(size, 0);
                            }
                            Job { data: page.snappy_body(), out: buf.as_mut_ptr() }
                        }).collect();
                        decompress(&jobs);
                        black_box(&mut bufs);
                    }
                })
            })));
        }
        row(&cells);
    }
}

/// Runs a decompressor that takes one page at a time.
fn each(jobs: &[Job], decompress: fn(&[u8], &mut [u8])) {
    jobs.iter().for_each(|j| decompress(j.data, unsafe { std::slice::from_raw_parts_mut(j.out, snappy::header(j.data).0) }));
}

/// One thread, over real pages.
fn snappy_bench() {
    let variants: [(&str, fn(&[Job])); 6] = [
        ("Rust snap", |j| each(j, snappy::rust)),
        ("C++ snappy", |j| each(j, snappy::cpp)),
        ("ours, 1 page", snappy::interleaved::<1>),
        ("2 pages", snappy::interleaved::<2>),
        ("3 pages", snappy::interleaved::<3>),
        ("4 pages", snappy::interleaved::<4>),
    ];
    println!("\nSnappy, 1 thread. Best (median) GB/s of output.");
    let mut names = vec!["column", "MB", "output bytes per element"];
    names.extend(variants.iter().map(|v| v.0));
    header(&names);
    let hits = |i| ParquetFile::open(format!("{DATA}/hits/hits_{i}.parquet"));
    let mut cases = vec![("v", ints("plain")), ("a", ints("plain")), ("URL", hits(0)), ("URL", hits(50)), ("Title", hits(0)), ("SearchPhrase", hits(50)), ("UserID", hits(0)), ("ClientIP", hits(50))];
    for (lineitem, orders) in [("lineitem_duckdb", "orders_duckdb"), ("lineitem_pyarrow", "orders_pyarrow")] {
        for column in ["l_orderkey", "l_partkey", "l_extendedprice", "l_shipdate", "l_comment"] {
            cases.push((column, tpch(lineitem)));
        }
        cases.extend(["o_custkey", "o_clerk", "o_comment"].map(|column| (column, tpch(orders))));
    }
    for (column, file) in &cases {
        // Up to about 32 MB of pages.
        let mut left = 32 << 20;
        let pages: Vec<&[u8]> = (0..file.row_groups.len())
            .flat_map(|rg| file.pages(rg, file.column(column)))
            // PyArrow leaves pages uncompressed if that's smaller.
            .filter(|p| p.is_snappy())
            .take_while(|p| { let take = left > 0; left -= p.uncompressed_len as i64; take })
            .map(|p| p.snappy_body())
            .collect();
        let bytes: usize = pages.iter().map(|p| snappy::header(p).0).sum();
        let elements: usize = pages.iter().map(|p| snappy::count_elements(p)).sum();
        // Every variant rotates through the same few buffers, as a scan would.
        let size = pages.iter().map(|p| snappy::header(p).0).max().unwrap() + snappy::SLACK;
        let mut buffers = vec![0u8; size * 7];
        let base = buffers.as_mut_ptr();
        let jobs: Vec<Job> = pages.iter().enumerate().map(|(i, data)| Job { data, out: base.wrapping_add(i % 7 * size) }).collect();
        let mut cells = vec![column.to_string(), format!("{:.0}", bytes as f64 / 1e6), format!("{:.1}", bytes as f64 / elements as f64)];
        for (_, decompress) in variants {
            let t = time(|| decompress(black_box(&jobs)));
            cells.push(format!("{:.2} ({:.2})", bytes as f64 / 1e6 / t.best, bytes as f64 / 1e6 / t.median));
        }
        row(&cells);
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

fn tpch(name: &str) -> ParquetFile {
    ParquetFile::open(format!("{DATA}/tpch/{name}.parquet"))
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
        Some("snappy") => snappy_bench(),
        Some("group") => group_bench(),
        Some("probe") => probe_bench(),
        Some("strings") => strings_bench(),
        _ => panic!("expected one of: compare, filter, filter-kernels, decompress, snappy, group, probe, strings"),
    }
}
