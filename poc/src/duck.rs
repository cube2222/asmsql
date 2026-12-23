//! Runs queries through the `duckdb` CLI, for comparing results and timings.

use std::{io::Write, process::{Command, Stdio}};

fn run(database: Option<&str>, script: &str) -> String {
    let mut command = Command::new("duckdb");
    command.args(["-no-agent", "-batch"]).args(database.into_iter().flat_map(|d| ["-readonly", d]));
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("duckdb must be installed");
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "duckdb failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// Rows of tab-separated values.
pub fn query(database: Option<&str>, sql: &str) -> Vec<Vec<String>> {
    let out = run(database, &format!(".mode tabs\n.headers off\n{sql};\n"));
    out.lines().map(|l| l.split('\t').map(str::to_string).collect()).collect()
}

/// Wall-clock milliseconds of each of `runs` runs in one session, as measured by DuckDB.
pub fn time(database: Option<&str>, threads: usize, runs: usize, sql: &str) -> Vec<f64> {
    let mut script = format!("SET enable_progress_bar = false;\nSET threads = {threads};\n.output /dev/null\n{sql};\n.output\n.mode list\n.headers off\n.timer on\n");
    for _ in 0..runs {
        script += &format!("{sql};\n");
    }
    let out = run(database, &script);
    let times: Vec<f64> = out
        .lines()
        .filter_map(|l| l.strip_prefix("Run Time (s): real ")?.split(' ').next()?.parse::<f64>().ok())
        .map(|s| s * 1000.0)
        .collect();
    assert_eq!(times.len(), runs, "{out}");
    times
}
