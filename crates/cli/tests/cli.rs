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
    let output = sqlasm(&["--query-memory", "100", &sql]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success() && text.starts_with("AdvEngineID\tcount(*)\n0\t") && text.lines().count() == 2, "{text}");
    let output = sqlasm(&["--query-memory", "0", &sql]);
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "error: the query needs more than the limit of 0 MB of memory\n");
}

#[test]
fn sorted_rows() {
    let hits = data("hits/hits_0.parquet");
    let run = |sql: &str| {
        let output = sqlasm(&[&sql.replace("{}", &format!("'{hits}'"))]);
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    let text = run("SELECT CounterID, count(*) AS n FROM {} GROUP BY 1 ORDER BY n DESC, CounterID LIMIT 5 OFFSET 2");
    let rows: Vec<Vec<i64>> = text.lines().skip(1).map(|line| line.split('\t').map(|cell| cell.parse().unwrap()).collect()).collect();
    assert!(text.starts_with("CounterID\tn\n") && rows.len() == 5, "{text}");
    assert!(rows.is_sorted_by_key(|row| std::cmp::Reverse(row[1])), "{text}");
    assert_eq!(run("SELECT EventDate, UserID FROM {} LIMIT 0"), "EventDate\tUserID\n");
    assert_eq!(run("SELECT UserID FROM {} ORDER BY UserID LIMIT 3").lines().count(), 4);
}

#[test]
fn errors() {
    let hits = data("hits/hits_0.parquet");
    for (sql, message) in [
        ("SELECT count(*) FROM nothing", "error: there is no table `nothing`\n"),
        ("SELECT count(*) FROM 'nothing.parquet'", "error: there is no table `nothing.parquet`\n"),
        (&format!("SELECT sum(URL) FROM '{hits}'"), "error: not supported: column `URL`, whose type can't be read yet\n"),
        (&format!("SELECT sum(nope) FROM '{hits}'"), "error: there is no column `nope`\n"),
    ] {
        let output = sqlasm(&[sql]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8(output.stderr).unwrap(), message);
    }
    assert_eq!(sqlasm(&[]).status.code(), Some(2));
}

#[test]
fn more_files_than_allowed_by_default() {
    let directory = std::env::temp_dir().join(format!("cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = data("tpch/orders_duckdb.parquet");
    (0..300).for_each(|i| std::os::unix::fs::symlink(&file, directory.join(format!("{i}.parquet"))).unwrap());
    let sql = format!("SELECT count(*) FROM '{}/*.parquet'", directory.display());
    let shell = format!("ulimit -Sn 256; '{}' \"{sql}\"", env!("CARGO_BIN_EXE_sqlasm"));
    let output = Command::new("sh").args(["-c", &shell]).output().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "count(*)\n450000000\n");
}
