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
        (&format!("SELECT sum(URL) FROM '{hits}'"), "error: not supported: `sum(URL)`, because it's of VARCHAR\n"),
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

#[test]
fn files_with_lines() {
    let directory = std::env::temp_dir().join(format!("cli-lines-test-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let write = |name: &str, text: &str| std::fs::write(directory.join(name), text).unwrap();
    write("a.json", "{\"x\": 1, \"y\": \"é\"}\n{\"x\": 2}\n");
    write("a2.json", "{\"x\": 3}");
    write("b.jsonl", "{\"x\": 3}");
    write("c.ndjson", "{\"x\": [1, 2]}");
    write("a.csv", "x,y\n1,\"a,b\"\n2,\n");
    write("b.tsv", "x\ty\n1\ta,b\n");
    write("later.csv", "x\n1\n2\nx\n");
    for (table, expected) in [
        ("a.json", "x\ty\n1\té\n2\tNULL\n"),
        ("a*.json", "x\ty\n1\té\n2\tNULL\n3\tNULL\n"),
        ("b.jsonl", "x\n3\n"),
        ("c.ndjson", "x\n[1, 2]\n"),
        ("a.csv", "x\ty\n1\ta,b\n2\tNULL\n"),
        ("b.tsv", "x\ty\n1\ta,b\n"),
    ] {
        let output = sqlasm(&[&format!("SELECT * FROM '{}' ORDER BY 1", directory.join(table).display())]);
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected, "{table}: {}", String::from_utf8_lossy(&output.stderr));
    }
    let later = format!("SELECT * FROM '{}'", directory.join("later.csv").display());
    assert_eq!(String::from_utf8(sqlasm(&[&later]).stdout).unwrap(), "x\n1\n2\nx\n");
    let message = String::from_utf8(sqlasm(&["--sample", "2", &later]).stderr).unwrap();
    assert!(message.ends_with("later.csv, line 4 (byte 6): column `x` only has whole numbers in the first rows, but this is `x`\n"), "{message}");
    std::fs::remove_dir_all(directory).unwrap();
}

/// Each query prints its result, up to the first error.
#[test]
fn several_statements() {
    let run = |sql: &str| {
        let output = sqlasm(&[sql]);
        (output.status.code(), String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
    };
    assert_eq!(run("CREATE VIEW v AS SELECT * FROM range(3) t(x); SELECT max(x) AS m FROM v; SELECT x + 1 AS y FROM v WHERE x > 0;"), (Some(0), "m\n2\n\ny\n2\n3\n".into(), "".into()));
    let (code, output, error) = run("SELECT 1 AS a; SELECT * FROM nothing; SELECT 2 AS b");
    assert_eq!((code, &output[..], &error[..]), (Some(1), "a\n1\n", "error: there is no table `nothing`\n"));
    let (code, output, _) = run("SELECT 1 AS a; SELEC 2");
    assert_eq!((code, &output[..]), (Some(1), ""));
    assert_eq!(run("DESCRIBE SELECT 1.5 AS x").1, "column_name\tcolumn_type\nx\tDECIMAL(2,1)\n");
    assert!(run("EXPLAIN SELECT count(*) FROM range(10)").1.contains("total: count(*)"));
}

/// What another program writes to us is a file, too.
#[test]
fn standard_input() {
    let directory = std::env::temp_dir().join(format!("sqlasm-input-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let (csv, other) = (directory.join("x.csv"), directory.join("x.txt"));
    std::fs::write(&csv, "a,b\n1,x\n2,y\n").unwrap();
    std::fs::write(&other, "a;b\n1;3\n2;4\n").unwrap();
    let (sqlasm, csv, other) = (env!("CARGO_BIN_EXE_sqlasm"), csv.display(), other.display());
    for (shell, expected) in [
        (format!("cat {csv} | {sqlasm} \"SELECT sum(a) AS s FROM '/dev/stdin'\""), "3"),
        (format!("{sqlasm} \"SELECT count(*) AS n FROM '/dev/stdin'\" < {csv}"), "2"),
        (format!("cat {other} | {sqlasm} \"SELECT sum(b) AS s FROM read_csv('/dev/stdin', delim = ';')\""), "7"),
        (format!("cat {csv} | {sqlasm} \"SELECT x.a + y.a AS s FROM '/dev/stdin' x JOIN '/dev/stdin' y ON x.a = y.a - 1\""), "3"),
        (format!("cat {csv} | {sqlasm} \"SELECT 1; SELECT max(b) AS b FROM '/dev/stdin'; SELECT count(*) + 5 AS n FROM '/dev/stdin'\""), "7"),
    ] {
        let output = Command::new("sh").args(["-c", &shell]).output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(output.status.success() && text.split(|c: char| !c.is_alphanumeric()).any(|word| word == expected), "{shell}: {text}{}", String::from_utf8_lossy(&output.stderr));
    }
    std::fs::remove_dir_all(directory).unwrap();
}
