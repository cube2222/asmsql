//! Runs the tool itself.

use std::process::{Command, Output};

fn sqlasm(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sqlasm")).args(args).output().unwrap()
}

fn data(name: &str) -> String {
    format!("{}/../../local/data/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn several_files() {
    // `hits_0` and `hits_50` have a million rows each.
    let output = sqlasm(&[&format!("SELECT count(*) AS n, sum(JavaEnable) FROM '{}'", data("hits/hits_[05]*.parquet"))]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(text.starts_with("n\tsum(JavaEnable)\n2000000\t"), "{text}");
}

#[test]
fn groups() {
    let sql = format!("SELECT AdvEngineID, count(*) FROM '{}' GROUP BY AdvEngineID HAVING count(*) > 900000", data("hits/hits_0.parquet"));
    let output = sqlasm(&["--group-memory", "100", &sql]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success() && text.starts_with("AdvEngineID\tcount(*)\n0\t") && text.lines().count() == 2, "{text}");
    let output = sqlasm(&["--group-memory", "0", &sql]);
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "error: the groups need more than the limit of 0 MB of memory\n");
}

#[test]
fn errors() {
    let hits = data("hits/hits_0.parquet");
    for (sql, message) in [
        ("SELECT count(*) FROM nothing", "error: there is no table `nothing`\n"),
        ("SELECT count(*) FROM 'nothing.parquet'", "error: there is no table `nothing.parquet`\n"),
        (&format!("SELECT sum(URL) FROM '{hits}'"), "error: not supported: column `URL`, whose type is unknown or differs between files\n"),
        (&format!("SELECT sum(nope) FROM '{hits}'"), "error: there is no column `nope`\n"),
    ] {
        let output = sqlasm(&[sql]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8(output.stderr).unwrap(), message);
    }
    assert_eq!(sqlasm(&[]).status.code(), Some(2));
}
