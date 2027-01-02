//! Runs the tool itself.

use std::{
    fs::File,
    io::{Read, Write},
    net::TcpListener,
    os::{fd::{FromRawFd, OwnedFd}, unix::fs::PermissionsExt},
    process::{Command, Output, Stdio},
    ptr::null_mut,
    thread,
};

/// Without the settings of whoever runs the tests.
fn tool() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_asmsql"));
    command.env("HOME", "/nothing").env_remove("XDG_CONFIG_HOME").env_remove("XDG_STATE_HOME");
    command
}

fn asmsql(args: &[&str]) -> Output {
    tool().args(args).output().unwrap()
}

fn data(name: &str) -> String {
    format!("{}/../../local/data/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// Everything that somebody sees in a terminal with so many columns, also errors. Lines end with `\r\n` there.
fn in_terminal(columns: u16, has_colors: bool, args: &[&str]) -> String {
    let (mut ours, mut theirs) = (0, 0);
    let mut size = libc::winsize { ws_row: 50, ws_col: columns, ws_xpixel: 0, ws_ypixel: 0 };
    assert_eq!(unsafe { libc::openpty(&mut ours, &mut theirs, null_mut(), null_mut(), &mut size) }, 0);
    let (mut ours, theirs) = unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
    let mut command = tool();
    command.args(args).env("TERM", "xterm").env("NO_COLOR", if has_colors { "" } else { "1" });
    let mut child = command.stdout(Stdio::from(theirs.try_clone().unwrap())).stderr(Stdio::from(theirs)).spawn().unwrap();
    // It has the other side as well, and there's only an end once nobody has that anymore.
    drop(command);
    let mut seen = vec![];
    // On Linux, the end is an error.
    _ = ours.read_to_end(&mut seen);
    child.wait().unwrap();
    String::from_utf8(seen).unwrap().replace("\r\n", "\n")
}

/// Whoever looks at a terminal gets tables, and nothing that could change what the terminal does.
#[test]
fn tables_in_a_terminal() {
    let without_time = |shown: String| shown.split_inclusive('\n').map(|line| if line.contains(" ms") { line.split(", ").next().unwrap().to_string() + "\n" } else { line.into() }).collect::<String>();
    let sql = "SELECT 1 AS a, 'some longer text' AS b, NULL AS c; CREATE VIEW v AS SELECT 1 AS a; FROM v";
    assert_eq!(without_time(in_terminal(36, false, &[sql])), "
       a │ b              │       c
 INTEGER │ VARCHAR        │ INTEGER
─────────┼────────────────┼─────────
       1 │ some longer t… │    NULL
1 row

       a
 INTEGER
─────────
       1
1 row
".strip_prefix('\n').unwrap());
    assert!(in_terminal(36, true, &[sql]).contains(" │    \x1b[2mNULL\x1b[22m\n"));
    let shown = in_terminal(80, false, &["SELECT chr(27) || '[2J' AS a; SELECT (chr(27) || '[2J')::INTEGER"]);
    assert!(shown.contains(" \\u{1b}[2J\n") && shown.contains("error: ") && !shown.contains('\x1b'), "{shown}");
    // Most of this one is on disk.
    let folder = std::env::temp_dir();
    let long = format!("SELECT WatchID, UserID, URLHash, RefererHash, SearchPhrase FROM '{}' ORDER BY ALL LIMIT 900000", data("hits/hits_0.parquet"));
    let [in_memory, on_disk] = [&[][..], &["--query-memory", "40", "--spill", folder.to_str().unwrap()]].map(|args| without_time(in_terminal(100, false, &[args, &[&long]].concat())));
    assert!(in_memory == on_disk && in_memory.contains("… 899,960 more rows") && in_memory.lines().count() == 45, "{in_memory}\n{on_disk}");
}

#[test]
fn several_files() {
    // `hits_0` and `hits_50` have a million rows each.
    let output = asmsql(&[&format!("SELECT count(*) AS n, sum(JavaEnable) FROM '{}'", data("hits/hits_[05]*.parquet"))]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(text.starts_with("n\tsum(JavaEnable)\n2000000\t"), "{text}");
}

#[test]
fn groups() {
    let sql = format!("SELECT AdvEngineID, count(*) FROM '{}' GROUP BY AdvEngineID HAVING count(*) > 900000", data("hits/hits_0.parquet"));
    let output = asmsql(&["--query-memory", "100", &sql]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success() && text.starts_with("AdvEngineID\tcount(*)\n0\t") && text.lines().count() == 2, "{text}");
    let output = asmsql(&["--query-memory", "0", &sql]);
    let text = String::from_utf8(output.stderr).unwrap();
    // With an idea what to do about it, but only if that isn't done already.
    assert!(text.starts_with("error: the query needs more than the limit of 0 MB of memory\nhint: use --spill DIR "), "{text}");
    let folder = std::env::temp_dir();
    let output = asmsql(&["--query-memory", "0", "--spill", folder.to_str().unwrap(), &sql]);
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "error: the query needs more than the limit of 0 MB of memory\nhint: raise the limit with --query-memory MB\n");
}

#[test]
fn sorted_rows() {
    let hits = data("hits/hits_0.parquet");
    let run = |sql: &str| {
        let output = asmsql(&[&sql.replace("{}", &format!("'{hits}'"))]);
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

/// A result that doesn't fit into memory looks the same as any other.
#[test]
fn results_on_disk() {
    let sql = format!("SELECT WatchID, UserID, URLHash, RefererHash, SearchPhrase FROM '{}' ORDER BY ALL LIMIT 900000", data("hits/hits_0.parquet"));
    let run = |args: &[&str]| asmsql(&[args, &[&sql]].concat());
    let expected = run(&[]);
    assert!(expected.status.success() && expected.stdout.iter().filter(|byte| **byte == b'\n').count() == 900_001);
    let too_large = String::from_utf8(run(&["--query-memory", "40"]).stderr).unwrap();
    assert!(too_large.starts_with("error: the query needs more than"), "{too_large}");
    let folder = std::env::temp_dir();
    let output = run(&["--query-memory", "40", "--spill", folder.to_str().unwrap()]);
    assert!(output.status.success() && output.stdout == expected.stdout, "{}", String::from_utf8_lossy(&output.stderr));
    let output = run(&["--query-memory", "40", "--spill", folder.to_str().unwrap(), "--spill-limit", "5"]);
    assert_eq!(String::from_utf8_lossy(&output.stderr), "error: the query needs more than the limit of 5 MB of the disk\nhint: raise the limit with --spill-limit MB\n");
}

#[test]
fn errors() {
    let hits = data("hits/hits_0.parquet");
    for (sql, message) in [
        ("SELECT count(*) FROM nothing", "error: there is no table `nothing`\n"),
        ("SELECT count(*) FROM 'nothing.parquet'", "error: there is no file `nothing.parquet`\n"),
        (&format!("SELECT sum(URL) FROM '{hits}'"), "error: not supported: `sum(URL)`, because it's of VARCHAR\n"),
        (&format!("SELECT sum(nope) FROM '{hits}'"), "error: there is no column `nope`\n"),
    ] {
        let output = asmsql(&[sql]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8(output.stderr).unwrap(), message);
    }
    for (option, expected) in [("--help", "usage: asmsql "), ("-h", "usage: asmsql "), ("--version", "asmsql 0."), ("-V", "asmsql 0.")] {
        let output = asmsql(&[option]);
        assert!(output.status.success() && String::from_utf8(output.stdout).unwrap().starts_with(expected), "{option}");
    }
}

#[test]
fn what_runs_before_each_call() {
    let home = std::env::temp_dir().join(format!("init-test-{}", std::process::id()));
    let file = home.join(".config/asmsql/init.sql");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let run = |args: &[&str]| {
        let Output { stdout, stderr, .. } = tool().args(args).env("HOME", &home).output().unwrap();
        String::from_utf8([stderr, stdout].concat()).unwrap()
    };
    let write = |sql: &str, mode: u32| {
        std::fs::write(&file, sql).unwrap();
        std::fs::set_permissions(&file, PermissionsExt::from_mode(mode)).unwrap();
    };
    // It doesn't have to be there.
    assert_eq!(run(&["SELECT 1 AS x"]), "x\n1\n");
    let views = "-- Views.\nCREATE VIEW numbers AS SELECT range AS a FROM range(5);\nCREATE VIEW wrong AS SELECT b FROM range(5);\n";
    write(views, 0o644);
    assert_eq!(run(&["SELECT sum(a) AS x FROM numbers"]), "x\n10\n");
    assert_eq!(run(&["SELECT * FROM wrong"]), format!("error: in the view `wrong` of {}: there is no column `b`\n", file.display()));
    assert_eq!(run(&["--no-init", "SELECT sum(a) AS x FROM numbers"]), "error: there is no table `numbers`\n");
    let moved = tool().arg("SELECT sum(a) AS x FROM numbers").env("XDG_CONFIG_HOME", home.join(".config")).output().unwrap();
    assert_eq!(String::from_utf8(moved.stdout).unwrap(), "x\n10\n");
    write("CREATE VIEW numbers AS\nSELEC 7", 0o644);
    let error = run(&["SELECT 1"]);
    assert!(error.starts_with(&format!("error: in {}: ", file.display())) && error.contains("Line: 2"), "{error}");
    // Nobody else should read passwords.
    let warning = format!("warning: {0} has a password and is readable by other users. Run `chmod 600 {0}`.\n", file.display());
    for (sql, has_password) in [("ATTACH 'x://me:secret@there/shop' AS shop", true), ("ATTACH 'x://there/shop?password=secret' AS shop", true), ("ATTACH 'x://me@there:5432/shop' AS shop", false)] {
        write(sql, 0o600);
        let error = run(&["SELECT 1"]);
        assert!(error.starts_with(&format!("error: in {}: not supported: `ATTACH`", file.display())) && !error.contains("secret"), "{error}");
        write(sql, 0o640);
        assert_eq!(run(&["SELECT 1"]), format!("{}{error}", if has_password { &warning[..] } else { "" }));
    }
    std::fs::remove_dir_all(home).unwrap();
}

/// A server lets everybody in, and then knows nothing. How it did that is still there for the next call.
#[test]
fn remembers_servers() {
    let home = std::env::temp_dir().join(format!("servers-test-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, mut buffer) = (stream.unwrap(), [0; 10_000]);
            // Without encryption, and then the message that it's fine, and that it waits for queries.
            for answer in [&b"N"[..], b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I"] {
                assert_ne!(stream.read(&mut buffer).unwrap(), 0);
                stream.write_all(answer).unwrap();
            }
        }
    });
    let run = |options: &str| {
        let sql = format!("ATTACH 'postgres://anna:hunter2@127.0.0.1:{port}/shop' AS shop {options}; SELECT * FROM shop.orders");
        assert!(!tool().arg(sql).env("HOME", &home).output().unwrap().status.success());
        std::fs::read_to_string(home.join(".local/state/asmsql/postgres_servers"))
    };
    assert!(run("(REMEMBER false)").is_err());
    let text = run("").unwrap();
    assert!(text.ends_with(&format!("\n127.0.0.1\t{port}\tprefer\t127.0.0.1\tnone\tnone\n")) && !text.contains("anna") && !text.contains("hunter"), "{text}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn more_files_than_allowed_by_default() {
    let directory = std::env::temp_dir().join(format!("cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = data("tpch/orders_duckdb.parquet");
    (0..300).for_each(|i| std::os::unix::fs::symlink(&file, directory.join(format!("{i}.parquet"))).unwrap());
    let sql = format!("SELECT count(*) FROM '{}/*.parquet'", directory.display());
    let shell = format!("ulimit -Sn 256; '{}' \"{sql}\"", env!("CARGO_BIN_EXE_asmsql"));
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
        let output = asmsql(&[&format!("SELECT * FROM '{}' ORDER BY 1", directory.join(table).display())]);
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected, "{table}: {}", String::from_utf8_lossy(&output.stderr));
    }
    let later = format!("SELECT * FROM '{}'", directory.join("later.csv").display());
    assert_eq!(String::from_utf8(asmsql(&[&later]).stdout).unwrap(), "x\n1\n2\nx\n");
    let message = String::from_utf8(asmsql(&["--sample", "2", &later]).stderr).unwrap();
    assert!(message.ends_with("later.csv, line 4 (byte 6): column `x` only has whole numbers in the first rows, but this is `x`\n"), "{message}");
    std::fs::remove_dir_all(directory).unwrap();
}

/// Each query prints its result, up to the first error.
#[test]
fn file_names_without_quotes() {
    let folder = std::env::temp_dir().join(format!("cli-test-names-{}", std::process::id()));
    std::fs::create_dir_all(folder.join("logs")).unwrap();
    let run = |sql: &str| {
        let output = tool().current_dir(&folder).arg(sql).output().unwrap();
        String::from_utf8(if output.status.success() { output.stdout } else { output.stderr }).unwrap()
    };
    let files = ["orders.parquet", "items.json", "orders.csv", "orders.jsonl", "orders.ndjson", "orders.tsv", "orders.csv.gz", "orders.json.zst", "order.csv", "table.json", "my-file.csv", "2024.csv", "logs/a.csv"];
    files.iter().for_each(|file| assert_eq!(run(&format!("COPY (SELECT 1 AS id, 5 AS price UNION ALL SELECT 2, 6) TO '{file}'")), "count\n2\n", "{file}"));
    std::fs::rename(folder.join("orders.csv.gz"), folder.join("Upper.CSV.GZ")).unwrap();
    for (sql, expected) in [
        ("SELECT sum(price) AS p FROM orders.parquet", "p\n11\n"),
        ("SELECT orders.price AS p FROM orders.parquet JOIN items.json ON orders.id = items.id WHERE items.price > 5", "p\n6\n"),
        ("SELECT o.price AS p FROM orders.parquet o, items.json AS i (a, b) WHERE o.id = i.a AND b = 5", "p\n5\n"),
        ("SELECT max(price) AS p FROM (orders.csv JOIN items.json USING (id, price))", "p\n6\n"),
        ("SELECT count(*) AS n FROM (FROM orders.jsonl UNION ALL FROM orders.ndjson UNION ALL FROM orders.tsv UNION ALL FROM orders.json.zst UNION ALL TABLE orders.csv)", "n\n10\n"),
        ("SELECT count(*) AS n FROM Upper.CSV.GZ", "n\n2\n"),
        ("SELECT count(*) AS n FROM orders . \"parquet\"", "n\n2\n"),
        ("SELECT sum(price) AS p FROM \"logs/a\".csv", "p\n11\n"),
        ("FROM orders.parquet", "id\tprice\n1\t5\n2\t6\n"),
        ("FROM orders.parquet SELECT price AS p WHERE id = 2", "p\n6\n"),
        ("SELECT id FROM orders.parquet WHERE price IN (SELECT price FROM items.json WHERE items.id = orders.id AND id > 1)", "id\n2\n"),
        // A statement couldn't go on with these words otherwise.
        ("SELECT price FROM order.csv ORDER BY order.price DESC", "price\n6\n5\n"),
        ("FROM order.csv SELECT price", "price\n5\n6\n"),
        ("SELECT data.json + 1 FROM (SELECT 5 AS json) AS data", "data.json + 1\n6\n"),
        ("SELECT sum(\"table\".price) AS p FROM table.json", "p\n11\n"),
        ("DESCRIBE orders.parquet", "column_name\tcolumn_type\nid\tINTEGER\nprice\tINTEGER\n"),
        ("DESCRIBE order.csv", "column_name\tcolumn_type\nid\tBIGINT\nprice\tBIGINT\n"),
        ("PIVOT orders.parquet ON id USING sum(price)", "1\t2\n5\t6\n"),
        ("COPY orders.parquet TO 'copy.csv'; COPY orders.csv (price) TO 'prices.csv'; SELECT count(*) AS n FROM copy.csv, prices.csv", "count\n2\n\ncount\n2\n\nn\n4\n"),
        ("CREATE VIEW v AS FROM orders.parquet; SELECT sum(price) AS p FROM v", "p\n11\n"),
        // The names of views and tables come first, but only the whole name counts.
        ("CREATE VIEW orders AS SELECT 7 AS x; SELECT sum(price) AS p FROM orders.parquet", "p\n11\n"),
        ("WITH orders AS (SELECT 7 AS x) SELECT sum(price) AS p FROM orders.parquet", "p\n11\n"),
        ("WITH \"orders.parquet\" AS (SELECT 7 AS x) SELECT x FROM orders.parquet", "x\n7\n"),
        ("CREATE VIEW \"orders.parquet\" AS SELECT 7 AS x; SELECT x FROM 'orders.parquet'", "x\n7\n"),
        ("SELECT count(*) FROM nothing.parquet", "error: there is no file `nothing.parquet`\n"),
        ("SELECT count(*) FROM 'no*.csv'", "error: there is no file `no*.csv`\n"),
        ("SELECT count(*) FROM orders.xyz", "error: there is no table `orders.xyz`\n"),
        ("SELECT count(*) FROM my-file.csv", "error: `my-file.csv` needs quotes, as in `FROM 'my-file.csv'`\n"),
        ("SELECT count(*) FROM orders.csv JOIN 2024.csv USING (id)", "error: `2024.csv` needs quotes, as in `FROM '2024.csv'`\n"),
        ("SELECT count(*) FROM (SELECT * FROM logs/a.csv)", "error: `logs/a.csv` needs quotes, as in `FROM 'logs/a.csv'`\n"),
        ("SELECT count(*) FROM ../a-b/x.json.gz", "error: `../a-b/x.json.gz` needs quotes, as in `FROM '../a-b/x.json.gz'`\n"),
        ("DESCRIBE s3://bucket/a.parquet", "error: `s3://bucket/a.parquet` needs quotes, as in `FROM 's3://bucket/a.parquet'`\n"),
        ("SELECT count(*) FROM logs/*.csv", "error: a `/*` without quotes starts a comment, so paths such as `'folder/*.csv'` need them\n"),
        ("SELECT 5 AS n /* never ends", "error: sql parser error: Unexpected EOF while in a multi-line comment at Line: 1, Column: 28\n"),
    ] {
        assert_eq!(run(sql), expected, "{sql}");
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn several_statements() {
    let run = |sql: &str| {
        let output = asmsql(&[sql]);
        (output.status.code(), String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
    };
    assert_eq!(run("CREATE VIEW v AS SELECT * FROM range(3) t(x); SELECT max(x) AS m FROM v; SELECT x + 1 AS y FROM v WHERE x > 0;"), (Some(0), "m\n2\n\ny\n2\n3\n".into(), "".into()));
    let (code, output, error) = run("SELECT 1 AS a; SELECT * FROM nothing; SELECT 2 AS b");
    assert_eq!((code, &output[..], &error[..]), (Some(1), "a\n1\n", "error: there is no table `nothing`\n"));
    let (code, output, _) = run("SELECT 1 AS a; SELEC 2");
    assert_eq!((code, &output[..]), (Some(1), ""));
    assert_eq!(run("DESCRIBE SELECT 1.5 AS x").1, "column_name\tcolumn_type\nx\tDECIMAL(2,1)\n");
    assert!(run("EXPLAIN SELECT count(*) FROM range(10)").1.contains("aggregate: count(*)"));
}

/// What another program writes to us is a file, too.
#[test]
fn standard_input() {
    let directory = std::env::temp_dir().join(format!("asmsql-input-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let (csv, other) = (directory.join("x.csv"), directory.join("x.txt"));
    std::fs::write(&csv, "a,b\n1,x\n2,y\n").unwrap();
    std::fs::write(&other, "a;b\n1;3\n2;4\n").unwrap();
    let (asmsql, csv, other) = (env!("CARGO_BIN_EXE_asmsql"), csv.display(), other.display());
    for (shell, expected) in [
        (format!("cat {csv} | {asmsql} \"SELECT sum(a) AS s FROM '/dev/stdin'\""), "3"),
        (format!("{asmsql} \"SELECT count(*) AS n FROM '/dev/stdin'\" < {csv}"), "2"),
        (format!("cat {other} | {asmsql} \"SELECT sum(b) AS s FROM read_csv('/dev/stdin', delim = ';')\""), "7"),
        (format!("cat {csv} | {asmsql} \"SELECT x.a + y.a AS s FROM '/dev/stdin' x JOIN '/dev/stdin' y ON x.a = y.a - 1\""), "3"),
        (format!("cat {csv} | {asmsql} \"SELECT 1; SELECT max(b) AS b FROM '/dev/stdin'; SELECT count(*) + 5 AS n FROM '/dev/stdin'\""), "7"),
    ] {
        let output = Command::new("sh").args(["-c", &shell]).output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(output.status.success() && text.split(|c: char| !c.is_alphanumeric()).any(|word| word == expected), "{shell}: {text}{}", String::from_utf8_lossy(&output.stderr));
    }
    std::fs::remove_dir_all(directory).unwrap();
}
