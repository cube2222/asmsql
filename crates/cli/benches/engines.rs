//! Compares the engine with DuckDB and DataFusion, on different kinds of data:
//!
//! ```sh
//! cargo bench -p cli            # a few queries of different kinds, takes about 15 seconds
//! cargo bench -p cli -- tpch    # only queries whose name contains "tpch"
//! cargo bench -p cli -- all     # everything, takes more than a minute
//! ```
//!
//! It needs the data and tools described in `poc/README.md`, and makes its own synthetic files the
//! first time. All times are wall-clock milliseconds: the best and the median run. Files are opened
//! again for every run.
//!
//! The machine gets slower when it's hot, so there's a pause before each measurement, and the first
//! query is repeated at the end. If its times differ a lot, the others can't be trusted either. It also
//! needs a while to reach its full speed after a pause, so all engines first run a query a few times
//! without measuring it, and more often if it's short.

use runtime::{Engine, MemoryColumn, MemoryTable, Options};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const RUNS: usize = 9;

/// How long to run a query before measuring it, in seconds.
const WARMUP: f64 = 0.1;

/// The queries that run by default.
const QUICK: [&str; 8] = [
    "ints, plain, 2 aggregates",
    "ints, delta, 5 aggregates",
    "skewed, duckdb_v1",
    "some_nulls, pyarrow",
    "narrow, sorted, duckdb_v2",
    "narrow, l_orderkey, pyarrow",
    "tpch lineitem, duckdb",
    "clickbench, sums",
];

struct Query {
    name: String,
    /// With `{}` in place of the table.
    sql: String,
    source: Source,
}

enum Source {
    /// The table `ints`, in each engine's own format in memory.
    Memory,
    Files(PathBuf),
}

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().expect("see poc/README.md")
}

/// Columns of synthetic tables, by what's special about them.
const KINDS: [(&str, &str); 7] = [
    ("random", "(hash(i) % 10000000)::BIGINT"),
    ("sorted", "(i * 3 + hash(i) % 3)::BIGINT"),
    ("repeated", "(i // 1000 % 100)::INTEGER"),
    ("skewed", "(CASE WHEN hash(i, 1) % 2 = 0 THEN 7 ELSE hash(i) % 100000 END)::BIGINT"),
    ("wide", "((hash(i) >> 15)::BIGINT - 281474976710656)::BIGINT"),
    ("some_nulls", "(CASE WHEN hash(i, 2) % 10 > 0 THEN hash(i) % 10000000 END)::BIGINT"),
    ("mostly_nulls", "(CASE WHEN hash(i, 2) % 10 = 0 THEN hash(i) % 10000000 END)::BIGINT"),
];

/// Writes the synthetic files, unless they exist.
fn synthetic(writer: &str) -> PathBuf {
    let path = |writer: &str| data().join(format!("bench/kinds_{writer}.parquet"));
    let output = path(writer);
    if output.exists() {
        return output;
    }
    std::fs::create_dir_all(output.parent().unwrap()).unwrap();
    if writer == "pyarrow" {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/rewrite.py");
        let mut command = Command::new("uv");
        command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python"]);
        assert!(command.arg(script).args([&synthetic("duckdb_v1"), &output]).status().unwrap().success());
    } else {
        let columns: Vec<String> = KINDS.iter().map(|(name, sql)| format!("{sql} AS {name}")).collect();
        let select = format!("SELECT (hash(i, 3) % 1000000)::INTEGER AS a, {} FROM range(20000000) t(i)", columns.join(", "));
        let version = writer.strip_prefix("duckdb_").unwrap();
        duckdb(None, &format!("COPY ({select}) TO '{}' (FORMAT parquet, PARQUET_VERSION {version});\n", output.display()));
    }
    output
}

fn queries() -> Vec<Query> {
    let query = |name: String, sql: &str, source| Query { name, sql: sql.into(), source };
    let filter = "SELECT sum(v), count(*) FROM {} WHERE a < 500000";
    let five = "SELECT sum(v), sum(b), sum(k), sum(a), count(*) FROM {} WHERE a < 500000";
    let mut queries = vec![];
    for (name, sql) in [("2 aggregates", filter), ("5 aggregates", five)] {
        queries.push(query(format!("ints, memory, {name}"), sql, Source::Memory));
        for encoding in ["plain", "delta"] {
            let file = data().join(format!("ints_{encoding}.parquet"));
            queries.push(query(format!("ints, {encoding}, {name}"), sql, Source::Files(file)));
        }
    }
    let selective = "SELECT sum(v), count(*) FROM {} WHERE a < 10000";
    queries.push(query("ints, delta, 1% pass".into(), selective, Source::Files(data().join("ints_delta.parquet"))));
    for writer in ["duckdb_v1", "duckdb_v2", "pyarrow"] {
        for (kind, _) in KINDS {
            let sql = format!("SELECT sum({kind}), count(*) FROM {{}} WHERE a < 500000");
            queries.push(query(format!("{kind}, {writer}"), &sql, Source::Files(synthetic(writer))));
        }
    }
    for writer in ["duckdb", "pyarrow"] {
        let sql = "SELECT sum(l_partkey), sum(l_linenumber), count(*) FROM {} WHERE l_suppkey < 5000";
        let file = data().join(format!("tpch/lineitem_{writer}.parquet"));
        queries.push(query(format!("tpch lineitem, {writer}"), sql, Source::Files(file)));
    }
    // Filters that only a small part of the file can match, because it's in the column's order.
    for writer in ["duckdb_v1", "duckdb_v2", "pyarrow"] {
        let sql = "SELECT sum(random), count(*) FROM {} WHERE sorted < 600000";
        queries.push(query(format!("narrow, sorted, {writer}"), sql, Source::Files(synthetic(writer))));
    }
    for writer in ["duckdb", "pyarrow"] {
        let sql = "SELECT sum(l_partkey), count(*) FROM {} WHERE l_orderkey < 600000";
        let file = data().join(format!("tpch/lineitem_{writer}.parquet"));
        queries.push(query(format!("narrow, l_orderkey, {writer}"), sql, Source::Files(file)));
    }
    for (name, sql) in [
        ("count ads", "SELECT count(*) FROM {} WHERE \"AdvEngineID\" <> 0"),
        ("sums", "SELECT sum(\"AdvEngineID\"), count(*), sum(\"ResolutionWidth\") FROM {}"),
        ("one counter", "SELECT count(*), sum(\"IsRefresh\"), sum(\"RegionID\") FROM {} WHERE \"CounterID\" = 62"),
    ] {
        queries.push(query(format!("clickbench, {name}"), sql, Source::Files(data().join("hits/*.parquet"))));
    }
    queries
}

/// Milliseconds.
struct Times {
    best: f64,
    median: f64,
}

impl Times {
    /// Only looks at the last runs.
    fn new(all: Vec<f64>) -> Self {
        let mut times = all[all.len() - RUNS..].to_vec();
        times.sort_by(f64::total_cmp);
        Times { best: times[0], median: times[RUNS / 2] }
    }
}

impl std::fmt::Display for Times {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{:.1} ({:.1})", self.best, self.median)
    }
}

fn run(command: &mut Command, input: &str) -> String {
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    let (stdout, stderr) = (String::from_utf8(output.stdout).unwrap(), String::from_utf8_lossy(&output.stderr));
    let failed = !output.status.success() || stdout.contains("rror") || stderr.contains("rror");
    assert!(!failed, "{command:?} failed: {stdout}{stderr}");
    stdout
}

fn duckdb(database: Option<&Path>, script: &str) -> String {
    let mut command = Command::new("duckdb");
    command.args(["-no-agent", "-batch"]);
    if let Some(database) = database {
        command.arg("-readonly").arg(database);
    }
    run(&mut command, script)
}

/// The numbers in the lines that start with `prefix`, times 1000.
fn milliseconds(output: &str, prefix: &str) -> Vec<f64> {
    let number = |line: &str| line.strip_prefix(prefix)?.split(' ').next()?.parse::<f64>().ok();
    output.lines().filter_map(number).map(|seconds| seconds * 1000.0).collect()
}

fn time_duckdb(query: &Query, warmups: usize) -> Times {
    let (database, table) = match &query.source {
        Source::Memory => (Some(data().join("ints.db")), "ints".into()),
        Source::Files(path) => (None, format!("'{}'", path.display())),
    };
    let sql = query.sql.replace("{}", &table);
    let mut script = String::from("SET enable_progress_bar = false;\n.mode list\n.headers off\n.timer on\n");
    script += &format!("{sql};\n").repeat(warmups + RUNS);
    Times::new(milliseconds(&duckdb(database.as_deref(), &script), "Run Time (s): real "))
}

fn time_datafusion(query: &Query, warmups: usize) -> Times {
    let (setup, table) = match &query.source {
        Source::Memory => (format!("CREATE TABLE ints AS SELECT * FROM '{}/ints_plain.parquet';\n", data().display()), "ints".into()),
        Source::Files(path) => (String::new(), format!("'{}'", path.display())),
    };
    let queries = format!("{};\n", query.sql.replace("{}", &table)).repeat(warmups + RUNS);
    let mut command = Command::new(data().join("../tools/bin/datafusion-cli"));
    // It leaves its history in the current directory.
    command.args(["--format", "csv"]).current_dir(std::env::temp_dir());
    let output = run(&mut command, &(setup + &queries));
    Times::new(milliseconds(&output, "Elapsed "))
}

/// Also returns how many runs were for warming up.
fn time_ours(query: &Query, engine: &mut Engine) -> (Times, usize) {
    let table = match &query.source {
        Source::Memory => "ints".into(),
        Source::Files(path) => format!("'{}'", path.display()),
    };
    let sql = query.sql.replace("{}", &table);
    let run = || {
        let start = Instant::now();
        std::hint::black_box(engine.query(&sql).unwrap());
        start.elapsed().as_secs_f64()
    };
    run();
    let warmups = (WARMUP / run()).ceil() as usize;
    let times = (0..warmups + RUNS).map(|_| run() * 1000.0).collect();
    (Times::new(times), warmups)
}

/// How many kernels a query needs in a new process, and how long it takes to generate them.
fn compiling(query: &Query) -> String {
    let Source::Files(path) = &query.source else { return "-".into() };
    let sql = query.sql.replace("{}", &format!("'{}'", path.display()));
    let output = Command::new(env!("CARGO_BIN_EXE_sqlasm")).args(["--timing", &sql]).output().unwrap();
    let text = String::from_utf8(output.stderr).unwrap();
    // "Generated 3 kernels in 120.5µs, added up over all threads."
    let (_, text) = text.split_once("Generated ").expect("it prints statistics");
    text.split(',').next().unwrap().replace(" kernels", "")
}

/// The table `ints` as arrays.
fn ints() -> MemoryTable {
    let output = duckdb(Some(&data().join("ints.db")), ".mode csv\n.headers off\nSELECT a, b, v, k FROM ints;\n");
    let mut columns = [(); 4].map(|_| Vec::with_capacity(20_000_000));
    for line in output.lines() {
        columns.iter_mut().zip(line.split(',')).for_each(|(column, cell)| column.push(cell.parse::<i64>().unwrap()));
    }
    let [a, b, v, k] = columns;
    let int32 = |values: Vec<i64>| MemoryColumn::int32(&values.into_iter().map(|v| v as i32).collect::<Vec<_>>());
    let columns = [("a", int32(a)), ("b", int32(b)), ("v", MemoryColumn::int64(&v)), ("k", int32(k))];
    MemoryTable::new(columns.into_iter().map(|(name, column)| (name.into(), column)).collect())
}

fn main() {
    let filter = std::env::args().skip(1).find(|a| !a.starts_with("--")).unwrap_or_default();
    let wanted = |name: &str| match &filter[..] {
        "" => QUICK.contains(&name),
        "all" => true,
        part => name.contains(part),
    };
    let mut queries: Vec<Query> = queries().into_iter().filter(|q| wanted(&q.name)).collect();
    if let Some(Query { name, sql, source }) = queries.first() {
        let source = match source {
            Source::Memory => Source::Memory,
            Source::Files(path) => Source::Files(path.clone()),
        };
        queries.push(Query { name: format!("{name}, again"), sql: sql.clone(), source });
    }
    let mut engine = Engine::new(Options::default());
    if queries.iter().any(|q| matches!(q.source, Source::Memory)) {
        engine.add("ints", ints());
    }
    println!("Best (median) of {RUNS} runs, in ms.\n");
    println!("| Query | DuckDB | DataFusion | Ours | Faster than the better one | Kernels |\n|---|---|---|---|---|---|");
    for query in &queries {
        let pause = || std::thread::sleep(Duration::from_millis(300));
        pause();
        let (ours, warmups) = time_ours(query, &mut engine);
        pause();
        let duckdb = time_duckdb(query, warmups);
        pause();
        let datafusion = time_datafusion(query, warmups);
        let faster = duckdb.best.min(datafusion.best) / ours.best;
        println!("| {} | {duckdb} | {datafusion} | {ours} | {faster:.1}x | {} |", query.name, compiling(query));
    }
}
