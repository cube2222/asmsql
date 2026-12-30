//! Compares the engine with others on files on S3:
//!
//! ```sh
//! export S3_BUCKET=... AWS_REGION=eu-north-1
//! cargo bench -p cli --bench s3             # takes several minutes
//! cargo bench -p cli --bench s3 -- small    # only queries with "small" in their name
//! ```
//!
//! It should run in the same region as the bucket, which has to be readable without credentials.
//! `scripts/s3_data.sh` fills it. The last contender downloads all files first, with s5cmd into memory,
//! and then queries them with our engine.
//!
//! The times are for whole processes, because DuckDB would keep data in memory between queries. All take
//! turns, so that a slow phase of S3 or the network affects them all.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const ROUNDS: usize = 5;

/// Whoever takes longer only runs once.
const SLOW: Duration = Duration::from_secs(5);

const TWO: &str = "SELECT count(*), sum(v) FROM {} WHERE a < 500000";
const CLICKBENCH: &str = "SELECT sum(\"AdvEngineID\"), count(*), sum(\"ResolutionWidth\") FROM {}";

/// Names, files, and queries with `{}` in place of the table.
const QUERIES: [(&str, &str, &str); 11] = [
    ("small, 10,000 of 10 KB", "small/10k-10kb/*.parquet", TWO),
    ("small, 10,000 of 90 KB", "small/10k-100kb/*.parquet", TWO),
    ("small, 1,000 of 900 KB", "small/1k-1mb/*.parquet", TWO),
    ("small, 1,000 of ClickBench", "small/hits-1k/*.parquet", CLICKBENCH),
    ("clickbench, sums", "hits/*.parquet", CLICKBENCH),
    ("clickbench, group", "hits/*.parquet", "SELECT \"UserID\", count(*) FROM {} GROUP BY \"UserID\" HAVING count(*) > 5000"),
    ("large, 4 files, 2 columns", "large/*.parquet", TWO),
    ("large, 4 files, all columns", "large/*.parquet", "SELECT sum(v), sum(b), sum(k), sum(a), count(*) FROM {} WHERE a < 500000"),
    ("large, 1 file", "ints/ints_plain.parquet", TWO),
    ("large, 1 file, pyarrow", "bench/kinds_pyarrow.parquet", "SELECT sum(random), count(*) FROM {} WHERE a < 500000"),
    ("narrow, 1 file", "bench/kinds_duckdb_v1.parquet", "SELECT sum(random), count(*) FROM {} WHERE sorted < 600000"),
];

struct Contender {
    name: &'static str,
    run: fn(&str, &str, &str) -> String,
}

const CONTENDERS: [Contender; 6] = [
    Contender { name: "Ours", run: |bucket, files, sql| ours(&format!("s3://{bucket}/{files}"), sql) },
    Contender { name: "DuckDB", run: |bucket, files, sql| duckdb(bucket, files, sql, "") },
    Contender {
        name: "DuckDB, 256 requests",
        run: |bucket, files, sql| duckdb(bucket, files, sql, "SET async_threads = 256; SET http_client_pool_capacity = 256;"),
    },
    Contender { name: "DataFusion", run: |bucket, files, sql| datafusion(bucket, files, sql, "") },
    Contender {
        name: "DataFusion, 256 requests",
        run: |bucket, files, sql| {
            let settings = [("meta_fetch_concurrency", 256), ("target_partitions", 64)];
            datafusion(bucket, files, sql, &settings.map(|(name, value)| format!("SET datafusion.execution.{name} = {value};\n")).concat())
        },
    },
    Contender { name: "Download first", run: download },
];

fn tools() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/tools/bin").canonicalize().expect("see scripts/linux_setup.sh")
}

fn run(command: &mut Command, input: &str) -> String {
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    let (stdout, stderr) = (String::from_utf8(output.stdout).unwrap(), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success() && !stderr.contains("rror"), "{command:?} failed: {stdout}{stderr}");
    stdout
}

fn ours(files: &str, sql: &str) -> String {
    run(Command::new(env!("CARGO_BIN_EXE_asmsql")).arg(sql.replace("{}", &format!("'{files}'"))), "")
}

fn duckdb(bucket: &str, files: &str, sql: &str, settings: &str) -> String {
    let region = std::env::var("AWS_REGION").expect("AWS_REGION is set");
    let setup = format!("LOAD httpfs; CREATE SECRET (TYPE s3, PROVIDER config, REGION '{region}'); {settings}");
    let sql = sql.replace("{}", &format!("'s3://{bucket}/{files}'"));
    run(Command::new(tools().join("duckdb")).args(["-no-agent", "-csv", "-c", &setup, "-c", &sql]), "")
}

fn datafusion(bucket: &str, files: &str, sql: &str, settings: &str) -> String {
    // It only takes directories or single files.
    let location = format!("s3://{bucket}/{}", files.trim_end_matches("*.parquet"));
    let script = format!("{settings}CREATE EXTERNAL TABLE t STORED AS PARQUET LOCATION '{location}';\n{};\n", sql.replace("{}", "t"));
    let mut command = Command::new(tools().join("datafusion-cli"));
    command.args(["--format", "csv", "--quiet"]).env("AWS_SKIP_SIGNATURE", "true").current_dir(std::env::temp_dir());
    run(&mut command, &script)
}

fn download(bucket: &str, files: &str, sql: &str) -> String {
    let directory = format!("/dev/shm/s3-bench-{}/", std::process::id());
    std::fs::create_dir_all(&directory).unwrap();
    let url = format!("s3://{bucket}/{files}");
    let copy = ["--no-sign-request", "--numworkers", "512", "cp", "--concurrency", "16", "--part-size", "8", &url, &directory];
    run(Command::new(tools().join("s5cmd")).args(copy), "");
    let result = ours(&format!("{directory}*.parquet"), sql);
    std::fs::remove_dir_all(&directory).unwrap();
    result
}

/// The numbers in the output, to check that all have the same result.
fn numbers(output: &str) -> Vec<Vec<f64>> {
    let row = |line: &str| line.split(['\t', ',']).map(|cell| cell.parse().ok()).collect::<Option<Vec<f64>>>();
    let mut rows: Vec<_> = output.lines().filter_map(row).collect();
    rows.sort_by(|a, b| a.partial_cmp(b).unwrap());
    rows
}

fn main() {
    // `cargo bench -p cli` also starts this one, but it's only for whoever has such a bucket.
    let Ok(bucket) = std::env::var("S3_BUCKET") else { return };
    let filter = std::env::args().skip(1).find(|a| !a.starts_with("--")).unwrap_or_default();
    println!("Median (fastest to slowest) of {ROUNDS} runs, in ms.\n");
    println!("| Query | {} |\n|---{}|", CONTENDERS.map(|c| c.name).join(" | "), "|---".repeat(CONTENDERS.len()));
    for (name, files, sql) in QUERIES.iter().filter(|(name, ..)| name.contains(&filter)) {
        let mut times = CONTENDERS.map(|_| vec![]);
        let mut expected = None;
        for _ in 0..ROUNDS {
            for (contender, times) in CONTENDERS.iter().zip(&mut times) {
                if times.first().is_some_and(|time| *time > SLOW) {
                    continue;
                }
                std::thread::sleep(Duration::from_millis(200));
                let start = Instant::now();
                let result = numbers(&(contender.run)(&bucket, files, sql));
                times.push(start.elapsed());
                assert_eq!(*expected.get_or_insert(result.clone()), result, "{name}, {}", contender.name);
            }
        }
        let cells = times.map(|mut times| {
            times.sort();
            let [fastest, median, slowest] = [0, times.len() / 2, times.len() - 1].map(|i| times[i].as_millis());
            if times.len() == 1 { format!("{median}") } else { format!("{median} ({fastest} to {slowest})") }
        });
        println!("| {name} | {} |", cells.join(" | "));
    }
}
