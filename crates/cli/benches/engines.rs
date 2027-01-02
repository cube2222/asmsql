//! Compares the engine with DuckDB and DataFusion, on different kinds of data:
//!
//! ```sh
//! cargo bench -p cli            # a few queries of different kinds, takes about 20 seconds
//! cargo bench -p cli -- tpch    # only queries whose name contains "tpch". There can be several parts, such as "tpch|sort"
//! cargo bench -p cli -- all     # everything, takes about 10 minutes
//! cargo bench -p cli -- all --others  # also measures the other engines again, which takes over an hour
//! cargo bench -p cli -- all --names   # only prints the names of these queries
//! ```
//!
//! The times of the other engines are only measured once, and then kept in `local/data/bench/others.tsv`. If an engine or a query changes, it's measured again.
//! If data changes, that needs `--others`. At the end, some queries run in DuckDB again. If their times differ from the stored ones, the machine isn't in the same
//! state, and nothing can be compared. If something else uses the CPU while one of our queries is measured, it's measured again. Only Linux says that.
//!
//! It needs the data from `scripts/data.sh`, and DuckDB and DataFusion from `scripts/linux_setup.sh`, compiled for this
//! CPU. It makes its own synthetic files the first time. The queries over JSON and CSV files are left out
//! if `local/data/reviews/books.json` or `local/data/csv/lineitem.csv` is missing. All times are wall-clock
//! milliseconds: the best and the median run. Files are opened again for every run.
//!
//! A MacBook gets slower when it's hot, so there's a pause before each measurement, until macOS doesn't slow it down
//! anymore. If it still got too hot meanwhile, that's printed. The first query is repeated at the end. If
//! its times differ a lot, the others can't be trusted either. It also needs a while to reach its full speed after a pause, so all engines first run a query a few times
//! without measuring it, and more often if it's short.
//!
//! On Linux, files are first read again from the disk. How they got into the page cache can make a query 2.5 times slower.

#[path = "engines/heat.rs"]
mod heat;
#[path = "engines/others.rs"]
mod others;
#[path = "engines/quiet.rs"]
mod quiet;

use heat::{cool_down, is_hot};
use others::{Others, measure};
use quiet::{MOST_REPEATED, Watch};
use runtime::{Engine, MemoryColumn, MemoryTable, Options, Type, allow_many_files, give_memory_back, use_large_regions};
use std::{
    collections::BTreeSet,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

const RUNS: usize = 9;

/// How many queries run in DuckDB again if their times are stored.
const CHECKED: usize = 15;

/// How long to run a query before measuring it, in seconds.
const WARMUP: f64 = 0.1;

/// The queries that run by default.
const QUICK: [&str; 21] = [
    "ints, plain, 2 aggregates",
    "ints, delta, 5 aggregates",
    "skewed, duckdb_v1",
    "some_nulls, pyarrow",
    "narrow, sorted, duckdb_v2",
    "narrow, l_orderkey, pyarrow",
    "tpch lineitem, duckdb",
    "clickbench, sums",
    "group, many, plain",
    "group, l_orderkey, pyarrow",
    "sort, random",
    "sort, large rows",
    "top, 10 of 10,000",
    "rows, some rows",
    "expressions, arithmetic, memory",
    "expressions, tpch q6, duckdb",
    "json, a field after a long text",
    "json values, json, four fields",
    "csv, 6th of 16 columns",
    "joins, tpch q9",
    "joins, large table",
];

struct Query {
    name: String,
    /// With `{}` in place of the table, or `{name}` if there are several.
    sql: String,
    source: Source,
}

#[derive(Clone)]
enum Source {
    /// A table in each engine's own format in memory: `ints`, `keys` with keys to group by, `floats`, or `lineitem`
    /// from TPC-H.
    Memory(&'static str),
    Files(PathBuf),
    /// Several Parquet files in the same folder.
    Folder(PathBuf),
    /// The same, but the query calls the tables by their names, and not with brackets.
    Named(PathBuf),
}

/// The names of all Parquet files in a folder, with their paths.
fn tables_in(folder: &Path) -> Vec<(String, PathBuf)> {
    let files = std::fs::read_dir(folder).unwrap().map(|file| file.unwrap().path()).filter(|file| file.extension().is_some_and(|extension| extension == "parquet"));
    files.map(|file| (file.file_stem().unwrap().to_str().unwrap().to_string(), file)).collect()
}

impl Query {
    /// The query over files, which is the same for all engines.
    fn over_files(&self) -> String {
        match &self.source {
            Source::Memory(table) => self.sql.replace("{}", table),
            Source::Named(_) => self.sql.clone(),
            Source::Files(path) => self.sql.replace("{}", &format!("'{}'", path.display())),
            Source::Folder(folder) => {
                let mut parts = self.sql.split('{');
                let start = parts.next().expect("there's always one").to_string();
                parts.fold(start, |sql, part| {
                    let (table, rest) = part.split_once('}').expect("every name ends");
                    format!("{sql}'{}'{rest}", folder.join(format!("{table}.parquet")).display())
                })
            }
        }
    }
}

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().expect("see scripts/data.sh")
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
        let options = match writer.strip_prefix("duckdb_").unwrap() {
            "zstd" => "COMPRESSION zstd".to_string(),
            version => format!("PARQUET_VERSION {version}"),
        };
        duckdb(None, &format!("COPY ({select}) TO '{}' (FORMAT parquet, {options});\n", output.display()));
    }
    output
}

/// Columns to sort by, whose values are spread in different ways. `n` is a random number between 0 and 1.
const SPREADS: [(&str, &str); 8] = [
    ("exponential", "-ln(1 - n) * 1000000000"),
    ("heavy_tail", "1000 / pow(1 - n, 1.5)"),
    ("clusters", "hash(i, 1) % 1000 * 1000000000000 + hash(i) % 4096"),
    ("nearly_sorted", "i * 100 + hash(i) % 1000000"),
    ("sorted_runs", "i % 2500000 * 8 + i // 2500000"),
    ("duplicates", "hash(i) % 5000 * 1000000007"),
    ("two_scales", "hash(i) % 1000000 * (CASE WHEN hash(i, 1) % 100 = 0 THEN 1000000000 ELSE 1 END)"),
    ("full_range", "hash(i)::HUGEINT - 9223372036854775808"),
];

/// Writes these columns to a file, unless it exists.
fn spreads() -> PathBuf {
    let output = data().join("bench/spreads.parquet");
    if !output.exists() {
        let columns: Vec<String> = SPREADS.iter().map(|(name, sql)| format!("({sql})::BIGINT AS {name}")).collect();
        let from = "(SELECT i, (hash(i, 7) >> 11) / 9007199254740992 AS n FROM range(20000000) t(i))";
        let select = format!("SELECT (hash(i, 3) % 1000000)::INTEGER AS a, {} FROM {from}", columns.join(", "));
        duckdb(None, &format!("COPY ({select}) TO '{}' (FORMAT parquet, PARQUET_VERSION v2);\n", output.display()));
    }
    output
}

/// Columns with strings to sort by, which are often the same in their first bytes, or repeated.
const TEXTS: [(&str, &str); 8] = [
    ("hex", "md5(i::VARCHAR)"),
    ("short", "substr(md5((i * 7)::VARCHAR), 1, 4 + (hash(i) % 9)::INTEGER)"),
    ("few", "'category ' || hash(i) % 100"),
    ("urls", "'https://www.example.com/products/category-' || hash(i) % 7 || '/item-' || hash(i, 1) % 100000000"),
    ("repeated_urls", "'https://www.example.com/products/category-' || hash(i, 1) % 7 || '/item-' || hash(i) % 5000"),
    ("sorted", "printf('Customer#%09d', i)"),
    ("nearly_sorted", "printf('Customer#%09d', i + (hash(i) % 100000)::BIGINT)"),
    (
        "sentences",
        "CASE WHEN hash(i, 1) % 10 > 2 THEN array_to_string(list_transform([2, 3, 4, 5, 6], lambda n: \
         (['the', 'quick', 'brown', 'fox', 'jumps', 'over', 'lazy', 'dog', 'query', 'engine'])[1 + (hash(i, n) % 10)::INTEGER]), ' ') END",
    ),
];

/// Writes these columns to a file, unless it exists.
fn texts() -> PathBuf {
    let output = data().join("bench/texts.parquet");
    if !output.exists() {
        let columns: Vec<String> = TEXTS.iter().map(|(name, sql)| format!("{sql} AS {name}")).collect();
        let select = format!("SELECT (hash(i, 7) % 1000000000)::INTEGER AS n, {} FROM range(5000000) t(i)", columns.join(", "));
        duckdb(None, &format!("COPY ({select}) TO '{}' (FORMAT parquet, PARQUET_VERSION v2);\n", output.display()));
    }
    output
}

/// Columns with lists. `n` is the number of a value.
const LISTS: [(&str, &str); 8] = [
    ("small", "list_transform(range((hash(i, 1) % 11)::BIGINT), lambda n: (hash(i, n) % 100000)::INTEGER)"),
    ("large", "list_transform(range((hash(i, 2) % 61)::BIGINT), lambda n: (hash(i, n) % 1000000000)::BIGINT)"),
    ("vectors", "list_transform(range(16), lambda n: ((hash(i, n) % 2000000) / 1000000.0 - 1)::FLOAT)"),
    ("some_nulls", "CASE WHEN hash(i, 3) % 10 > 0 THEN list_transform(range((hash(i, 1) % 11)::BIGINT), lambda n: CASE WHEN hash(i, n) % 10 > 0 THEN (hash(i, n) % 100000)::INTEGER END) END"),
    ("tags", "list_transform(range((hash(i, 4) % 7)::BIGINT), lambda n: 'category ' || hash(i, n) % 100)"),
    ("urls", "list_transform(range((hash(i, 5) % 4)::BIGINT), lambda n: 'https://www.example.com/products/category-' || n || '/item-' || hash(i, n) % 100000000)"),
    ("nested", "list_transform(range((hash(i, 6) % 5)::BIGINT), lambda n: list_transform(range((hash(i, n) % 5)::BIGINT), lambda m: (hash(i, n, m) % 100000)::INTEGER))"),
    ("mostly_empty", "list_transform(range(greatest(0, (hash(i, 7) % 20)::INTEGER - 17)), lambda n: (hash(i, n) % 100000)::INTEGER)"),
];

/// Writes these columns to a file, unless it exists.
fn lists(version: &str) -> PathBuf {
    let output = data().join(format!("bench/lists_{version}.parquet"));
    if !output.exists() {
        let columns: Vec<String> = LISTS.iter().map(|(name, sql)| format!("{sql} AS {name}")).collect();
        let select = format!("SELECT i AS id, {} FROM range(1000000) t(i)", columns.join(", "));
        duckdb(None, &format!("COPY ({select}) TO '{}' (FORMAT parquet, PARQUET_VERSION {version});\n", output.display()));
    }
    output
}

/// Columns with floats, and some others to go with them. `x` has random digits, `price` two digits after the point, and
/// `f` is like what a sensor would measure.
const FLOATS: [(&str, Type, &str); 10] = [
    ("a", Type::Int32, "(hash(i, 3) % 1000000)::INTEGER"),
    ("b", Type::Int32, "(hash(i, 5) % 100 + 1)::INTEGER"),
    ("wide", Type::Int64, "(hash(i, 6) >> 1)::BIGINT"),
    ("few", Type::Int32, "(hash(i, 7) % 100)::INTEGER"),
    ("many", Type::Int32, "(hash(i, 8) % 1000000)::INTEGER"),
    ("x", Type::Float64, "(hash(i, 1) >> 11) / 9007199254740992"),
    ("y", Type::Float64, "(hash(i, 2) >> 11) / 9007199254740992"),
    ("price", Type::Float64, "(hash(i, 4) % 1000000) / 100"),
    ("f", Type::Float32, "(20 + 10 * sin(i / 100000) + (hash(i, 9) % 100) / 50)::FLOAT"),
    ("some_nulls", Type::Float64, "CASE WHEN hash(i, 10) % 10 > 0 THEN (hash(i) >> 11) / 9007199254740992 END"),
];

const FLOAT_ROWS: usize = 10_000_000;

/// Writes these columns to a file, unless it exists.
fn floats(writer: &str) -> PathBuf {
    let output = data().join(format!("bench/floats_{writer}.parquet"));
    if !output.exists() {
        let columns: Vec<String> = FLOATS.iter().map(|(name, _, sql)| format!("{sql} AS {name}")).collect();
        let version = writer.strip_prefix("duckdb_").unwrap();
        let options = format!("FORMAT parquet, PARQUET_VERSION {version}");
        duckdb(None, &format!("COPY (SELECT {} FROM range({FLOAT_ROWS}) t(i)) TO '{}' ({options});\n", columns.join(", "), output.display()));
    }
    output
}

/// Writes a file with lines of a log and when they happened, unless it exists.
fn events() -> PathBuf {
    let output = data().join("bench/events.parquet");
    if !output.exists() {
        let word = |n| format!("(['error', 'user', 'login', 'timeout', 'at', 'from', 'request', 'done', 'retry', 'GET', 'POST', '/index.html', 'cache'])[1 + (hash(i, {n}) % 13)::INTEGER]");
        let address = "CASE WHEN hash(i, 4) % 3 = 0 THEN ' user' || hash(i, 5) % 977 || '@example' || hash(i, 6) % 7 || '.com ' ELSE ' ' END";
        let message = format!("{} || ' ' || {} || {address} || {} || ' ' || hash(i, 7) % 100000", word(1), word(2), word(3));
        let time = "TIMESTAMP '2024-01-01' + INTERVAL (hash(i) % 31536000000) MILLISECOND";
        duckdb(None, &format!("COPY (SELECT {time} AS time, {message} AS message FROM range(5000000) t(i)) TO '{}' (FORMAT parquet);\n", output.display()));
    }
    output
}

/// Writes a file where numbers and dates are text, unless it exists. One in ten of the `mixed` ones isn't a number.
fn as_text() -> PathBuf {
    let output = data().join("bench/as_text.parquet");
    if !output.exists() {
        let columns = [
            ("whole", "(hash(i) % 2000000000)::BIGINT"),
            ("price", "((hash(i, 1) % 100000000)::BIGINT / 100)::DECIMAL(15, 2)"),
            ("exact", "(hash(i, 2) >> 11) / 9007199254740992"),
            ("day", "DATE '1990-01-01' + (hash(i, 3) % 12000)::INTEGER"),
            ("time", "TIMESTAMP '1990-01-01' + INTERVAL (hash(i, 4) % 1000000000000) MILLISECOND"),
            ("mixed", "CASE WHEN hash(i, 5) % 10 = 0 THEN 'N/A' ELSE (hash(i, 6) % 100000)::VARCHAR END"),
        ];
        let columns = columns.map(|(name, sql)| format!("({sql})::VARCHAR AS {name}")).join(", ");
        duckdb(None, &format!("COPY (SELECT {columns} FROM range(2000000) t(i)) TO '{}' (FORMAT parquet);\n", output.display()));
    }
    output
}

/// Tables to join, by their name and number of rows. The rows of `large` have random keys, of which `rare` hardly ever has a match, and
/// those of `wide` keys are far apart. In `medium`, `few` has 16 rows for each number.
const JOINED: [(&str, usize, &str); 3] = [
    (
        "large",
        10_000_000,
        "(hash(i) % 1000)::INTEGER AS small_id, (hash(i, 1) % 1000000)::INTEGER AS medium_id, (hash(i, 2) % 100000000)::BIGINT AS rare, \
         (hash(hash(i, 1) % 1000000) >> 1)::BIGINT AS wide, (hash(i, 3) % 62500)::INTEGER AS few, 'customer number ' || hash(i, 1) % 1000000 AS name, \
         (hash(i, 4) % 1000)::INTEGER AS v, (hash(i, 5) % 1000000)::INTEGER AS a",
    ),
    (
        "medium",
        1_000_000,
        "(i * 7919 % 1000000)::INTEGER AS id, (hash(i * 7919 % 1000000) >> 1)::BIGINT AS wide, (i // 16)::INTEGER AS few, \
         'customer number ' || i * 7919 % 1000000 AS name, (hash(i, 6) % 1000)::INTEGER AS w",
    ),
    ("small", 1000, "i::INTEGER AS id, 'group ' || i % 20 AS name, (i % 100)::INTEGER AS w"),
];

/// Writes these tables to files, unless they exist.
fn joined() -> PathBuf {
    let folder = data().join("bench/joins");
    std::fs::create_dir_all(&folder).unwrap();
    for (name, rows, columns) in JOINED {
        let output = folder.join(format!("{name}.parquet"));
        if !output.exists() {
            duckdb(None, &format!("COPY (SELECT {columns} FROM range({rows}) t(i)) TO '{}' (FORMAT parquet, PARQUET_VERSION v2);\n", output.display()));
        }
    }
    folder
}

/// Some of TPC-H's joins, and synthetic ones: small and large tables, and few or many matches.
fn join_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, folder: PathBuf| queries.push(Query { name: format!("joins, {name}"), sql: sql.into(), source: Source::Folder(folder) });
    for (name, sql) in [
        ("tpch q3", include_str!("tpch/q03.sql")),
        ("tpch q5", include_str!("tpch/q05.sql")),
        ("tpch q7", include_str!("tpch/q07.sql")),
        ("tpch q8", include_str!("tpch/q08.sql")),
        ("tpch q9", include_str!("tpch/q09.sql")),
        ("tpch q10", include_str!("tpch/q10.sql")),
        ("tpch q12", include_str!("tpch/q12.sql")),
        ("tpch q14", include_str!("tpch/q14.sql")),
        ("tpch q19", include_str!("tpch/q19.sql")),
    ] {
        // Everything has to be on a single line, because all engines get many of them at once.
        add(name, &sql.split_whitespace().collect::<Vec<_>>().join(" "), data().join("tpch/tables"));
    }
    for (name, sql) in [
        ("small table", "SELECT sum(v * w), count(*) FROM {large} l JOIN {small} s ON l.small_id = s.id"),
        ("small table, 5% match", "SELECT sum(v), count(*) FROM {large} l JOIN {small} s ON l.small_id = s.id WHERE s.name = 'group 7'"),
        ("large table", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON l.medium_id = m.id"),
        ("large table, 1% match", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON l.rare = m.id"),
        ("large table, wide keys", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON l.wide = m.wide"),
        ("large table, text keys", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON l.name = m.name"),
        ("16 matches", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON l.few = m.few WHERE l.a < 100000"),
        ("three tables, group", "SELECT s.name, sum(v), max(m.w) FROM {large} l JOIN {medium} m ON l.medium_id = m.id JOIN {small} s ON l.small_id = s.id GROUP BY s.name"),
        ("rows", "SELECT m.name, l.v FROM {large} l JOIN {medium} m ON l.medium_id = m.id WHERE l.a < 10000"),
        ("two keys", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON l.medium_id = m.id AND l.wide = m.wide"),
        ("skewed keys", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON CASE WHEN l.a < 500000 THEN 7 ELSE l.wide END = m.wide"),
        ("null keys", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON CASE WHEN l.a < 300000 THEN l.medium_id END = m.id"),
        ("short text keys", "SELECT sum(v * w), count(*) FROM {large} l JOIN {medium} m ON substring(l.name, 17, 12) = substring(m.name, 17, 12)"),
        ("two large tables", "SELECT count(*), sum(a.v) FROM {large} a JOIN {large} b ON a.rare = b.rare"),
        // Other kinds, with either side as the smaller one.
        ("semi, small right side", "SELECT sum(v), count(*) FROM {large} l SEMI JOIN {small} s ON l.small_id = s.id AND s.name = 'group 7'"),
        ("semi, small left side", "SELECT sum(w), count(*) FROM {medium} m SEMI JOIN {large} l ON l.medium_id = m.id AND l.v < 100 WHERE m.w < 50"),
        ("semi, more conditions", "SELECT sum(w), count(*) FROM {medium} m SEMI JOIN {large} l ON l.medium_id = m.id AND l.v < m.w"),
        ("anti, small right side", "SELECT sum(v), count(*) FROM {large} l ANTI JOIN {medium} m ON l.rare = m.id"),
        ("anti, small left side", "SELECT sum(w), count(*) FROM {medium} m ANTI JOIN {large} l ON l.medium_id = m.id AND l.v < 100 WHERE m.w < 50"),
        ("left, few match", "SELECT sum(v), sum(w), count(*) FROM {large} l LEFT JOIN {medium} m ON l.rare = m.id"),
        ("left, small left side", "SELECT m.id, count(l.v) AS n FROM {medium} m LEFT JOIN {large} l ON l.medium_id = m.id WHERE m.w < 50 GROUP BY m.id ORDER BY n DESC, m.id LIMIT 10"),
        ("left, more conditions", "SELECT sum(v), sum(w), count(*) FROM {large} l LEFT JOIN {medium} m ON l.medium_id = m.id AND l.v < m.w"),
        ("full", "SELECT sum(v), sum(w), count(*) FROM {large} l FULL JOIN {medium} m ON l.rare = m.id"),
        // Without an equality, or with a range next to it.
        ("less than", "SELECT count(*), sum(m.w) FROM {medium} m JOIN {small} s ON m.few < s.id"),
        ("between", "SELECT count(*), sum(s.w) FROM {large} l JOIN {small} s ON l.v BETWEEN s.id AND s.id + 2"),
        ("equal and between", "SELECT count(*), sum(m.w) FROM {large} l JOIN {medium} m ON l.v = m.w AND m.id BETWEEN l.a AND l.a + 1000 WHERE l.a < 10000"),
        ("semi, less than", "SELECT count(*), sum(m.w) FROM {medium} m SEMI JOIN {large} l ON l.a > m.id * 2 AND l.v = 7 WHERE m.w < 5"),
        ("either of two", "SELECT count(*), sum(m.w) FROM {medium} m JOIN {small} s ON m.id = s.id OR m.few = s.id WHERE m.w < 50"),
        ("grouped pairs", "SELECT s.id, count(*), sum(m.w) FROM {medium} m JOIN {small} s ON m.few < s.id GROUP BY s.id"),
        ("numbers from text as keys", "SELECT sum(l.v * m.w), count(*) FROM {large} l JOIN {medium} m ON CAST(substring(l.name, 17, 12) AS BIGINT) = m.id"),
    ] {
        add(name, sql, joined());
    }
    // As long as they need subqueries, these are written by hand.
    let lineitem = "SEMI JOIN {lineitem} l2 ON l2.l_orderkey = l1.l_orderkey AND l2.l_suppkey <> l1.l_suppkey \
        ANTI JOIN {lineitem} l3 ON l3.l_orderkey = l1.l_orderkey AND l3.l_suppkey <> l1.l_suppkey AND l3.l_receiptdate > l3.l_commitdate";
    let q21 = format!(
        "SELECT s_name, count(*) AS numwait FROM {{supplier}} s JOIN {{lineitem}} l1 ON s_suppkey = l1.l_suppkey JOIN {{orders}} o ON o_orderkey = l1.l_orderkey \
         JOIN {{nation}} n ON s_nationkey = n_nationkey {lineitem} \
         WHERE o_orderstatus = 'F' AND l1.l_receiptdate > l1.l_commitdate AND n_name = 'SAUDI ARABIA' GROUP BY s_name ORDER BY numwait DESC, s_name LIMIT 100"
    );
    for (name, sql) in [
        (
            "by hand, q4",
            "SELECT o_orderpriority, count(*) AS order_count FROM {orders} o SEMI JOIN {lineitem} l ON l_orderkey = o_orderkey AND l_commitdate < l_receiptdate \
             WHERE o_orderdate >= DATE '1993-07-01' AND o_orderdate < DATE '1993-10-01' GROUP BY o_orderpriority ORDER BY o_orderpriority",
        ),
        (
            "by hand, q13",
            "SELECT c_custkey, count(o_orderkey) AS c_count FROM {customer} c LEFT JOIN {orders} o ON c_custkey = o_custkey AND o_comment NOT LIKE '%special%requests%' \
             GROUP BY c_custkey ORDER BY c_count DESC, c_custkey LIMIT 10",
        ),
        (
            "by hand, q16",
            "SELECT p_brand, p_type, p_size, count(DISTINCT ps_suppkey) AS supplier_cnt FROM {partsupp} ps JOIN {part} p ON p_partkey = ps_partkey \
             ANTI JOIN {supplier} s ON ps_suppkey = s_suppkey AND s_comment LIKE '%Customer%Complaints%' \
             WHERE p_brand <> 'Brand#45' AND p_type NOT LIKE 'MEDIUM POLISHED%' AND p_size IN (49, 14, 23, 45, 19, 3, 36, 9) \
             GROUP BY p_brand, p_type, p_size ORDER BY supplier_cnt DESC, p_brand, p_type, p_size",
        ),
        ("by hand, q21", &q21),
        (
            "by hand, q22",
            "SELECT substring(c_phone, 1, 2) AS cntrycode, count(*) AS numcust, sum(c_acctbal) AS totacctbal FROM {customer} c ANTI JOIN {orders} o ON o_custkey = c_custkey \
             WHERE substring(c_phone, 1, 2) IN ('13', '31', '23', '29', '30', '18', '17') AND c_acctbal > 5004.27 GROUP BY substring(c_phone, 1, 2) ORDER BY cntrycode",
        ),
    ] {
        add(name, sql, data().join("tpch/tables"));
    }
}

/// Joins by time: how many sessions were active in each minute, the rate that was valid for a trade, periods that overlap, and the latest price before a trade. In a minute, up to 546
/// sessions are active, and each one is in 10 minutes on average.
fn period_queries(queries: &mut Vec<Query>) {
    for (name, sql) in [
        ("active in each minute", "SELECT max(n), sum(n) FROM (SELECT minute, count(*) AS n FROM {minutes} m JOIN {sessions} s ON started <= minute AND minute < ended GROUP BY minute) AS t"),
        ("active, left join", "SELECT max(n), sum(n), count(*) FROM (SELECT minute, count(s.id) AS n FROM {minutes} m LEFT JOIN {sessions} s ON started <= minute AND minute < ended GROUP BY minute) AS t"),
        ("active, sum and avg", "SELECT max(n), max(total), max(pages) FROM (SELECT minute, count(*) AS n, sum(price) AS total, avg(pages) AS pages FROM {minutes} m JOIN {sessions} s ON started <= minute AND minute < ended GROUP BY minute) AS t"),
        ("active, subquery", "SELECT max(n), sum(n) FROM (SELECT (SELECT count(*) FROM {sessions} s WHERE started <= minute AND minute < ended) AS n FROM {minutes} m WHERE minute >= TIMESTAMP '2026-01-15 12:00:00' AND minute < TIMESTAMP '2026-01-15 14:00:00') AS t"),
        ("active, for each country", "SELECT max(n), sum(n) FROM (SELECT country, minute, count(*) AS n FROM {minutes} m JOIN {sessions} s ON started <= minute AND minute < ended GROUP BY country, minute) AS t"),
        ("active, max", "SELECT max(most), sum(most) FROM (SELECT minute, max(pages) AS most FROM {minutes} m JOIN {sessions} s ON started <= minute AND minute < ended GROUP BY minute) AS t"),
        ("valid rates", "SELECT count(*), sum(amount * rate) FROM {trades} t JOIN {rates} r ON r.symbol = t.symbol AND valid_from <= time AND (valid_to IS NULL OR time < valid_to)"),
        ("overlaps, same user", "SELECT count(*), sum(b.pages) FROM {sessions} a JOIN {sessions} b ON a.user_id = b.user_id AND a.id < b.id AND a.started < b.ended AND b.started < a.ended"),
        ("overlaps, no key", "SELECT count(*), sum(pages) FROM {incidents} i JOIN {sessions} s ON s.started < i.ended AND i.started < s.ended"),
        ("as-of, all trades", "SELECT count(*), sum(amount * price) FROM {trades} t ASOF JOIN {prices} p ON p.symbol = t.symbol AND t.time >= p.time"),
        ("as-of, few trades", "SELECT count(*), sum(amount * price) FROM {few_trades} t ASOF JOIN {prices} p ON p.symbol = t.symbol AND t.time >= p.time"),
    ] {
        queries.push(Query { name: format!("periods, {name}"), sql: sql.into(), source: Source::Folder(data().join("periods")) });
    }
}

/// TPC-H's other queries, and synthetic ones where the outer query needs a different share of what a subquery could calculate.
fn subquery_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, folder: PathBuf| {
        let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        queries.push(Query { name: format!("subqueries, {name}"), sql, source: Source::Folder(folder) });
    };
    for (name, sql) in [
        ("tpch q2", include_str!("tpch/q02.sql")),
        ("tpch q4", include_str!("tpch/q04.sql")),
        ("tpch q11", include_str!("tpch/q11.sql")),
        ("tpch q13", include_str!("tpch/q13.sql")),
        ("tpch q15", include_str!("tpch/q15.sql")),
        ("tpch q16", include_str!("tpch/q16.sql")),
        ("tpch q17", include_str!("tpch/q17.sql")),
        ("tpch q18", include_str!("tpch/q18.sql")),
        ("tpch q20", include_str!("tpch/q20.sql")),
        ("tpch q21", include_str!("tpch/q21.sql")),
        ("tpch q22", include_str!("tpch/q22.sql")),
        // It's all that connects the other two tables.
        ("between two tables", "SELECT count(*), sum(o_totalprice) FROM {supplier} s JOIN {orders} o ON o_orderkey IN (SELECT l_orderkey FROM {lineitem} WHERE l_suppkey = s_suppkey) WHERE s_suppkey <= 100"),
    ] {
        add(name, sql, data().join("tpch/tables"));
    }
    for (keys, outer, inner) in [("numbers", "id", "medium_id"), ("wide keys", "wide", "wide"), ("text keys", "name", "name")] {
        for share in [1, 100, 300, 500, 1000] {
            let sql = format!("SELECT count(*), sum(w) FROM {{medium}} m WHERE m.w < {share} AND m.w < (SELECT avg(l.v) FROM {{large}} l WHERE l.{inner} = m.{outer})");
            add(&format!("{keys}, {} of 1000 needed", share), &sql, joined());
        }
    }
    for (name, sql) in [
        ("exists", "SELECT count(*) FROM {medium} m WHERE EXISTS (SELECT * FROM {large} l WHERE l.medium_id = m.id AND l.v > 900)"),
        ("not exists, few", "SELECT count(*) FROM {medium} m WHERE m.w < 10 AND NOT EXISTS (SELECT * FROM {large} l WHERE l.medium_id = m.id)"),
        ("in, groups", "SELECT sum(w) FROM {medium} WHERE id IN (SELECT medium_id FROM {large} GROUP BY medium_id HAVING count(*) > 15)"),
        ("a single value", "SELECT sum(v), count(*) FROM {large} WHERE a < (SELECT avg(a) FROM {large})"),
        ("groups in from", "SELECT n, count(*) FROM (SELECT medium_id, count(*) AS n FROM {large} GROUP BY medium_id) AS s GROUP BY n"),
        ("groups in a join", "SELECT sum(w * n) FROM {medium} m JOIN (SELECT medium_id, count(*) AS n FROM {large} GROUP BY medium_id) AS s ON s.medium_id = m.id"),
        ("sums up to a value", "SELECT count(*), sum(s) FROM (SELECT (SELECT sum(m.w) FROM {medium} m WHERE m.few < s.id) AS s FROM {small} s) AS t"),
        ("the latest one before", "SELECT count(*), sum(x) FROM {medium} m, LATERAL (SELECT b.id AS x FROM {medium} b WHERE b.few = m.few AND b.id < m.id ORDER BY b.id DESC LIMIT 1) AS t WHERE m.w < 100"),
        ("used twice", "WITH s AS (SELECT medium_id, sum(v) AS n FROM {large} GROUP BY medium_id) SELECT medium_id, n FROM s WHERE n = (SELECT max(n) FROM s)"),
    ] {
        add(name, sql, joined());
    }
}

fn queries() -> Vec<Query> {
    let query = |name: String, sql: &str, source| Query { name, sql: sql.into(), source };
    let filter = "SELECT sum(v), count(*) FROM {} WHERE a < 500000";
    let five = "SELECT sum(v), sum(b), sum(k), sum(a), count(*) FROM {} WHERE a < 500000";
    let mut queries = vec![];
    for (name, sql) in [("2 aggregates", filter), ("5 aggregates", five)] {
        queries.push(query(format!("ints, memory, {name}"), sql, Source::Memory("ints")));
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
        queries.push(query(format!("tpch lineitem, {writer}"), sql, Source::Files(file.clone())));
        let decimals = "SELECT sum(l_extendedprice), sum(l_quantity), sum(l_discount), count(*) FROM {}";
        queries.push(query(format!("tpch decimals, {writer}"), decimals, Source::Files(file)));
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
    zstd_queries(&mut queries);
    grouping_queries(&mut queries);
    distinct_queries(&mut queries);
    text_of_groups_queries(&mut queries);
    list_queries(&mut queries);
    list_file_queries(&mut queries);
    rollup_queries(&mut queries);
    sorting_queries(&mut queries);
    expression_queries(&mut queries);
    float_queries(&mut queries);
    function_queries(&mut queries);
    clickbench_queries(&mut queries);
    line_queries(&mut queries);
    json_value_queries(&mut queries);
    join_queries(&mut queries);
    period_queries(&mut queries);
    subquery_queries(&mut queries);
    set_queries(&mut queries);
    recursion_queries(&mut queries);
    window_queries(&mut queries);
    tpcds_queries(&mut queries);
    join_order_queries(&mut queries);
    queries
}

/// Window functions over partitions of all sizes. `repeated` has 100 values, half of the rows have the same `skewed`, and `a` has a million values.
fn window_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source| queries.push(Query { name: format!("windows, {name}"), sql: sql.into(), source });
    let [few, skewed, many, one] = ["PARTITION BY repeated", "PARTITION BY skewed", "PARTITION BY a", ""];
    for (name, function) in [
        ("whole, few partitions", format!("sum(random) OVER ({few})")),
        ("whole, many partitions", format!("sum(random) OVER ({many})")),
        ("whole, one partition", format!("sum(random) OVER ({one})")),
        ("whole, different values", format!("count(DISTINCT sorted % 1000) OVER ({few})")),
        ("rank, few partitions", format!("rank() OVER ({few} ORDER BY random)")),
        ("rank, skewed", format!("rank() OVER ({skewed} ORDER BY random)")),
        ("rank, many partitions", format!("rank() OVER ({many} ORDER BY random)")),
        ("rank, one partition", format!("rank() OVER ({one} ORDER BY random)")),
        ("rank, many ties", format!("rank() OVER ({skewed} ORDER BY repeated)")),
        ("running sum, skewed", format!("sum(random) OVER ({skewed} ORDER BY sorted)")),
        ("running sum, one partition", format!("sum(random) OVER ({one} ORDER BY sorted)")),
        ("previous row, many partitions", format!("sorted - lag(sorted) OVER ({many} ORDER BY sorted)")),
        ("average of 7 rows", format!("avg(random) OVER ({few} ORDER BY sorted ROWS 6 PRECEDING)")),
        ("largest of 1,000 rows", format!("max(random) OVER ({one} ORDER BY sorted ROWS BETWEEN 500 PRECEDING AND 499 FOLLOWING)")),
        ("largest within 1,000", format!("max(random) OVER ({few} ORDER BY sorted RANGE 1000 PRECEDING)")),
    ] {
        add(name, &format!("SELECT a, {function} FROM {{}}"), Source::Files(synthetic("duckdb_v2")));
    }
    for (name, sql) in [
        ("five functions", "SELECT a, row_number() OVER w, sum(random) OVER w, avg(a) OVER w, max(random) OVER w, lead(random) OVER w FROM {} WINDOW w AS (PARTITION BY skewed ORDER BY sorted)"),
        ("large rows", "SELECT *, row_number() OVER (PARTITION BY skewed ORDER BY random) FROM {}"),
        ("latest, few partitions", "SELECT repeated, a FROM {} QUALIFY row_number() OVER (PARTITION BY repeated ORDER BY sorted DESC) = 1"),
        ("latest, many partitions", "SELECT a, random FROM {} QUALIFY row_number() OVER (PARTITION BY a ORDER BY sorted DESC) = 1"),
        ("best 10, skewed", "SELECT skewed, random FROM {} QUALIFY rank() OVER (PARTITION BY skewed ORDER BY random) <= 10"),
    ] {
        add(name, sql, Source::Files(synthetic("duckdb_v2")));
    }
    for (name, sql) in [
        ("text as the partition", "SELECT n, rank() OVER (PARTITION BY repeated_urls ORDER BY n) FROM {}"),
        ("text as the order", "SELECT n, rank() OVER (PARTITION BY few ORDER BY urls) FROM {}"),
    ] {
        add(name, sql, Source::Files(texts()));
    }
    add("running sum of floats", "SELECT a, sum(x) OVER (PARTITION BY b ORDER BY a) FROM {}", Source::Files(floats("duckdb_v2")));
}

/// TPC-DS, whose 99 queries need nearly everything. Those that we can't run yet are left out.
fn tpcds_queries(queries: &mut Vec<Query>) {
    let source = Source::Named(data().join("tpcds/export"));
    let all = include_str!("../../runtime/tests/queries/tpcds.sql").split("-- query ").skip(1);
    for (number, sql) in all.map(|part| part.split_once('\n').expect("the number has its own line")) {
        // Everything goes into one line, so comments have to go.
        let sql = sql.lines().filter_map(|line| line.split("--").next()).flat_map(str::split_whitespace).collect::<Vec<_>>().join(" ");
        queries.push(Query { name: format!("tpcds, q{number}"), sql, source: source.clone() });
    }
}

/// The Join Order Benchmark: up to 17 joins in each query, over real data that's hard to estimate.
fn join_order_queries(queries: &mut Vec<Query>) {
    let folder = data().join("job");
    let files = std::fs::read_dir(folder.join("queries")).unwrap().map(|file| file.unwrap().path());
    // The others are its schema, with names that don't start with a number.
    let mut all: Vec<(u32, String, PathBuf)> = files
        .filter_map(|file| {
            let name = file.file_stem()?.to_str()?.to_string();
            Some((name.trim_end_matches(char::is_alphabetic).parse().ok()?, name, file))
        })
        .collect();
    all.sort();
    for (_, name, file) in all {
        let sql = std::fs::read_to_string(file).unwrap().split_whitespace().collect::<Vec<_>>().join(" ");
        // Our parser takes `at` for a keyword.
        let sql = sql.trim_end_matches(';').replace(" AS at,", " AS akat,").replace(" AS at ", " AS akat ").replace(" at.", " akat.").replace("(at.", "(akat.");
        queries.push(Query { name: format!("job, {name}"), sql, source: Source::Named(folder.clone()) });
    }
}

/// Files that are compressed with zstd, which are otherwise the same as others.
fn zstd_queries(queries: &mut Vec<Query>) {
    let kinds = synthetic("duckdb_zstd");
    let lineitem = data().join("bench/lineitem_zstd.parquet");
    if !lineitem.exists() {
        duckdb(None, &format!("COPY '{}/tpch/tables/lineitem.parquet' TO '{}' (FORMAT parquet, COMPRESSION zstd);\n", data().display(), lineitem.display()));
    }
    for (name, sql, file) in [
        ("random", "SELECT sum(random), count(*) FROM {} WHERE a < 500000", &kinds),
        ("sorted", "SELECT sum(sorted), count(*) FROM {} WHERE a < 500000", &kinds),
        ("five columns", "SELECT sum(random), sum(sorted), sum(repeated), sum(skewed), sum(some_nulls) FROM {}", &kinds),
        ("groups", "SELECT skewed, count(*), sum(random) FROM {} GROUP BY skewed", &kinds),
        ("tpch q1", "SELECT l_returnflag, l_linestatus, sum(l_quantity), sum(l_extendedprice * (1 - l_discount)), avg(l_discount), count(*) FROM {} WHERE l_shipdate <= DATE '1998-09-02' GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus", &lineitem),
        ("tpch q6", "SELECT sum(l_extendedprice * l_discount) FROM {} WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1995-01-01' AND l_discount BETWEEN 0.05 AND 0.07 AND l_quantity < 24", &lineitem),
        ("like", "SELECT count(*) FROM {} WHERE l_comment LIKE '%special%requests%'", &lineitem),
    ] {
        queries.push(Query { name: format!("zstd, {name}"), sql: sql.into(), source: Source::Files(file.clone()) });
    }
}

/// Trees and graphs for recursions, with their rows in random order.
const CONNECTED: [(&str, &str); 5] = [
    // Small, because DuckDB reads all of it in each round.
    ("chain", "SELECT i::INTEGER AS id, (i + 1)::INTEGER AS next FROM range(20000) t(i) ORDER BY hash(i)"),
    // Everybody has ten children.
    ("wide", "SELECT i::INTEGER AS id, CASE WHEN i > 0 THEN ((i - 1) // 10)::INTEGER END AS parent FROM range(5000000) t(i) ORDER BY hash(i)"),
    // Everybody is the child of somebody before them, which makes about 45 levels.
    ("tree", "SELECT i::INTEGER AS id, CASE WHEN i > 0 THEN (hash(i + 7) % i)::INTEGER END AS parent, 'part ' || i AS name FROM range(3000000) t(i) ORDER BY hash(i)"),
    ("graph", "SELECT (hash(i, 1) % 100000)::INTEGER AS a, (hash(i, 2) % 100000)::INTEGER AS b FROM range(1000000) t(i)"),
    ("rings", "SELECT i::INTEGER AS a, (i // 20 * 20 + (i + 1) % 20)::INTEGER AS b FROM range(2000000) t(i) ORDER BY hash(i)"),
];

/// Writes these tables to files, unless they exist.
fn connected() -> PathBuf {
    let folder = data().join("bench/recursion");
    std::fs::create_dir_all(&folder).unwrap();
    for (name, select) in CONNECTED {
        let output = folder.join(format!("{name}.parquet"));
        if !output.exists() {
            duckdb(None, &format!("COPY ({select}) TO '{}' (FORMAT parquet, PARQUET_VERSION v2);\n", output.display()));
        }
    }
    folder
}

/// `WITH RECURSIVE`, with few and many rounds, and few and many rows in each. There are fewer rounds than ours could do, because DuckDB takes long for each of them.
fn recursion_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str| queries.push(Query { name: format!("recursion, {name}"), sql: format!("WITH RECURSIVE {sql}"), source: Source::Folder(connected()) });
    add("a series", "r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 100000) SELECT count(*), sum(n) FROM r");
    add("many series", "r (id, n) AS (SELECT id, 0 FROM {chain} WHERE id < 10000 UNION ALL SELECT id, n + 1 FROM r WHERE n < 300) SELECT count(*), sum(n) FROM r");
    add("a chain", "r (id) AS (SELECT 15000 UNION ALL SELECT c.next FROM r JOIN {chain} AS c ON c.id = r.id) SELECT count(*), max(id) FROM r");
    let down = |start: &str| format!("r (id, level) AS ({start} UNION ALL SELECT p.id, level + 1 FROM r JOIN {{wide}} AS p ON p.parent = r.id) SELECT count(*), max(level) FROM r");
    add("all descendants", &down("SELECT id, 0 FROM {wide} WHERE parent IS NULL"));
    add("descendants of one", &down("SELECT 777, 0"));
    add(
        "paths",
        "r (id, path) AS (SELECT id, name FROM {tree} WHERE id = 0 UNION ALL SELECT p.id, r.path || '/' || p.name FROM r JOIN {tree} AS p ON p.parent = r.id WHERE length(r.path) < 60) \
         SELECT count(*), max(path) FROM r",
    );
    add("union, a graph", "r (id) AS (SELECT 5 UNION SELECT g.b FROM r JOIN {graph} AS g ON g.a = r.id) SELECT count(*), sum(id) FROM r");
    add("union, rings", "r (start, id) AS (SELECT a, a FROM {rings} WHERE a % 200 = 0 UNION SELECT start, g.b FROM r JOIN {rings} AS g ON g.a = r.id) SELECT count(*), sum(id) FROM r");
}

/// `UNION`, `INTERSECT` and `EXCEPT`. Both sides are from the same file, which the other engines don't notice either.
fn set_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source: PathBuf| queries.push(Query { name: format!("sets, {name}"), sql: sql.into(), source: Source::Files(source) });
    let kinds = || synthetic("duckdb_v2");
    for (name, sql) in [
        ("sums of a whole table", "SELECT sum(random), count(*) FROM {}"),
        ("sums of two halves", "SELECT sum(x), count(*) FROM (SELECT random AS x FROM {} WHERE sorted < 30000000 UNION ALL SELECT random FROM {} WHERE sorted >= 30000000)"),
        ("groups", "SELECT k, sum(x), count(*) FROM (SELECT a AS k, wide AS x FROM {} UNION ALL SELECT skewed, sorted FROM {}) GROUP BY k HAVING count(*) > 60"),
        ("sorted", "SELECT x, y FROM (SELECT random AS x, a AS y FROM {} UNION ALL SELECT wide, repeated FROM {}) ORDER BY x, y LIMIT 10"),
        ("different numbers", "SELECT count(*) FROM (SELECT random FROM {} UNION SELECT skewed FROM {})"),
        ("few different numbers", "SELECT repeated FROM {} UNION SELECT a % 1000 FROM {}"),
        ("intersect", "SELECT count(*) FROM (SELECT random FROM {} INTERSECT SELECT skewed FROM {})"),
        ("intersect with few", "SELECT count(*) FROM (SELECT random FROM {} INTERSECT SELECT wide FROM {} WHERE a < 100)"),
        ("except", "SELECT count(*) FROM (SELECT random FROM {} EXCEPT SELECT skewed FROM {})"),
        ("except few", "SELECT count(*) FROM (SELECT random FROM {} EXCEPT SELECT random FROM {} WHERE a < 100)"),
        ("few of many except", "SELECT count(*) FROM (SELECT random FROM {} WHERE a < 100 EXCEPT SELECT random FROM {})"),
    ] {
        add(name, sql, kinds());
    }
    add("different text", "SELECT count(*) FROM (SELECT repeated_urls FROM {} UNION SELECT hex FROM {})", texts());
    add("text, except", "SELECT count(*) FROM (SELECT urls FROM {} EXCEPT SELECT repeated_urls FROM {})", texts());
}

/// Dates and times, `CASE`, parts of strings, and regular expressions.
fn function_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source: &Source| queries.push(Query { name: format!("functions, {name}"), sql: sql.into(), source: source.clone() });
    let tpch = |table: &str| Source::Files(data().join(format!("tpch/{table}_duckdb.parquet")));
    let revenue = "sum(l_extendedprice * (1 - l_discount))";
    let year = "extract(year FROM l_shipdate)";
    let month = "date_trunc('month', l_shipdate)";
    for (name, sql) in [
        ("year of a date", format!("SELECT {year}, {revenue} FROM {{}} GROUP BY {year}")),
        ("month of a date", format!("SELECT {month}, {revenue} FROM {{}} GROUP BY {month}")),
        ("case, numbers", "SELECT sum(CASE WHEN l_discount > 0.05 THEN l_extendedprice ELSE 0 END), sum(CASE l_linenumber WHEN 1 THEN l_quantity WHEN 2 THEN l_tax END) FROM {}".into()),
        ("case, strings", "SELECT l_linenumber, sum(CASE WHEN l_shipmode IN ('MAIL', 'SHIP') THEN 1 ELSE 0 END), sum(CASE WHEN l_shipinstruct LIKE 'DELIVER%' THEN l_extendedprice ELSE 0 END) FROM {} GROUP BY l_linenumber".into()),
        ("rounded decimals", "SELECT sum(round(l_extendedprice * (1 - l_discount), 1)) FROM {}".into()),
        ("upper", "SELECT count(*) FROM {} WHERE upper(l_comment) LIKE '%FOX%'".into()),
        ("joined text as key", "SELECT l_shipmode || ' ' || l_linenumber, count(*) FROM {} GROUP BY l_shipmode || ' ' || l_linenumber".into()),
        ("numbers to text", "SELECT sum(length(CAST(l_partkey AS VARCHAR))), max(CAST(l_extendedprice AS VARCHAR)) FROM {}".into()),
        ("regex, rare", "SELECT count(*) FROM {} WHERE regexp_matches(l_comment, 'fox(es)? (sleep|nag)')".into()),
        ("regex, common", "SELECT count(*) FROM {} WHERE regexp_matches(l_comment, '[a-z]+ [a-z]+')".into()),
        ("trim", "SELECT sum(length(trim(l_comment))) FROM {}".into()),
        ("trim, several characters", "SELECT sum(length(trim(l_comment, 'aeiou .'))) FROM {}".into()),
        ("replace, a character", "SELECT sum(length(replace(l_comment, ' ', '_'))) FROM {}".into()),
        ("replace, a character by nothing", "SELECT sum(length(replace(l_comment, ' ', ''))) FROM {}".into()),
        ("replace, a common word", "SELECT sum(length(replace(l_comment, 'the', 'one or more'))) FROM {}".into()),
        ("replace, a rare word", "SELECT sum(length(replace(l_comment, 'zebra', 'horse'))) FROM {}".into()),
        ("position", "SELECT sum(position('the' in l_comment)) FROM {}".into()),
        ("left, from a column", "SELECT sum(length(left(l_comment, l_linenumber))) FROM {}".into()),
        ("lpad", "SELECT max(lpad(CAST(l_partkey AS VARCHAR), 10, '0')) FROM {}".into()),
        ("repeat, from a column", "SELECT sum(length(repeat('*', l_linenumber))) FROM {}".into()),
        ("reverse", "SELECT max(reverse(l_comment)) FROM {}".into()),
        ("concat_ws", "SELECT max(concat_ws(', ', l_shipmode, l_shipinstruct, l_returnflag)) FROM {}".into()),
        ("greatest, text", "SELECT max(least(l_shipmode, l_shipinstruct)) FROM {}".into()),
        ("trim, dictionary", "SELECT max(trim(l_shipinstruct, 'DE ')) FROM {}".into()),
        ("replace, dictionary", "SELECT max(replace(l_shipinstruct, 'E', 'xyz')) FROM {}".into()),
        ("position, dictionary", "SELECT sum(position('IN' in l_shipinstruct)) FROM {}".into()),
        ("lpad, dictionary", "SELECT max(lpad(l_shipmode, 10, '-')) FROM {}".into()),
        ("replace, from columns", "SELECT sum(length(replace(l_comment, lower(l_linestatus), l_shipmode))) FROM {}".into()),
        ("position, from a column", "SELECT sum(position(lower(l_linestatus) in l_comment)) FROM {}".into()),
        ("split_part, from a column", "SELECT sum(length(split_part(l_comment, ' ', l_linenumber))) FROM {}".into()),
        ("substring, from columns", "SELECT sum(length(substring(l_comment, l_linenumber, l_linenumber + 2))) FROM {}".into()),
    ] {
        add(name, &sql, &tpch("lineitem"));
    }
    for (name, sql) in [
        ("substring", "SELECT substring(o_comment, 1, 2), count(*) FROM {} GROUP BY substring(o_comment, 1, 2)"),
        ("substring, dictionary", "SELECT count(*) FROM {} WHERE substring(o_clerk, 13, 3) < '100'"),
        ("substring, filter", "SELECT count(*) FROM {} WHERE substring(o_comment, 3, 5) < 'c'"),
        ("regex, bitmap", "SELECT count(*) FROM {} WHERE regexp_matches(o_comment, 'special.*requests')"),
    ] {
        add(name, sql, &tpch("orders"));
    }
    for (name, sql) in [
        ("split_part", "SELECT split_part(message, ' ', 2), count(*) FROM {} GROUP BY split_part(message, ' ', 2)"),
        ("split_part, from the end", "SELECT sum(length(split_part(message, ' ', -2))) FROM {}"),
        ("hour of a time", "SELECT extract(hour FROM time), count(*) FROM {} GROUP BY extract(hour FROM time)"),
        ("truncated times", "SELECT date_trunc('hour', time), count(*) FROM {} GROUP BY date_trunc('hour', time)"),
        ("range of times", "SELECT count(*), min(time), max(time) FROM {} WHERE time >= TIMESTAMP '2024-03-01 12:00:00' AND time < TIMESTAMP '2024-03-01 12:00:00' + INTERVAL '45' DAY"),
        ("regex, words", "SELECT count(*) FROM {} WHERE regexp_matches(message, 'error|timeout|retry')"),
        ("regex, group", "SELECT regexp_replace(message, '^.* user([0-9]+)@.*$', '\\1'), count(*) FROM {} WHERE message LIKE '%@%' GROUP BY regexp_replace(message, '^.* user([0-9]+)@.*$', '\\1')"),
        ("regex, all numbers", "SELECT regexp_replace(message, '[0-9]+', 'N', 'g'), count(*) FROM {} GROUP BY regexp_replace(message, '[0-9]+', 'N', 'g')"),
    ] {
        add(name, sql, &Source::Files(events()));
    }
    for (name, sql) in [
        ("text to whole numbers", "SELECT sum(CAST(whole AS BIGINT)) FROM {}"),
        ("text with a point to whole numbers", "SELECT sum(CAST(price AS BIGINT)) FROM {}"),
        ("text to decimals", "SELECT sum(CAST(price AS DECIMAL(15, 2))) FROM {}"),
        ("text to floats", "SELECT sum(CAST(exact AS DOUBLE)) FROM {}"),
        ("text to dates", "SELECT max(CAST(day AS DATE)) FROM {}"),
        ("text to timestamps", "SELECT max(CAST(time AS TIMESTAMP)) FROM {}"),
        ("text to numbers or null", "SELECT sum(TRY_CAST(mixed AS BIGINT)) FROM {}"),
    ] {
        add(name, sql, &Source::Files(as_text()));
    }
    for (name, sql) in [
        ("rounded floats", "SELECT sum(round(x, 2)), sum(abs(y - x)) FROM {}"),
        ("greatest", "SELECT sum(greatest(x, y)), sum(least(a, b, few)) FROM {}"),
        ("sqrt", "SELECT sum(sqrt(price)) FROM {}"),
        ("exp", "SELECT sum(exp(x)) FROM {}"),
        ("ln", "SELECT sum(ln(price + 1)) FROM {}"),
        ("log10", "SELECT sum(log10(price + 1)) FROM {}"),
        ("power", "SELECT sum(power(price, 0.3)) FROM {}"),
        ("power, two columns", "SELECT sum(power(price, y)) FROM {}"),
        ("stddev", "SELECT stddev(x), stddev(price) FROM {}"),
        ("stddev of whole numbers", "SELECT stddev(a), var_pop(b) FROM {}"),
        ("stddev, few groups", "SELECT few, stddev(x) FROM {} GROUP BY few"),
        ("stddev, many groups", "SELECT many, stddev(x), stddev(a) FROM {} GROUP BY many HAVING count(*) > 28"),
        ("median", "SELECT median(x) FROM {}"),
        ("median of repeated numbers", "SELECT median(b) FROM {}"),
        ("median, few groups", "SELECT few, median(x) FROM {} GROUP BY few"),
        ("median, many groups", "SELECT many, median(a) FROM {} GROUP BY many HAVING count(*) > 28"),
    ] {
        add(name, sql, &Source::Files(floats("duckdb_v1")));
    }
}

/// Writes a file with an object of about 270 bytes in each row, unless it exists. One in 20 of these has `rare`.
fn objects(extension: &str) -> PathBuf {
    let output = data().join(format!("bench/objects.{extension}"));
    if !output.exists() {
        let word = |n| format!("(['the', 'quick', 'brown', 'fox', 'jumps', 'over', 'lazy', 'dog', 'query', 'engine'])[1 + (hash(i, {n}) % 10)::INTEGER]");
        let user = format!("{{id: hash(i, 1) % 1000000, name: {} || ' ' || {}, geo: {{country: (['DE', 'PL', 'US', 'FR', 'JP'])[1 + (hash(i, 2) % 5)::INTEGER], lat: (hash(i, 3) % 18000)::INTEGER / 100 - 90}}}}", word(4), word(5));
        let lists = format!("tags: [{}, {}], scores: list_transform(range(2 + (hash(i, 6) % 8)::INTEGER), lambda n: hash(i, n) % 100)", word(7), word(8));
        let title = (10..18).map(word).collect::<Vec<_>>().join(" || ' ' || ");
        let fields = format!("type: (['PushEvent', 'IssueEvent', 'ForkEvent'])[1 + (hash(i, 9) % 3)::INTEGER], user: {user}, title: {title}, {lists}, count: hash(i, 18) % 100000, price: (hash(i, 19) % 100000)::INTEGER / 100");
        let object = format!("CASE WHEN hash(i, 20) % 20 = 0 THEN to_json({{{fields}, rare: i, last: hash(i, 21) % 100}}) ELSE to_json({{{fields}, last: hash(i, 21) % 100}}) END");
        let options = if extension == "json" { "FORMAT json" } else { "FORMAT parquet" };
        duckdb(None, &format!("COPY (SELECT i AS id, {object} AS n FROM range(500000) t(i)) TO '{}' ({options});\n", output.display()));
    }
    output
}

/// Getting values out of nested JSON. DataFusion can't do that.
fn json_value_queries(queries: &mut Vec<Query>) {
    for extension in ["json", "parquet"] {
        for (name, sql) in [
            ("first field", "SELECT (n->>'type') AS k, count(*) FROM {} GROUP BY k"),
            ("last field", "SELECT sum(CAST(n->'last' AS INTEGER)) FROM {}"),
            ("four fields", "SELECT (n->>'type') AS k, sum(CAST(n->'count' AS BIGINT)), sum(CAST(n->'price' AS DOUBLE)), max(n->>'title') FROM {} GROUP BY k"),
            ("nested", "SELECT (n->'user'->'geo'->>'country') AS k, count(*) FROM {} GROUP BY k"),
            ("in a list", "SELECT sum(CAST(n->'scores'->1 AS INTEGER)) FROM {}"),
            ("mostly missing", "SELECT count(n->'rare'), max(n->>'rare') FROM {}"),
            ("comparison", "SELECT count(*), max(id) FROM {} WHERE (n->'count') > 90000"),
        ] {
            queries.push(Query { name: format!("json values, {extension}, {name}"), sql: sql.into(), source: Source::Files(objects(extension)) });
        }
    }
}

/// Files with text, where it matters how much of each line a query needs. The JSON file has 9 fields per line, and the 5th one
/// is a long text.
fn line_queries(queries: &mut Vec<Query>) {
    let all_fields = r#"max("reviewerID"), max(asin), max("reviewerName"), max(length("reviewText")), avg(overall), max(summary), sum("unixReviewTime"), max("reviewTime")"#;
    let numbers = "sum(l_orderkey), sum(l_partkey), sum(l_suppkey), sum(l_linenumber), sum(l_quantity), sum(l_extendedprice), sum(l_discount), sum(l_tax)";
    let texts = "max(l_returnflag), max(l_linestatus), max(l_shipdate), max(l_commitdate), max(l_receiptdate), max(l_shipinstruct), max(l_shipmode), max(l_comment)";
    let json = [
        ("count", "SELECT count(*) FROM {}"),
        ("the first field", r#"SELECT max(length("reviewerID")) FROM {}"#),
        ("a field after a long text", "SELECT avg(overall) FROM {}"),
        ("a long text", r#"SELECT max(length("reviewText")) FROM {}"#),
        ("8 of 9 fields", &format!("SELECT {all_fields} FROM {{}}")),
        ("few rows left", r#"SELECT count(*), avg(overall) FROM {} WHERE "reviewerName" = 'James'"#),
        ("group by text", "SELECT asin, count(*) AS n, avg(overall) FROM {} GROUP BY asin ORDER BY n DESC, asin LIMIT 10"),
        ("first rows", r#"SELECT asin, "reviewText" FROM {} LIMIT 10"#),
    ];
    let csv = [
        ("count", "SELECT count(*) FROM {}"),
        ("1st of 16 columns", "SELECT sum(l_orderkey) FROM {}"),
        ("6th of 16 columns", "SELECT sum(l_extendedprice) FROM {}"),
        ("last column", "SELECT max(length(l_comment)) FROM {}"),
        ("all 16 columns", &format!("SELECT {numbers}, {texts} FROM {{}}")),
        ("tpch q6", "SELECT sum(l_extendedprice * l_discount) FROM {} WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1995-01-01' AND l_discount BETWEEN 0.05 AND 0.07 AND l_quantity < 24"),
        ("group by", "SELECT l_returnflag, l_linestatus, sum(l_quantity), count(*) FROM {} GROUP BY l_returnflag, l_linestatus"),
    ];
    for (kind, file, all) in [("json", "reviews/books.json", &json[..]), ("csv", "csv/lineitem.csv", &csv)] {
        let file = data().join(file);
        let query = |(name, sql): &(&str, &str)| Query { name: format!("{kind}, {name}"), sql: sql.to_string(), source: Source::Files(file.clone()) };
        queries.extend(all.iter().filter(|_| file.exists()).map(query));
    }
}

/// Calculations with floats, and dividing whole numbers.
fn float_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source| queries.push(Query { name: format!("floats, {name}"), sql: sql.into(), source });
    let sums = "SELECT sum(x), avg(price), sum(f) FROM {}";
    let half = "SELECT sum(price), count(*) FROM {} WHERE x < 0.5";
    let arithmetic = "SELECT sum(price * (1 - x) * 1.1), avg(f * 2 + 1) FROM {} WHERE a < 500000";
    for (place, source) in [("memory", Source::Memory("floats")), ("duckdb_v1", Source::Files(floats("duckdb_v1"))), ("duckdb_v2", Source::Files(floats("duckdb_v2")))] {
        for (name, sql) in [
            ("sums", sums),
            ("50% pass", half),
            ("1% pass", "SELECT sum(price), count(*) FROM {} WHERE x < 0.01"),
            ("arithmetic", arithmetic),
            ("nulls", "SELECT sum(some_nulls), avg(some_nulls * x), count(some_nulls) FROM {}"),
            ("group, few", "SELECT few, sum(x), avg(price), max(f) FROM {} GROUP BY few"),
            ("group, many", "SELECT many, sum(x), avg(price) FROM {} GROUP BY many HAVING sum(x) > 15"),
        ] {
            add(&format!("{place}, {name}"), sql, source.clone());
        }
    }
    for (name, sql) in [
        ("two conditions", "SELECT count(*) FROM {} WHERE x > 0.25 AND price <= 7500"),
        ("two columns", "SELECT count(*) FROM {} WHERE x < y"),
        ("ratio", "SELECT sum(price / b), avg(a / b) FROM {}"),
        ("remainder", "SELECT sum(price % 7.5), sum(x % 0.1) FROM {}"),
        ("casts", "SELECT sum(CAST(price AS INTEGER)), sum(CAST(a AS DOUBLE)) FROM {}"),
        ("min max", "SELECT min(x), max(x), min(f), max(f) FROM {}"),
        ("divide by constant", "SELECT sum(a // 60), sum(a % 1000), sum(wide % 100) FROM {}"),
        ("divide", "SELECT sum(a // b), sum(a % b), sum(wide % a) FROM {} WHERE a > 0"),
        ("group by quotient", "SELECT a // 1000, count(*), sum(x) FROM {} GROUP BY a // 1000"),
        ("group by float", "SELECT price, count(*) FROM {} GROUP BY price HAVING count(*) > 28"),
        ("rows", "SELECT a / b, price * 1.5 FROM {} WHERE x < 0.1"),
        ("top", "SELECT a, x FROM {} ORDER BY price * x DESC LIMIT 10"),
        ("sort", "SELECT x, a FROM {} ORDER BY x"),
    ] {
        add(&format!("memory, {name}"), sql, Source::Memory("floats"));
    }
}

/// Sorts all rows, or finds the first ones. The results of the former are large, but none of the engines prints
/// them.
fn sorting_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source| queries.push(Query { name: name.into(), sql: sql.into(), source });
    add("sort, one column, memory", "SELECT v FROM {} ORDER BY v", Source::Memory("ints"));
    add("sort, four columns, memory", "SELECT v, a, b, k FROM {} ORDER BY v", Source::Memory("ints"));
    let kinds = || Source::Files(synthetic("duckdb_v2"));
    for (name, sql) in [
        ("random", "SELECT random, a FROM {} ORDER BY random"),
        ("sorted", "SELECT sorted, a FROM {} ORDER BY sorted"),
        ("reversed", "SELECT sorted, a FROM {} ORDER BY sorted DESC"),
        ("few keys", "SELECT repeated, a FROM {} ORDER BY repeated"),
        ("skewed", "SELECT skewed, a FROM {} ORDER BY skewed"),
        ("wide keys", "SELECT wide, a FROM {} ORDER BY wide"),
        ("nulls", "SELECT some_nulls, a FROM {} ORDER BY some_nulls DESC NULLS FIRST"),
        ("three keys", "SELECT repeated, skewed, a FROM {} ORDER BY repeated, skewed DESC, a"),
        ("large rows", "SELECT wide, random, sorted, repeated, skewed, some_nulls, mostly_nulls, a FROM {} ORDER BY random"),
        ("1% pass", "SELECT random, wide FROM {} WHERE a < 10000 ORDER BY random"),
    ] {
        add(&format!("sort, {name}"), sql, kinds());
    }
    for (spread, _) in SPREADS {
        add(&format!("sort, {spread}"), &format!("SELECT {spread}, a FROM {{}} ORDER BY {spread}"), Source::Files(spreads()));
    }
    for writer in ["duckdb", "pyarrow"] {
        let sql = "SELECT l_orderkey, l_partkey, l_suppkey, l_linenumber FROM {} ORDER BY l_partkey, l_orderkey";
        add(&format!("sort, tpch lineitem, {writer}"), sql, Source::Files(data().join(format!("tpch/lineitem_{writer}.parquet"))));
    }

    for (text, _) in TEXTS {
        add(&format!("sort, text, {text}"), &format!("SELECT {text}, n FROM {{}} ORDER BY {text}"), Source::Files(texts()));
    }
    for (name, sql) in [
        ("descending", "SELECT urls, n FROM {} ORDER BY urls DESC"),
        ("two keys", "SELECT few, n FROM {} ORDER BY few, n"),
        ("by a number", "SELECT n, urls FROM {} ORDER BY n"),
    ] {
        add(&format!("sort, text, {name}"), sql, Source::Files(texts()));
    }
    for (name, sql) in [
        ("hex", "SELECT hex, n FROM {} ORDER BY hex LIMIT 10"),
        ("urls", "SELECT urls, n FROM {} ORDER BY urls LIMIT 10"),
        ("urls, 100,000", "SELECT urls, n FROM {} ORDER BY urls LIMIT 100000"),
        ("sorted", "SELECT sorted, hex FROM {} ORDER BY sorted LIMIT 10"),
        ("reversed", "SELECT sorted, hex FROM {} ORDER BY sorted DESC LIMIT 10"),
        ("two keys", "SELECT few, hex FROM {} ORDER BY few, hex LIMIT 10"),
        ("by a number", "SELECT n, urls, hex, sentences FROM {} ORDER BY n LIMIT 10"),
        ("groups", "SELECT repeated_urls, count(*) FROM {} GROUP BY repeated_urls ORDER BY count(*) DESC, repeated_urls LIMIT 10"),
    ] {
        add(&format!("top, text, {name}"), sql, Source::Files(texts()));
    }

    add("top, 10, memory", "SELECT v, a FROM {} ORDER BY v LIMIT 10", Source::Memory("ints"));
    for (name, sql) in [
        ("10", "SELECT random, a FROM {} ORDER BY random LIMIT 10"),
        ("10 of 10,000", "SELECT random, a FROM {} ORDER BY random LIMIT 10 OFFSET 10000"),
        ("1,000,000", "SELECT random, a FROM {} ORDER BY random LIMIT 1000000"),
        ("sorted", "SELECT sorted, a FROM {} ORDER BY sorted LIMIT 10"),
        ("reversed", "SELECT sorted, a FROM {} ORDER BY sorted DESC LIMIT 10"),
        ("few keys", "SELECT repeated, a FROM {} ORDER BY repeated DESC, a LIMIT 10"),
        ("large rows", "SELECT wide, random, sorted, repeated, skewed, some_nulls, mostly_nulls, a FROM {} ORDER BY random LIMIT 10"),
        ("filter", "SELECT random, wide FROM {} WHERE a < 100000 ORDER BY wide DESC LIMIT 100"),
        ("groups", "SELECT random, count(*) FROM {} GROUP BY random ORDER BY count(*) DESC, random LIMIT 10"),
    ] {
        add(&format!("top, {name}"), sql, kinds());
    }
    for (name, sql) in [
        ("UserID", "SELECT \"UserID\", count(*) FROM {} GROUP BY \"UserID\" ORDER BY count(*) DESC LIMIT 10"),
        ("URL", "SELECT \"URL\", count(*) AS n FROM {} GROUP BY \"URL\" ORDER BY n DESC LIMIT 10"),
        ("SearchPhrase", "SELECT \"SearchPhrase\" FROM {} WHERE \"SearchPhrase\" <> '' ORDER BY \"SearchPhrase\" LIMIT 10"),
        ("window", "SELECT \"WindowClientWidth\", \"WindowClientHeight\", count(*) AS n FROM {} GROUP BY \"WindowClientWidth\", \"WindowClientHeight\" ORDER BY n DESC LIMIT 10 OFFSET 10000"),
    ] {
        add(&format!("top, clickbench, {name}"), sql, Source::Files(data().join("hits/*.parquet")));
    }

    for (name, sql) in [
        ("all rows", "SELECT random, a FROM {}"),
        ("some rows", "SELECT random, wide FROM {} WHERE a < 100000"),
        ("limit", "SELECT random, wide FROM {} LIMIT 10"),
        ("limit, filter", "SELECT random, wide FROM {} WHERE a = 5 LIMIT 10"),
    ] {
        add(&format!("rows, {name}"), sql, kinds());
    }
    add("rows, clickbench", "SELECT \"UserID\" FROM {} WHERE \"UserID\" = 435090932899640449", Source::Files(data().join("hits/*.parquet")));
}

fn expression_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source| queries.push(Query { name: format!("expressions, {name}"), sql: sql.into(), source });
    let delta = || Source::Files(data().join("ints_delta.parquet"));
    let arithmetic = "SELECT sum(v * 3 - b), sum(a + b), count(*) FROM {} WHERE a < 500000";
    add("arithmetic, memory", arithmetic, Source::Memory("ints"));
    add("arithmetic, delta", arithmetic, delta());
    let many: Vec<String> = (1..=60).map(|i| format!("sum(a * {i} + b)")).collect();
    for (name, sql) in [
        ("product", "SELECT avg(v * a) FROM {}"),
        // The statistics can't prove that these fit.
        ("checked sum", "SELECT sum(a * 1000 + k * 600) FROM {} WHERE a + k < 2500000"),
        ("checked product", "SELECT sum(a * b) FROM {} WHERE a + b < 90000"),
        ("4 conditions, 0.1% pass", "SELECT count(*), sum(v) FROM {} WHERE a < 10000 AND b BETWEEN 200000 AND 400000 AND k > 1000000 AND v <> 7"),
        ("4 conditions, 1% pass", "SELECT count(*), sum(v) FROM {} WHERE a < 100000 AND b BETWEEN 200000 AND 400000 AND k > 1000000 AND v <> 7"),
        ("4 conditions, 10% pass", "SELECT count(*), sum(v) FROM {} WHERE a < 500000 AND b BETWEEN 200000 AND 600000 AND k > 1000000 AND v <> 7"),
        ("4 conditions, 95% pass", "SELECT count(*), sum(v) FROM {} WHERE a < 980000 AND b BETWEEN 10000 AND 990000 AND k > 10000 AND v <> 7"),
        ("or", "SELECT count(*), sum(v) FROM {} WHERE a < 100000 OR b > 800000 OR k IN (5, 70, 900, 11000)"),
        ("min max avg", "SELECT min(v), max(v), avg(v), min(b), max(b), avg(b) FROM {} WHERE a < 500000"),
        ("60 sums", &format!("SELECT {} FROM {{}}", many.join(", "))),
        ("60 sums, 50% pass", &format!("SELECT {} FROM {{}} WHERE a < 500000", many.join(", "))),
        ("group, min max avg", "SELECT k, min(v), max(v), avg(v) FROM {} GROUP BY k HAVING min(v) > 9900000"),
        ("group, sum of product", "SELECT k, sum(v * a), count(*) FROM {} GROUP BY k HAVING count(*) > 30"),
        ("rows", "SELECT a + b, v * 3 FROM {} WHERE a < 500000 AND b > 500000"),
        ("sort", "SELECT k, v FROM {} ORDER BY v - k * 3"),
        ("top", "SELECT a, b FROM {} WHERE a < 500000 ORDER BY v * 2 - b DESC LIMIT 10"),
        ("group, top average", "SELECT k, avg(v) FROM {} GROUP BY k ORDER BY avg(v) DESC LIMIT 10"),
        ("group, dependent keys", "SELECT k, k - 1, k * 2, count(*) FROM {} GROUP BY k, k - 1, k * 2 HAVING count(*) > 30"),
    ] {
        add(name, sql, Source::Memory("ints"));
    }
    add("min max avg, nulls", "SELECT min(some_nulls), max(mostly_nulls), avg(some_nulls), count(mostly_nulls) FROM {}", Source::Files(synthetic("duckdb_v2")));
    add("min max avg, wide", "SELECT min(wide), max(wide), avg(wide) FROM {}", Source::Files(synthetic("duckdb_v1")));
    let q6 = "SELECT sum(l_extendedprice * l_discount) FROM {} WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1994-01-01' + INTERVAL '1' YEAR AND l_discount BETWEEN 0.06 - 0.01 AND 0.06 + 0.01 AND l_quantity < 24";
    add("tpch q6, memory", q6, Source::Memory("lineitem"));
    for writer in ["duckdb", "pyarrow"] {
        add(&format!("tpch q6, {writer}"), q6, Source::Files(data().join(format!("tpch/lineitem_{writer}.parquet"))));
    }
    let discounted = "l_extendedprice * (1 - l_discount)";
    let charges = format!("sum(l_quantity), sum(l_extendedprice), sum({discounted}), sum({discounted} * (1 + l_tax)), avg(l_quantity), avg(l_discount), count(*)");
    for (name, sql) in [
        ("tpch, sums of q1", &format!("SELECT {charges} FROM {{}} WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL '90' DAY")),
        ("tpch, group, sums of q1", &format!("SELECT l_linenumber, {charges} FROM {{}} WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL '90' DAY GROUP BY l_linenumber")),
    ] {
        add(name, sql, Source::Memory("lineitem"));
    }
    let widths: Vec<String> = (0..90).map(|i| format!("sum(\"ResolutionWidth\" + {i})")).collect();
    for (name, sql) in [
        ("sums of ResolutionWidth", format!("SELECT {} FROM {{}}", widths.join(", "))),
        ("avg UserID", "SELECT avg(\"UserID\") FROM {}".into()),
        ("ClientIP - 1", "SELECT \"ClientIP\", \"ClientIP\" - 1, \"ClientIP\" - 2, \"ClientIP\" - 3, count(*) FROM {} GROUP BY \"ClientIP\", \"ClientIP\" - 1, \"ClientIP\" - 2, \"ClientIP\" - 3 HAVING count(*) > 5000".into()),
        ("one counter", "SELECT \"WindowClientWidth\", \"WindowClientHeight\", count(*) FROM {} WHERE \"CounterID\" = 62 AND \"EventDate\" >= 15887 AND \"EventDate\" <= 15917 AND \"IsRefresh\" = 0 AND \"DontCountHits\" = 0 AND \"URLHash\" = 2868770270353813622 GROUP BY \"WindowClientWidth\", \"WindowClientHeight\"".into()),
    ] {
        add(&format!("clickbench, {name}"), &sql, Source::Files(data().join("hits/*.parquet")));
    }
}

/// The queries of ClickBench, with their numbers from there. Dates stay the numbers that are in the files.
fn clickbench_queries(queries: &mut Vec<Query>) {
    let widths: Vec<String> = (0..90).map(|i| format!("sum(\"ResolutionWidth\" + {i})")).collect();
    let mut all = vec![
        (1, "SELECT count(*) FROM {}"),
        (2, "SELECT count(*) FROM {} WHERE \"AdvEngineID\" <> 0"),
        (3, "SELECT sum(\"AdvEngineID\"), count(*), avg(\"ResolutionWidth\") FROM {}"),
        (4, "SELECT avg(\"UserID\") FROM {}"),
        (5, "SELECT count(DISTINCT \"UserID\") FROM {}"),
        (6, "SELECT count(DISTINCT \"SearchPhrase\") FROM {}"),
        (7, "SELECT min(\"EventDate\"), max(\"EventDate\") FROM {}"),
        (8, "SELECT \"AdvEngineID\", count(*) FROM {} WHERE \"AdvEngineID\" <> 0 GROUP BY \"AdvEngineID\" ORDER BY count(*) DESC"),
        (9, "SELECT \"RegionID\", count(DISTINCT \"UserID\") AS u FROM {} GROUP BY \"RegionID\" ORDER BY u DESC LIMIT 10"),
        (10, "SELECT \"RegionID\", sum(\"AdvEngineID\"), count(*) AS c, avg(\"ResolutionWidth\"), count(DISTINCT \"UserID\") FROM {} GROUP BY \"RegionID\" ORDER BY c DESC LIMIT 10"),
        (11, "SELECT \"MobilePhoneModel\", count(DISTINCT \"UserID\") AS u FROM {} WHERE \"MobilePhoneModel\" <> '' GROUP BY \"MobilePhoneModel\" ORDER BY u DESC LIMIT 10"),
        (12, "SELECT \"MobilePhone\", \"MobilePhoneModel\", count(DISTINCT \"UserID\") AS u FROM {} WHERE \"MobilePhoneModel\" <> '' GROUP BY \"MobilePhone\", \"MobilePhoneModel\" ORDER BY u DESC LIMIT 10"),
        (13, "SELECT \"SearchPhrase\", count(*) FROM {} WHERE \"SearchPhrase\" <> '' GROUP BY \"SearchPhrase\" ORDER BY count(*) DESC LIMIT 10"),
        (14, "SELECT \"SearchPhrase\", count(DISTINCT \"UserID\") AS u FROM {} WHERE \"SearchPhrase\" <> '' GROUP BY \"SearchPhrase\" ORDER BY u DESC LIMIT 10"),
        (15, "SELECT \"SearchEngineID\", \"SearchPhrase\", count(*) FROM {} WHERE \"SearchPhrase\" <> '' GROUP BY \"SearchEngineID\", \"SearchPhrase\" ORDER BY count(*) DESC LIMIT 10"),
        (16, "SELECT \"UserID\", count(*) FROM {} GROUP BY \"UserID\" ORDER BY count(*) DESC LIMIT 10"),
        (17, "SELECT \"UserID\", \"SearchPhrase\", count(*) FROM {} GROUP BY \"UserID\", \"SearchPhrase\" ORDER BY count(*) DESC LIMIT 10"),
        (18, "SELECT \"UserID\", \"SearchPhrase\", count(*) FROM {} GROUP BY \"UserID\", \"SearchPhrase\" LIMIT 10"),
        (19, "SELECT \"UserID\", extract(minute FROM make_timestamp(\"EventTime\" * 1000000)), \"SearchPhrase\", count(*) FROM {} GROUP BY \"UserID\", extract(minute FROM make_timestamp(\"EventTime\" * 1000000)), \"SearchPhrase\" ORDER BY count(*) DESC LIMIT 10"),
        (20, "SELECT \"UserID\" FROM {} WHERE \"UserID\" = 435090932899640449"),
        (21, "SELECT count(*) FROM {} WHERE \"URL\" LIKE '%google%'"),
        (22, "SELECT \"SearchPhrase\", min(\"URL\"), count(*) FROM {} WHERE \"URL\" LIKE '%google%' AND \"SearchPhrase\" <> '' GROUP BY \"SearchPhrase\" ORDER BY count(*) DESC LIMIT 10"),
        (23, "SELECT \"SearchPhrase\", min(\"URL\"), min(\"Title\"), count(*) AS c, count(DISTINCT \"UserID\") FROM {} WHERE \"Title\" LIKE '%Google%' AND \"URL\" NOT LIKE '%.google.%' AND \"SearchPhrase\" <> '' GROUP BY \"SearchPhrase\" ORDER BY c DESC LIMIT 10"),
        (24, "SELECT * FROM {} WHERE \"URL\" LIKE '%google%' ORDER BY \"EventTime\" LIMIT 10"),
        (25, "SELECT \"SearchPhrase\" FROM {} WHERE \"SearchPhrase\" <> '' ORDER BY \"EventTime\" LIMIT 10"),
        (26, "SELECT \"SearchPhrase\" FROM {} WHERE \"SearchPhrase\" <> '' ORDER BY \"SearchPhrase\" LIMIT 10"),
        (27, "SELECT \"SearchPhrase\" FROM {} WHERE \"SearchPhrase\" <> '' ORDER BY \"EventTime\", \"SearchPhrase\" LIMIT 10"),
        (28, "SELECT \"CounterID\", avg(length(\"URL\")), count(*) FROM {} WHERE \"URL\" <> '' GROUP BY \"CounterID\" HAVING count(*) > 100000 ORDER BY avg(length(\"URL\")) DESC LIMIT 25"),
        (29, "SELECT regexp_replace(\"Referer\", '^https?://(?:www\\.)?([^/]+)/.*$', '\\1'), avg(length(\"Referer\")), count(*), min(\"Referer\") FROM {} WHERE \"Referer\" <> '' GROUP BY regexp_replace(\"Referer\", '^https?://(?:www\\.)?([^/]+)/.*$', '\\1') HAVING count(*) > 100000 ORDER BY avg(length(\"Referer\")) DESC LIMIT 25"),
        (31, "SELECT \"SearchEngineID\", \"ClientIP\", count(*), sum(\"IsRefresh\"), avg(\"ResolutionWidth\") FROM {} WHERE \"SearchPhrase\" <> '' GROUP BY \"SearchEngineID\", \"ClientIP\" ORDER BY count(*) DESC LIMIT 10"),
        (32, "SELECT \"WatchID\", \"ClientIP\", count(*), sum(\"IsRefresh\"), avg(\"ResolutionWidth\") FROM {} WHERE \"SearchPhrase\" <> '' GROUP BY \"WatchID\", \"ClientIP\" ORDER BY count(*) DESC LIMIT 10"),
        (33, "SELECT \"WatchID\", \"ClientIP\", count(*), sum(\"IsRefresh\"), avg(\"ResolutionWidth\") FROM {} GROUP BY \"WatchID\", \"ClientIP\" ORDER BY count(*) DESC LIMIT 10"),
        (34, "SELECT \"URL\", count(*) FROM {} GROUP BY \"URL\" ORDER BY count(*) DESC LIMIT 10"),
        (35, "SELECT 1, \"URL\", count(*) FROM {} GROUP BY 1, \"URL\" ORDER BY count(*) DESC LIMIT 10"),
        (36, "SELECT \"ClientIP\", \"ClientIP\" - 1, \"ClientIP\" - 2, \"ClientIP\" - 3, count(*) FROM {} GROUP BY \"ClientIP\", \"ClientIP\" - 1, \"ClientIP\" - 2, \"ClientIP\" - 3 ORDER BY count(*) DESC LIMIT 10"),
        (37, "SELECT \"URL\", count(*) FROM {} WHERE \"CounterID\" = 62 AND \"EventDate\" >= 15887 AND \"EventDate\" <= 15917 AND \"IsRefresh\" = 0 AND \"DontCountHits\" = 0 AND \"URL\" <> '' GROUP BY \"URL\" ORDER BY count(*) DESC LIMIT 10"),
        (38, "SELECT \"Title\", count(*) FROM {} WHERE \"CounterID\" = 62 AND \"EventDate\" >= 15887 AND \"EventDate\" <= 15917 AND \"IsRefresh\" = 0 AND \"DontCountHits\" = 0 AND \"Title\" <> '' GROUP BY \"Title\" ORDER BY count(*) DESC LIMIT 10"),
        (39, "SELECT \"URL\", count(*) FROM {} WHERE \"CounterID\" = 62 AND \"EventDate\" >= 15887 AND \"EventDate\" <= 15917 AND \"IsRefresh\" = 0 AND \"IsLink\" <> 0 AND \"IsDownload\" = 0 GROUP BY \"URL\" ORDER BY count(*) DESC LIMIT 10 OFFSET 1000"),
        (40, "SELECT \"TraficSourceID\", \"SearchEngineID\", \"AdvEngineID\", CASE WHEN \"SearchEngineID\" = 0 AND \"AdvEngineID\" = 0 THEN \"Referer\" ELSE '' END, \"URL\", count(*) FROM {} WHERE \"CounterID\" = 62 AND \"EventDate\" >= 15887 AND \"EventDate\" <= 15917 AND \"IsRefresh\" = 0 GROUP BY \"TraficSourceID\", \"SearchEngineID\", \"AdvEngineID\", CASE WHEN \"SearchEngineID\" = 0 AND \"AdvEngineID\" = 0 THEN \"Referer\" ELSE '' END, \"URL\" ORDER BY count(*) DESC LIMIT 10 OFFSET 1000"),
        (41, "SELECT \"URLHash\", \"EventDate\", count(*) FROM {} WHERE \"CounterID\" = 62 AND \"EventDate\" >= 15887 AND \"EventDate\" <= 15917 AND \"IsRefresh\" = 0 AND \"TraficSourceID\" IN (-1, 6) AND \"RefererHash\" = 3594120000172545465 GROUP BY \"URLHash\", \"EventDate\" ORDER BY count(*) DESC LIMIT 10 OFFSET 100"),
        (42, "SELECT \"WindowClientWidth\", \"WindowClientHeight\", count(*) FROM {} WHERE \"CounterID\" = 62 AND \"EventDate\" >= 15887 AND \"EventDate\" <= 15917 AND \"IsRefresh\" = 0 AND \"DontCountHits\" = 0 AND \"URLHash\" = 2868770270353813622 GROUP BY \"WindowClientWidth\", \"WindowClientHeight\" ORDER BY count(*) DESC LIMIT 10 OFFSET 10000"),
        (43, "SELECT date_trunc('minute', make_timestamp(\"EventTime\" * 1000000)), count(*) FROM {} WHERE \"CounterID\" = 62 AND \"EventDate\" >= 15900 AND \"EventDate\" <= 15901 AND \"IsRefresh\" = 0 AND \"DontCountHits\" = 0 GROUP BY date_trunc('minute', make_timestamp(\"EventTime\" * 1000000)) ORDER BY date_trunc('minute', make_timestamp(\"EventTime\" * 1000000)) LIMIT 10 OFFSET 1000"),
    ];
    let widths = format!("SELECT {} FROM {{}}", widths.join(", "));
    all.push((30, &widths));
    all.sort_by_key(|(number, _)| *number);
    let hits = Source::Files(data().join("hits/*.parquet"));
    queries.extend(all.into_iter().map(|(number, sql)| Query { name: format!("clickbench, q{number:02}"), sql: sql.into(), source: hits.clone() }));
    let discounted = "l_extendedprice * (1 - l_discount)";
    let sums = format!("sum(l_quantity), sum(l_extendedprice), sum({discounted}), sum({discounted} * (1 + l_tax)), avg(l_quantity), avg(l_extendedprice), avg(l_discount), count(*)");
    let q1 = format!(
        "SELECT l_returnflag, l_linestatus, {sums} FROM {{}} WHERE l_shipdate <= DATE '1998-12-01' - INTERVAL '90' DAY \
         GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus"
    );
    let file = |writer: &str| Source::Files(data().join(format!("tpch/lineitem_{writer}.parquet")));
    queries.extend(["duckdb", "pyarrow"].map(|writer| Query { name: format!("tpch q1, {writer}"), sql: q1.clone(), source: file(writer) }));
}

/// `HAVING` only leaves a few groups, so that this doesn't measure how fast they are printed.
fn grouping_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source| queries.push(Query { name: format!("group, {name}"), sql: sql.into(), source });
    for (name, key) in [("few", "low"), ("many", "high"), ("one hot", "hot"), ("distinct", "uniq")] {
        let sql = format!("SELECT {key}, sum(v), count(*) FROM {{}} GROUP BY {key} HAVING sum(v) < 100");
        add(&format!("{name}, memory"), &sql, Source::Memory("keys"));
        add(&format!("{name}, plain"), &sql, Source::Files(data().join("keys.parquet")));
    }
    let many = "SELECT k, sum(v), count(*) FROM {} GROUP BY k HAVING sum(v) < 100";
    add("many, delta", many, Source::Files(data().join("ints_delta.parquet")));
    let filtered = "SELECT k, sum(v), count(*) FROM {} WHERE a < 100000 GROUP BY k HAVING sum(v) < 100";
    add("many, delta, 10% pass", filtered, Source::Files(data().join("ints_delta.parquet")));
    for (name, sql) in [
        ("nulls in keys and values", "SELECT some_nulls, sum(mostly_nulls), count(*) FROM {} GROUP BY some_nulls HAVING count(*) > 12"),
        ("sums that need 128 bits", "SELECT skewed, sum(wide), count(*) FROM {} GROUP BY skewed HAVING count(*) > 150"),
        ("two keys", "SELECT repeated, skewed, count(*) FROM {} GROUP BY repeated, skewed HAVING count(*) > 100"),
        ("sorted", "SELECT sorted, count(*) FROM {} GROUP BY sorted HAVING count(*) > 1"),
    ] {
        add(name, sql, Source::Files(synthetic("duckdb_v2")));
    }
    for writer in ["duckdb", "pyarrow"] {
        let file = || Source::Files(data().join(format!("tpch/lineitem_{writer}.parquet")));
        let sql = "SELECT l_orderkey, sum(l_linenumber), count(*) FROM {} GROUP BY l_orderkey HAVING sum(l_suppkey) > 60000";
        add(&format!("l_orderkey, {writer}"), sql, file());
        let sql = "SELECT l_suppkey, l_linenumber, count(*) FROM {} GROUP BY l_suppkey, l_linenumber HAVING count(*) > 190";
        add(&format!("two keys, {writer}"), sql, file());
    }
    for (name, sql) in [
        ("RegionID", "SELECT \"RegionID\", sum(\"AdvEngineID\"), count(*), sum(\"ResolutionWidth\") FROM {} GROUP BY \"RegionID\" HAVING count(*) > 100000"),
        ("UserID", "SELECT \"UserID\", count(*) FROM {} GROUP BY \"UserID\" HAVING count(*) > 5000"),
        ("WatchID, ClientIP", "SELECT \"WatchID\", \"ClientIP\", count(*), sum(\"IsRefresh\") FROM {} GROUP BY \"WatchID\", \"ClientIP\" HAVING count(*) > 1"),
    ] {
        add(&format!("clickbench, {name}"), sql, Source::Files(data().join("hits/*.parquet")));
    }
}

/// Distinct values, in total and for each key, and distinct rows. Only few groups are left at the end, as in the other
/// queries with groups.
fn distinct_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source| queries.push(Query { name: format!("distinct, {name}"), sql: sql.into(), source });
    for (name, sql) in [
        ("total, few values", "SELECT count(DISTINCT skewed) FROM {}"),
        ("total, many values", "SELECT count(DISTINCT random) FROM {}"),
        ("total, all different", "SELECT count(DISTINCT wide) FROM {}"),
        ("total, nulls", "SELECT count(DISTINCT some_nulls), count(*) FROM {}"),
        ("few keys, few values", "SELECT repeated, count(DISTINCT a % 1000) AS n FROM {} GROUP BY repeated ORDER BY n DESC, repeated LIMIT 10"),
        ("few keys, many values", "SELECT repeated, count(DISTINCT a) AS n FROM {} GROUP BY repeated ORDER BY n DESC, repeated LIMIT 10"),
        ("many keys, few values", "SELECT a, count(DISTINCT repeated % 10) AS n FROM {} GROUP BY a ORDER BY n DESC, a LIMIT 10"),
        ("many keys, many values", "SELECT a, count(DISTINCT skewed) AS n FROM {} GROUP BY a ORDER BY n DESC, a LIMIT 10"),
        ("all pairs different", "SELECT a, count(DISTINCT wide) AS n FROM {} GROUP BY a ORDER BY n DESC, a LIMIT 10"),
        ("one large key", "SELECT CASE WHEN a < 980000 THEN 0 ELSE a END AS k, count(DISTINCT random) AS n FROM {} GROUP BY k ORDER BY n DESC, k LIMIT 10"),
        ("one frequent value", "SELECT repeated, count(DISTINCT CASE WHEN a < 980000 THEN 0 ELSE random END) AS n FROM {} GROUP BY repeated ORDER BY n DESC, repeated LIMIT 10"),
        ("with other aggregates", "SELECT repeated, count(DISTINCT a) AS n, sum(wide), avg(sorted), count(*) FROM {} GROUP BY repeated ORDER BY n DESC, repeated LIMIT 10"),
        ("two counts", "SELECT repeated, count(DISTINCT a) AS n, count(DISTINCT skewed) FROM {} GROUP BY repeated ORDER BY n DESC, repeated LIMIT 10"),
        ("sums", "SELECT repeated, sum(DISTINCT a) AS n, avg(DISTINCT skewed) FROM {} GROUP BY repeated ORDER BY n DESC, repeated LIMIT 10"),
        ("rows, few", "SELECT DISTINCT repeated, a % 100 FROM {}"),
        ("rows, many", "SELECT DISTINCT skewed, repeated FROM {} ORDER BY repeated, skewed LIMIT 10"),
        ("rows, groups", "SELECT DISTINCT count(*), min(repeated) FROM {} GROUP BY a"),
    ] {
        add(name, sql, Source::Files(synthetic("duckdb_v2")));
    }
    for (name, sql) in [
        ("text, total", "SELECT count(DISTINCT urls) FROM {}"),
        ("text, few keys", "SELECT few, count(DISTINCT repeated_urls) AS n FROM {} GROUP BY few ORDER BY n DESC, few LIMIT 10"),
        ("text, many keys", "SELECT repeated_urls, count(DISTINCT few) AS n FROM {} GROUP BY repeated_urls ORDER BY n DESC, repeated_urls LIMIT 10"),
        ("text, all pairs different", "SELECT repeated_urls, count(DISTINCT hex) AS n FROM {} GROUP BY repeated_urls ORDER BY n DESC, repeated_urls LIMIT 10"),
        ("text, rows", "SELECT DISTINCT repeated_urls, few FROM {} ORDER BY repeated_urls, few LIMIT 10"),
    ] {
        add(name, sql, Source::Files(texts()));
    }
}

/// `string_agg`. The ones with different texts are next to distinct counts of the same columns above.
fn text_of_groups_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, key: &str, call: &str, source| {
        let sql = if key.is_empty() { format!("SELECT length({call}) FROM {{}}") } else { format!("SELECT max(length(t)), count(*) FROM (SELECT {key}, {call} AS t FROM {{}} GROUP BY {key}) AS g") };
        queries.push(Query { name: format!("string_agg, {name}"), sql, source });
    };
    for (name, key, call) in [
        ("total", "", "string_agg(few, ', ')"),
        ("few large groups", "few", "string_agg(repeated_urls, ', ')"),
        ("many groups", "repeated_urls", "string_agg(few, ', ')"),
        ("small groups", "n // 100", "string_agg(few, ', ')"),
        ("numbers", "repeated_urls", "string_agg(CAST(n AS VARCHAR), ',')"),
        ("sorted, few large groups", "few", "string_agg(repeated_urls, ', ' ORDER BY n)"),
        ("sorted, many groups", "repeated_urls", "string_agg(few, ', ' ORDER BY few DESC, n)"),
        ("distinct, few keys", "few", "string_agg(DISTINCT repeated_urls, ', ')"),
        ("distinct, many keys", "repeated_urls", "string_agg(DISTINCT few, ', ')"),
        ("distinct, all pairs different", "repeated_urls", "string_agg(DISTINCT hex, ', ')"),
    ] {
        add(name, key, call, Source::Files(texts()));
    }
    let lineitem = Source::Files(data().join("tpch/lineitem_duckdb.parquet"));
    add("orders", "l_orderkey", "string_agg(l_shipmode, ', ')", lineitem.clone());
    add("distinct, orders", "l_orderkey", "string_agg(DISTINCT l_shipmode, ', ')", lineitem);
}

/// `array_agg`, and `unnest` of what it makes.
fn list_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: String, source| queries.push(Query { name: format!("lists, {name}"), sql, source });
    let lineitem = || Source::Files(data().join("tpch/lineitem_duckdb.parquet"));
    let integers = || Source::Files(synthetic("duckdb_v1"));
    for (name, key, call, source) in [
        ("array_agg, few large groups", "repeated", "array_agg(random)", integers()),
        ("array_agg, many groups", "a", "array_agg(random)", integers()),
        ("array_agg, nulls", "a % 1000", "array_agg(some_nulls)", integers()),
        ("array_agg, orders", "l_orderkey", "array_agg(l_partkey)", lineitem()),
        ("array_agg, texts", "l_orderkey", "array_agg(l_shipmode)", lineitem()),
        ("array_agg, long texts", "few", "array_agg(repeated_urls)", Source::Files(texts())),
        ("array_agg, sorted", "l_orderkey", "array_agg(l_partkey ORDER BY l_shipdate)", lineitem()),
        ("array_agg, sorted, few large groups", "repeated", "array_agg(a ORDER BY random)", integers()),
        ("array_agg, distinct", "l_suppkey", "array_agg(DISTINCT l_shipmode)", lineitem()),
        ("array_agg, distinct numbers", "repeated", "array_agg(DISTINCT a)", integers()),
    ] {
        add(name, format!("SELECT max(cardinality(l)), count(*) FROM (SELECT {key} AS k, {call} AS l FROM {{}} GROUP BY {key}) AS g"), source);
    }
    add("array_agg, a single list", "SELECT cardinality(array_agg(random)) FROM {}".into(), integers());
    for (name, key, value, source) in [
        ("unnest, small lists", "l_orderkey", "l_partkey", lineitem()),
        ("unnest, large lists", "repeated", "random", integers()),
        ("unnest, texts", "l_orderkey", "l_shipmode", lineitem()),
    ] {
        add(name, format!("SELECT count(k), max(v) FROM (SELECT k, unnest(l) AS v FROM (SELECT {key} AS k, array_agg({value}) AS l FROM {{}} GROUP BY {key}) AS g) AS u"), source);
    }
}

/// Lists in Parquet files.
fn list_file_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: String, version| queries.push(Query { name: format!("lists in files, {name}"), sql, source: Source::Files(lists(version)) });
    for (column, _) in LISTS {
        add(&format!("unnest, {column}"), format!("SELECT count(v), max(v) FROM (SELECT unnest({column}) AS v FROM {{}}) AS u"), "v1");
    }
    for column in ["small", "large", "vectors", "some_nulls", "tags", "urls"] {
        add(&format!("one value, {column}"), format!("SELECT max({column}[2]), count(*) FROM {{}}"), "v1");
    }
    for (name, sql) in [
        ("length", "SELECT sum(cardinality(large)), max(cardinality(small)) FROM {}"),
        ("any, small", "SELECT count(*) FROM {} WHERE array_has(small, 77)"),
        ("any, large", "SELECT count(*) FROM {} WHERE array_has(large, 77)"),
        ("any, texts", "SELECT count(*) FROM {} WHERE array_has(tags, 'category 77')"),
        ("few rows", "SELECT max(large[3]), max(urls[1]), count(*) FROM {} WHERE id % 1000 = 7"),
        ("group by values", "SELECT v, count(*) AS n FROM (SELECT unnest(tags) AS v FROM {}) AS u GROUP BY v ORDER BY n DESC, v LIMIT 10"),
        ("group by lists", "SELECT count(*), max(n) FROM (SELECT mostly_empty, count(*) AS n FROM {} GROUP BY mostly_empty) AS g"),
    ] {
        add(name, sql.into(), "v1");
        add(&format!("{name}, v2"), sql.into(), "v2");
    }
}

/// Several groupings of the same rows. In some of them, the largest one has much fewer groups than there are rows, and in others hardly fewer.
fn rollup_queries(queries: &mut Vec<Query>) {
    let mut add = |name: &str, sql: &str, source| queries.push(Query { name: format!("rollup, {name}"), sql: sql.into(), source });
    for (name, sql) in [
        // Only by all keys, to compare with.
        ("few groups, a single level", "SELECT repeated, a % 10 AS k, sum(random) AS n, count(*) FROM {} GROUP BY repeated, k ORDER BY n DESC LIMIT 10"),
        ("many groups, a single level", "SELECT a % 1000 AS k, a, sum(random) AS n, count(*) FROM {} GROUP BY k, a ORDER BY n DESC LIMIT 10"),
        ("nearly all different, a single level", "SELECT repeated, skewed, a, sum(random) AS n FROM {} GROUP BY repeated, skewed, a ORDER BY n DESC LIMIT 10"),
        ("few groups", "SELECT repeated, a % 10 AS k, sum(random) AS n, count(*) FROM {} GROUP BY ROLLUP (repeated, k) ORDER BY n DESC LIMIT 10"),
        ("many groups", "SELECT a % 1000 AS k, a, sum(random) AS n, count(*) FROM {} GROUP BY ROLLUP (k, a) ORDER BY n DESC LIMIT 10"),
        ("one large group", "SELECT skewed, a % 10 AS k, sum(random) AS n, count(*) FROM {} GROUP BY ROLLUP (skewed, k) ORDER BY n DESC LIMIT 10"),
        ("nearly all different", "SELECT repeated, skewed, a, sum(random) AS n FROM {} GROUP BY ROLLUP (repeated, skewed, a) ORDER BY n DESC LIMIT 10"),
        ("nearly all different, eight keys", "SELECT repeated, a % 7 AS b, a % 11 AS c, skewed, a % 13 AS d, a % 17 AS e, a % 19 AS f, a, sum(random) AS n FROM {} GROUP BY ROLLUP (repeated, b, c, skewed, d, e, f, a) ORDER BY n DESC LIMIT 10"),
        ("nulls", "SELECT some_nulls % 1000 AS b, mostly_nulls % 100 AS c, count(*) AS n, grouping(b) + grouping(c) AS level FROM {} GROUP BY ROLLUP (b, c) ORDER BY n DESC LIMIT 10"),
        ("many aggregates", "SELECT repeated, a % 100 AS k, sum(random) AS n, avg(wide), min(sorted), max(sorted), count(some_nulls), sum(a) FROM {} GROUP BY ROLLUP (repeated, k) ORDER BY n DESC LIMIT 10"),
        ("cube, few groups", "SELECT repeated, a % 10 AS b, skewed % 10 AS c, sum(random) AS n FROM {} GROUP BY CUBE (repeated, b, c) ORDER BY n DESC LIMIT 10"),
        ("cube, many groups", "SELECT repeated, a % 1000 AS b, skewed % 100 AS c, sum(random) AS n FROM {} GROUP BY CUBE (repeated, b, c) ORDER BY n DESC LIMIT 10"),
        ("two separate sets", "SELECT a, skewed, count(*) AS n FROM {} GROUP BY GROUPING SETS ((a), (skewed)) ORDER BY n DESC LIMIT 10"),
        ("two separate sets, few groups", "SELECT repeated, a % 1000 AS k, count(*) AS n FROM {} GROUP BY GROUPING SETS ((repeated), (k)) ORDER BY n DESC LIMIT 10"),
        // Every set needs the different values of its own groups, or all values in their order.
        ("distinct values", "SELECT repeated, a % 10 AS k, count(DISTINCT skewed) AS n, sum(random) AS s FROM {} GROUP BY ROLLUP (repeated, k) ORDER BY n DESC, s LIMIT 10"),
        ("distinct values, nearly all different", "SELECT repeated, a % 10 AS k, count(DISTINCT random) AS n FROM {} GROUP BY ROLLUP (repeated, k) ORDER BY n DESC, repeated, k LIMIT 10"),
        ("distinct values, many groups", "SELECT a % 1000 AS k, a, count(DISTINCT skewed) AS n FROM {} GROUP BY ROLLUP (k, a) ORDER BY n DESC, k, a LIMIT 10"),
        ("medians", "SELECT repeated, a % 10 AS k, median(random) AS n FROM {} GROUP BY ROLLUP (repeated, k) ORDER BY n DESC, repeated, k LIMIT 10"),
    ] {
        add(name, sql, Source::Files(synthetic("duckdb_v2")));
    }
    for (name, sql) in [
        ("text", "SELECT few, repeated_urls, count(*) AS c, sum(n) AS s FROM {} GROUP BY ROLLUP (few, repeated_urls) ORDER BY c DESC, s LIMIT 10"),
        ("text, nearly all different", "SELECT few, repeated_urls, hex, count(*) AS c, sum(n) AS s FROM {} GROUP BY ROLLUP (few, repeated_urls, hex) ORDER BY c DESC, s LIMIT 10"),
    ] {
        add(name, sql, Source::Files(texts()));
    }
}

/// Milliseconds.
#[derive(Clone, Copy)]
struct Times {
    best: f64,
    median: f64,
}

impl Times {
    fn new(times: &[f64]) -> Self {
        let mut times = times.to_vec();
        times.sort_by(f64::total_cmp);
        Times { best: times[0], median: times[times.len() / 2] }
    }
}

impl std::fmt::Display for Times {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{:.1} ({:.1})", self.best, self.median)
    }
}

/// What a program prints, or its error.
fn run(command: &mut Command, input: &str) -> Result<String, String> {
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let output = std::thread::scope(|scope| {
        // It may already print more than fits into the pipe while it's still reading.
        scope.spawn(move || stdin.write_all(input.as_bytes()).unwrap());
        child.wait_with_output().unwrap()
    });
    let (stdout, stderr) = (String::from_utf8(output.stdout).unwrap(), String::from_utf8_lossy(&output.stderr));
    let failed = !output.status.success() || stdout.contains("rror") || stderr.contains("rror");
    if failed { Err(format!("{command:?} failed: {stdout}{stderr}")) } else { Ok(stdout) }
}

fn duckdb(database: Option<&Path>, script: &str) -> String {
    let mut command = Command::new(data().join("../tools/bin/duckdb"));
    command.args(["-no-agent", "-batch"]);
    if let Some(database) = database {
        command.arg("-readonly").arg(database);
    }
    run(&mut command, script).unwrap_or_else(|error| panic!("{error}"))
}

/// The numbers in the lines that start with `prefix`, times 1000.
fn milliseconds(output: &str, prefix: &str) -> Vec<f64> {
    let number = |line: &str| line.strip_prefix(prefix)?.split(' ').next()?.parse::<f64>().ok();
    output.lines().filter_map(number).map(|seconds| seconds * 1000.0).collect()
}

/// Creates the table `lineitem` in DuckDB or DataFusion.
fn create_lineitem() -> String {
    format!("CREATE TABLE lineitem AS SELECT {} FROM '{}/tpch/lineitem_duckdb.parquet';\n", LINEITEM.map(|(name, _, _)| name).join(", "), data().display())
}

/// The database to open, and what to do with it.
fn duckdb_script(query: &Query, runs: usize) -> (Option<PathBuf>, String) {
    let (database, setup) = match &query.source {
        Source::Memory("lineitem") => (None, create_lineitem()),
        Source::Memory("floats") => (None, format!("CREATE TABLE floats AS SELECT * FROM '{}';\n", floats("duckdb_v1").display())),
        Source::Memory(_) => (Some(data().join("ints.db")), String::new()),
        Source::Named(folder) => (None, tables_in(folder).iter().map(|(name, file)| format!("CREATE VIEW {name} AS SELECT * FROM '{}';\n", file.display())).collect()),
        Source::Files(_) | Source::Folder(_) => (None, String::new()),
    };
    let mut sql = query.over_files();
    if query.name.starts_with("json values, ") && sql.contains(".json'") {
        // Otherwise, it makes columns of all fields, which takes up to twice as long.
        sql = sql.replace("FROM '", "FROM read_json('").replace(".json'", ".json', format = 'newline_delimited', columns = {id: 'BIGINT', n: 'JSON'})");
    }
    let mut script = format!("SET enable_progress_bar = false;\nSET binary_as_string = true;\n.mode trash\n{setup}.timer on\n");
    script += &format!("{sql};\n").repeat(runs);
    (database, script)
}

fn run_duckdb(query: &Query, runs: usize) -> Option<Vec<f64>> {
    let (database, script) = duckdb_script(query, runs);
    Some(milliseconds(&duckdb(database.as_deref(), &script), "Run Time (s): real "))
}

/// `None` if it can't run the query.
fn datafusion_script(query: &Query, runs: usize) -> String {
    let setup = match &query.source {
        Source::Memory("lineitem") => create_lineitem(),
        Source::Memory(table) => {
            let file = match *table {
                "ints" => "ints_plain",
                "floats" => "bench/floats_duckdb_v1",
                _ => "keys",
            };
            format!("CREATE TABLE {table} AS SELECT * FROM '{}/{file}.parquet';\n", data().display())
        }
        Source::Named(folder) => tables_in(folder).iter().map(|(name, file)| format!("CREATE EXTERNAL TABLE {name} STORED AS PARQUET LOCATION '{}';\n", file.display())).collect(),
        Source::Files(_) | Source::Folder(_) => String::new(),
    };
    // It has no `//`, but its `/` does the same for whole numbers. Some functions have other names.
    let sql = query.over_files().replace(" // ", " / ").replace("regexp_matches(", "regexp_like(").replace("make_timestamp(", "to_timestamp_micros(");
    // Its `ASOF JOIN` has another syntax. It also keeps rows without a match, which doesn't matter for a sum.
    let sql = sql.replace("ON p.symbol = t.symbol AND t.time >= p.time", "MATCH_CONDITION (t.time >= p.time) ON p.symbol = t.symbol");
    let sql = sql.replace(" SEMI JOIN ", " LEFT SEMI JOIN ").replace(" ANTI JOIN ", " LEFT ANTI JOIN ");
    let queries = format!("{sql};\n").repeat(runs);
    format!("SET datafusion.execution.parquet.binary_as_string = true;\n{setup}{queries}")
}

fn run_datafusion(query: &Query, runs: usize) -> Option<Vec<f64>> {
    // It compares each session with each minute, which takes half a minute.
    if query.name.starts_with("periods, active") {
        return None;
    }
    let mut command = Command::new(data().join("../tools/bin/datafusion-cli"));
    // It leaves its history in the current directory. This format only prints how many rows there are.
    command.args(["--format", "table", "--maxrows", "0"]).current_dir(std::env::temp_dir());
    let mut times = milliseconds(&run(&mut command, &datafusion_script(query, runs)).ok()?, "Elapsed ");
    // After some errors, it goes on with the next query, and only doesn't print a time. The setup prints some as well.
    (times.len() >= runs).then(|| times.split_off(times.len() - runs))
}

/// Measures a query again if something else uses the CPU meanwhile. Also returns how often that was.
fn time_ours(query: &Query, engine: &mut Engine) -> (Times, usize) {
    let sql = query.over_files();
    let mut tables = if let Source::Named(folder) = &query.source { tables_in(folder) } else { vec![] };
    let words: BTreeSet<&str> = sql.split(|c: char| !c.is_alphanumeric() && c != '_').collect();
    tables.retain(|(name, _)| words.contains(&name[..]));
    let mut run = || {
        let start = Instant::now();
        // The others also open the files of a query again each time.
        for (name, file) in &tables {
            let table = engine.open(&[file]).unwrap();
            engine.add(name, table);
        }
        std::hint::black_box(engine.query(&sql).unwrap());
        start.elapsed().as_secs_f64()
    };
    run();
    let warmups = (WARMUP / run()).ceil() as usize;
    let mut best: Option<Times> = None;
    for repeated in 0.. {
        let watch = Watch::start();
        (0..warmups).for_each(|_| _ = run());
        let times = Times::new(&[(); RUNS].map(|()| run() * 1000.0));
        let best = *best.insert(best.filter(|best| best.best < times.best).unwrap_or(times));
        if watch.is_quiet() || repeated == MOST_REPEATED {
            return (best, repeated);
        }
    }
    unreachable!("it returns after a few times")
}

/// How many times as long some of these queries take in DuckDB as when their times were stored, and how many that are.
fn compare_with_stored(stored: &[(&Query, Times)]) -> (f64, usize) {
    // Very short ones are too inexact, because it only prints whole milliseconds.
    let candidates: Vec<_> = stored.iter().filter(|(_, times)| (20.0..300.0).contains(&times.best)).collect();
    let chosen: Vec<_> = candidates.iter().step_by(candidates.len().div_ceil(CHECKED).max(1)).collect();
    let ratio = |(query, before): &&&(&Query, Times)| {
        cool_down();
        measure(before.best, |runs| run_duckdb(query, runs)).expect("it ran before").best / before.best
    };
    let logarithms = chosen.iter().map(ratio).map(f64::ln).sum::<f64>();
    ((logarithms / chosen.len().max(1) as f64).exp(), chosen.len())
}

/// How many kernels a query needs in a new process, and how long it takes to generate them.
fn compiling(query: &Query) -> String {
    if let Source::Memory(_) | Source::Named(_) = &query.source {
        return "-".into();
    }
    let sql = query.over_files();
    let output = Command::new(env!("CARGO_BIN_EXE_asmsql")).args(["--timing", &sql]).output().unwrap();
    let text = String::from_utf8(output.stderr).unwrap();
    // "total 12.3 ms, compile 1.2 ms CPU (3 kernels)"
    let (time, count) = text.split_once("compile ").and_then(|(_, text)| text.split_once(" CPU (")).expect("it prints statistics");
    format!("{} in {time}", count.split(' ').next().unwrap())
}

const MONEY: Type = Type::Decimal { digits: 15, scale: 2 };

/// The columns of `lineitem` that the queries use, and how to get the numbers that we store for them.
const LINEITEM: [(&str, Type, &str); 6] = [
    ("l_linenumber", Type::Int64, "l_linenumber"),
    ("l_quantity", MONEY, "(l_quantity * 100)::BIGINT"),
    ("l_extendedprice", MONEY, "(l_extendedprice * 100)::BIGINT"),
    ("l_discount", MONEY, "(l_discount * 100)::BIGINT"),
    ("l_tax", MONEY, "(l_tax * 100)::BIGINT"),
    ("l_shipdate", Type::Date, "l_shipdate - DATE '1970-01-01'"),
];

fn lineitem() -> MemoryTable {
    let numbers = LINEITEM.map(|(_, _, sql)| sql).join(", ");
    let output = duckdb(None, &format!(".mode csv\n.headers off\nSELECT {numbers} FROM '{}/tpch/lineitem_duckdb.parquet';\n", data().display()));
    let mut columns = LINEITEM.map(|_| vec![]);
    for line in output.lines() {
        columns.iter_mut().zip(line.split(',')).for_each(|(column, cell)| column.push(cell.parse::<i64>().unwrap()));
    }
    let column = |((name, ty, _), values): (&(&str, Type, &str), Vec<i64>)| (name.to_string(), MemoryColumn::typed(*ty, &values));
    MemoryTable::new(LINEITEM.iter().zip(columns).map(column).collect())
}

fn floats_in_memory() -> MemoryTable {
    let output = duckdb(None, &format!(".mode csv\n.headers off\n.nullvalue NULL\nSELECT * FROM '{}';\n", floats("duckdb_v1").display()));
    let mut columns = FLOATS.map(|_| Vec::with_capacity(FLOAT_ROWS));
    for line in output.lines() {
        for ((column, (_, ty, _)), cell) in columns.iter_mut().zip(FLOATS).zip(line.split(',')) {
            column.push((cell != "NULL").then(|| match ty {
                Type::Float32 => cell.parse::<f32>().unwrap().to_bits() as i32 as i64,
                Type::Float64 => cell.parse::<f64>().unwrap().to_bits() as i64,
                _ => cell.parse().unwrap(),
            }));
        }
    }
    let column = |((name, ty, _), values): (&(&str, Type, &str), Vec<Option<i64>>)| {
        let present: Vec<i64> = values.iter().flatten().copied().collect();
        (name.to_string(), if present.len() < values.len() { MemoryColumn::nullable(*ty, &values) } else { MemoryColumn::typed(*ty, &present) })
    };
    MemoryTable::new(FLOATS.iter().zip(columns).map(column).collect())
}

/// The tables `ints` and `keys` as arrays.
fn memory_tables() -> [(&'static str, MemoryTable); 2] {
    let output = duckdb(Some(&data().join("ints.db")), ".mode csv\n.headers off\nSELECT a, b, v, k FROM ints;\n");
    let mut columns = [(); 4].map(|_| Vec::with_capacity(20_000_000));
    for line in output.lines() {
        columns.iter_mut().zip(line.split(',')).for_each(|(column, cell)| column.push(cell.parse::<i64>().unwrap()));
    }
    let [a, b, v, k] = columns;
    let int32 = |name: &str, values: &[i64]| (name.to_string(), MemoryColumn::int32(&values.iter().map(|v| *v as i32).collect::<Vec<_>>()));
    let values = || ("v".to_string(), MemoryColumn::int64(&v));
    // The same as in `scripts/data.sh`.
    let low: Vec<i64> = k.iter().map(|k| k % 1000).collect();
    let hot: Vec<i64> = k.iter().zip(&v).map(|(k, v)| if v % 2 == 0 { 7 } else { *k }).collect();
    let uniq: Vec<i64> = (0..k.len()).map(|i| (i * 48271 % k.len()) as i64).collect();
    [
        ("ints", MemoryTable::new(vec![int32("a", &a), int32("b", &b), values(), int32("k", &k)])),
        ("keys", MemoryTable::new(vec![int32("low", &low), int32("high", &k), int32("hot", &hot), int32("uniq", &uniq), values()])),
    ]
}

/// Drops files from Linux's page cache, and reads them from start to end. If that happens in another way, the cache can consist of
/// more and smaller parts, and mapping these into memory takes longer.
fn read_again(pattern: &Path) {
    // Without `of`, `dd` would also cut off the file that this process prints to.
    let script = format!(r#"for f in {}; do dd if="$f" of=/dev/null iflag=nocache count=0 status=none && cat "$f" > /dev/null; done"#, pattern.display());
    assert!(Command::new("sh").args(["-c", &script]).status().unwrap().success());
}

fn main() {
    use_large_regions();
    allow_many_files();
    let filter = std::env::args().skip(1).find(|a| !a.starts_with("--")).unwrap_or_default();
    let group = std::env::args().find_map(|arg| arg.strip_prefix("--group=").map(String::from));
    let wanted = |name: &str| match &filter[..] {
        "all" => group.as_ref().is_none_or(|group| group_of(name) == group),
        "" => QUICK.contains(&name),
        parts => parts.split('|').any(|part| name.contains(part)),
    };
    let mut queries: Vec<Query> = queries().into_iter().filter(|q| wanted(&q.name)).collect();
    if std::env::args().any(|a| a == "--names") {
        return queries.iter().for_each(|q| println!("{}", q.name));
    }
    let again = std::env::args().any(|arg| arg == "--others");
    if filter == "all" && group.is_none() {
        return run_all(&queries, again);
    }
    // Tables in memory take several GB, and so does DataFusion for some joins. So these queries come last, and their
    // tables are only made then.
    queries.sort_by_key(|q| matches!(q.source, Source::Memory(_)));
    if let (Some(Query { name, sql, source }), None) = (queries.first(), &group) {
        queries.push(Query { name: format!("{name}, again"), sql: sql.clone(), source: source.clone() });
    }
    let mut engine = Engine::new(Options::default()).with_format(lines::CsvFormat::default()).with_format(lines::JsonFormat::default()).with_format(parquet::ParquetFormat::default());
    let named: BTreeSet<PathBuf> = queries.iter().filter_map(|q| if let Source::Named(folder) = &q.source { Some(folder.clone()) } else { None }).collect();
    for (name, file) in named.iter().flat_map(|folder| tables_in(folder)) {
        let table = engine.open(&[&file]).unwrap();
        engine.add(name, table);
    }
    queries.retain(|q| !matches!(q.source, Source::Named(_)) || engine.query(&q.sql).is_ok());
    if group.is_none() {
        print_head();
    }
    let (mut last, mut loaded) = (None, BTreeSet::new());
    let (mut others, mut stored, mut disturbed) = (Others::open(again), vec![], vec![]);
    for query in &queries {
        let files = match &query.source {
            Source::Memory(_) => None,
            Source::Files(path) => Some(path.clone()),
            Source::Folder(folder) | Source::Named(folder) => Some(folder.join("*.parquet")),
        };
        if let Some(files) = files && last.as_ref() != Some(&files) && cfg!(target_os = "linux") {
            read_again(&files);
            last = Some(files);
        }
        if let Source::Memory(table) = query.source && loaded.insert(table) {
            match table {
                "lineitem" => engine.add(table, lineitem()),
                "floats" => engine.add(table, floats_in_memory()),
                _ => {
                    memory_tables().into_iter().for_each(|(name, table)| engine.add(name, table));
                    loaded.extend(["ints", "keys"]);
                }
            }
        }
        cool_down();
        let (ours, times) = time_ours(query, &mut engine);
        disturbed.push(times);
        let mut hot = if is_hot() { vec!["ours"] } else { vec![] };
        give_memory_back();
        cool_down();
        let (duckdb, is_stored) = others.times("duckdb", &query.name, &format!("{:?}", duckdb_script(query, 1)), |runs| run_duckdb(query, runs));
        let duckdb = duckdb.expect("it can run everything");
        if is_stored {
            stored.push((query, duckdb));
        }
        hot.extend(is_hot().then_some("DuckDB"));
        cool_down();
        let (datafusion, _) = others.times("datafusion-cli", &query.name, &datafusion_script(query, 1), |runs| run_datafusion(query, runs));
        hot.extend(is_hot().then_some("DataFusion"));
        if !hot.is_empty() {
            eprintln!("{}: the machine got too hot while measuring {}", query.name, hot.join(", "));
        }
        let best = datafusion.map_or(duckdb.best, |times| times.best.min(duckdb.best));
        let faster = best / ours.best;
        let datafusion = datafusion.map_or("-".into(), |times| times.to_string());
        println!("| {} | {duckdb} | {datafusion} | {ours} | {faster:.1}x | {} |", query.name, compiling(query));
    }
    let (repeated, never_quiet) = (disturbed.iter().filter(|times| **times > 0).count(), disturbed.iter().filter(|times| **times == MOST_REPEATED).count());
    if repeated > 0 {
        eprintln!("{repeated} queries were measured again, because something else was running. For {never_quiet} of them, that never stopped. ({})", queries[0].name);
    }
    if group.is_none() {
        check_stored(&stored);
    }
}

/// The part of a name before the first comma.
fn group_of(name: &str) -> &str {
    name.split(',').next().expect("there's always one part")
}

fn print_head() {
    println!("Best (median) of {RUNS} runs, in ms.\n");
    println!("| Query | DuckDB | DataFusion | Ours | Faster than the best one | Kernels |\n|---|---|---|---|---|---|");
}

/// Runs each group of queries in a process of its own. After hundreds of other queries, some of them take up to 12% longer.
fn run_all(queries: &[Query], again: bool) {
    print_head();
    let mut groups: Vec<&str> = queries.iter().map(|query| group_of(&query.name)).collect();
    groups.sort();
    groups.dedup();
    for group in groups {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["all", &format!("--group={group}")]).args(again.then_some("--others"));
        assert!(command.status().unwrap().success(), "the group {group} failed");
    }
    let mut others = Others::open(false);
    let mut stored = |query| others.times("duckdb", "", &format!("{:?}", duckdb_script(query, 1)), |_| None).0;
    check_stored(&queries.iter().filter_map(|query| Some((query, stored(query)?))).collect::<Vec<_>>());
}

/// Prints whether times that were stored earlier can be compared with new ones.
fn check_stored(stored: &[(&Query, Times)]) {
    let (ratio, count) = compare_with_stored(stored);
    if count > 0 {
        let verdict = if (ratio - 1.0).abs() > 0.03 { "That's too different, so nothing here can be compared" } else { "So the stored times can be used" };
        println!("\nDuckDB takes {ratio:.3} times as long as when its times were stored, over {count} queries. {verdict}.");
    }
}
