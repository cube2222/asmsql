//! Times queries through `datafusion-cli`.

use std::{io::Write, process::{Command, Stdio}};

const BINARY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../local/tools/bin/datafusion-cli");

fn run(script: &str) -> String {
    let mut command = Command::new(BINARY);
    command.args(["--format", "csv"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().expect("datafusion-cli must be installed, see the README");
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let (stdout, stderr) = (String::from_utf8(out.stdout).unwrap(), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && !stdout.contains("rror") && !stderr.contains("rror"), "datafusion failed: {stdout}{stderr}");
    stdout
}

/// Wall-clock milliseconds of each of `runs` runs, after `setup` and one warmup run.
/// All of them share one session, and are timed by DataFusion itself.
pub fn time(setup: &str, threads: usize, runs: usize, sql: &str) -> Vec<f64> {
    let queries = format!("{sql};\n").repeat(runs + 1);
    let out = run(&format!("SET datafusion.execution.target_partitions = {threads};\n{setup}\n{queries}"));
    let times: Vec<f64> = out
        .lines()
        .filter_map(|l| l.strip_prefix("Elapsed ")?.split(' ').next()?.parse::<f64>().ok())
        .map(|s| s * 1000.0)
        .collect();
    assert!(times.len() > runs, "{out}");
    times[times.len() - runs..].to_vec()
}
