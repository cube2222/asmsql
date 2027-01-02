//! Types into a session in a pseudo terminal, and compares what somebody would see there.

mod terminal;

use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::PathBuf,
    process::{Command, Stdio},
};
use terminal::Terminal;

/// A folder of its own for each test, which is also the home of whoever types there. So the files that a test makes can have short names.
fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("asmsql-session-{name}-{}", std::process::id()));
    fs::create_dir_all(&home).unwrap();
    home
}

/// Writes a file with a single statement.
fn copy(home: &PathBuf, sql: &str, file: &str) {
    fs::create_dir_all(home.join(file).parent().unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_asmsql")).args(["--no-init", &format!("COPY ({sql}) TO '{file}'")]).current_dir(home).output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn statements_and_commands() {
    let home = home("statements");
    fs::write(home.join("more.sql"), "CREATE VIEW two AS FROM v WHERE a < 3;\nSELECT count(*) AS n FROM two;\nSELECT * FROM nothing; SELECT 5;").unwrap();
    let mut terminal = Terminal::start(&home, 120, &[]);
    assert_eq!(terminal.shown(), format!("asmsql {}. Type .help for help.\n> ", env!("CARGO_PKG_VERSION")));
    assert_eq!(terminal.enter("CREATE VIEW v AS SELECT range AS a FROM range(5); CREATE TABLE t AS FROM v WHERE a > 1;"), "");
    // It only runs once there's a semicolon that isn't in a text.
    terminal.types("SELECT sum(a) AS s, ';\r' AS b\rFROM t");
    assert_eq!(terminal.enter("\r;"), "
      s │ b
 BIGINT │ VARCHAR
────────┼─────────
      9 │ ;\\n
1 row, … ms
".trim_start_matches('\n'));
    assert_eq!(terminal.enter("SELECT 1 AS x; SELECT b FROM t; SELECT 2;"), "
       x
 INTEGER
─────────
       1
1 row, … ms
error: there is no column `b`
".trim_start_matches('\n'));
    assert_eq!(terminal.enter(".read more.sql"), "
      n
 BIGINT
────────
      3
1 row, … ms
error: there is no table `nothing`
".trim_start_matches('\n'));
    // Those before the one that has failed count.
    assert_eq!(terminal.enter("SELECT max(a) AS m FROM two;"), "
      m
 BIGINT
────────
      2
1 row, … ms
".trim_start_matches('\n'));
    assert_eq!(terminal.enter("SELEC 1;").lines().next().unwrap().split("with `").next().unwrap(), "error: not supported: a statement that starts ");
    assert_eq!(terminal.enter(".read nothing.sql"), "error: nothing.sql: No such file or directory (os error 2)\n");
    assert_eq!(terminal.enter("\\d t"), "error: unknown command \\d. Type .help for help.\n");
    assert_eq!(terminal.enter(".timing"), "Timing is on.\n");
    let shown = terminal.enter("SELECT 1;");
    assert!(shown.lines().last().is_some_and(|line| line.starts_with("1 row, ") && line.contains(", compile ") && line.contains(" CPU (")), "{shown}");
    assert_eq!(terminal.enter(".timing off"), "Timing is off.\n");
    assert_eq!(terminal.enter(".record on"), "Record is on.\n");
    let shown = terminal.enter("SELECT count(*) FROM t WHERE a > 2;");
    assert!(shown.contains("\n1  scan t → filter → aggregate "), "{shown}");
    // How far it got before it failed.
    let shown = terminal.enter("SELECT sum((a || 'x')::INTEGER) FROM t;");
    assert!(shown.contains("\n1  scan t → aggregate ") && shown.lines().last().unwrap().starts_with("error: cannot convert "), "{shown}");
    assert_eq!(terminal.enter(".record"), "Record is off.\n");
    let help = terminal.enter("help");
    assert!(help.starts_with(".help           Show this help\n"), "{help}");
    assert!(help.contains("\n.timing on/off  Show compile time\n"), "{help}");
    assert_eq!(terminal.enter(""), "");
    // Several lines at once, where tabs don't complete anything.
    assert_eq!(terminal.enter("\x1b[200~SELECT 1 AS a;\n\tSELECT\t2 AS b;\n\x1b[201~").matches(" row, ").count(), 2);
    // That's not UTF-8.
    terminal.types(b"SELECT '\xff");
    terminal.wait_for("error: input is not valid UTF-8\n> ");
    assert!(terminal.enter("SELECT count(*) AS n FROM t;").contains("      3\n"));
    assert!(terminal.ends_after("quit;\r").success());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn history() {
    let home = home("history");
    let history = home.join(".local/state/asmsql/history");
    let mut terminal = Terminal::start(&home, 120, &[]);
    terminal.enter("SELECT 'a\\b' AS x,\r  2 AS y;");
    terminal.enter("ATTACH 'nothing://me:secret@there/shop' AS shop;");
    terminal.enter("SELECT 1 AS z;");
    terminal.enter("SELECT 1 AS z;");
    // What has a password can still be corrected.
    terminal.types("\x1b[A\x1b[A");
    terminal.wait_for("> ATTACH 'nothing://me:secret@there/shop' AS shop;");
    // Ctrl-C drops what was typed, and Ctrl-D only ends the session if there's nothing.
    terminal.types("\x03");
    terminal.wait_for("\n> ");
    assert!(terminal.ends_after("\x04").success());
    assert_eq!(fs::read_to_string(&history).unwrap(), "SELECT 'a\\\\b' AS x,\\n  2 AS y;\nSELECT 1 AS z;\n");
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&history), mode(history.parent().unwrap())), (0o600, 0o700));

    let mut terminal = Terminal::start(&home, 120, &[]);
    terminal.types("\x1b[A\x1b[A");
    terminal.wait_for("> SELECT 'a\\b' AS x,\n  2 AS y;");
    assert!(terminal.enter("").contains(" a\\b     │       2\n"));
    terminal.ends_after("\x04");
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn tab_key() {
    let home = home("tab");
    copy(&home, "SELECT 1 AS id, 2 AS \"total price\", 3 AS \"order\", 4 AS \"bad\u{1b}[2J\"", "data/orders.parquet");
    copy(&home, "SELECT 1 AS id, 'x' AS name", "data/other.csv");
    fs::write(home.join("data/it's.txt"), "").unwrap();
    fs::write(home.join("data/bad\u{1b}[2J.csv"), "").unwrap();
    let mut terminal = Terminal::start(&home, 120, &[]);
    terminal.enter("CREATE VIEW customers AS SELECT 1 AS number; CREATE TEMP TABLE countries AS SELECT 2 AS code;");
    // Each of these starts with an empty line. The last part is what's there after the tab key.
    for (typed, expected) in [
        ("sel\t", "> select"),
        ("SELECT approx_count\t", "> SELECT approx_count_distinct("),
        ("SELECT REGEXP_EXTRACT_\t", "> SELECT REGEXP_EXTRACT_ALL("),
        ("FROM cus\t", "> FROM customers"),
        ("SELECT * FROM c\t", "\ncountries  customers\n> SELECT * FROM c"),
        ("SELECT * FROM 'd\t", "> SELECT * FROM 'data/"),
        ("SELECT * FROM 'data/\t", "\nit's.txt        orders.parquet  other.csv\n> SELECT * FROM 'data/"),
        ("SELECT * FROM 'data/ot\t", "> SELECT * FROM 'data/other.csv'"),
        ("SELECT * FROM read_csv('data/i\t", "> SELECT * FROM read_csv('data/it''s.txt'"),
        // Without quotes, only what we can read, and the quotes come on their own.
        ("SELECT * FROM data/\t", "\norders.parquet  other.csv\n> SELECT * FROM 'data/o"),
        ("SELECT * FROM data/ot\t", "> SELECT * FROM 'data/other.csv'"),
        ("SELECT * FROM d\t", "> SELECT * FROM 'data/"),
        (".read data/ot\t", "> .read data/other.csv"),
        ("SELECT 1 -- sel\t", "> SELECT 1 -- sel"),
        (".ti\t", "> .timing"),
    ] {
        terminal.types(typed);
        terminal.wait_for(expected);
        terminal.types("\x03");
        terminal.wait_for("\n> ");
    }
    // The cursor is before `FROM`. Files are opened once their name is complete.
    for (table, word, completed) in [
        ("'data/orders.parquet'", "tot", "\"total price\""),
        ("'data/orders.parquet' o", "o.tot", "o.\"total price\""),
        ("'data/orders.parquet' o", "o.or", "o.\"order\""),
        ("read_parquet('data/orders.parquet')", "tot", "\"total price\""),
        ("'data/other.csv'", "other.na", "other.name"),
        ("customers, countries", "countries.\t", "countries.code"),
        ("(SELECT 1 AS number) s, customers c", "c.n", "c.number"),
    ] {
        terminal.types(&format!("SELECT  FROM {table}\x01\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C{word}\t"));
        terminal.wait_for(&format!("> SELECT {completed} FROM {table}"));
        terminal.types("\x03");
        terminal.wait_for("\n> ");
    }
    assert!(!terminal.shown().contains("2J"), "{}", terminal.shown());
    terminal.ends_after("\x04");
    fs::remove_dir_all(home).unwrap();
}

/// Terminals send different things for the same keys, mostly on a Mac. There, option with an arrow goes to the next word, and cmd to the end of the line. The `|` is typed after all keys, so it shows
/// where the cursor is.
#[test]
fn moving_and_deleting() {
    let home = home("keys");
    let mut terminal = Terminal::start(&home, 120, &[]);
    terminal.enter("SELECT 1 AS earlier;");
    let [up, down] = ["\x1b[A", "\x1b[B"];
    let mut check = |typed: &str, keys: &str, expected: &str| {
        terminal.types(&format!("{typed}{keys}|"));
        terminal.wait_for(&format!("\n> {expected}"));
        terminal.types("\x03");
        terminal.wait_for("\n> ");
    };
    // Terminal.app, most others, ctrl, and older ones. Some send the last one for cmd, but rustyline takes it for option.
    for left in ["\x1bb", "\x1b[1;3D", "\x1b[1;5D", "\x1b\x1b[D", "\x1b[1;9D"] {
        check("SELECT o.order_date", left, "SELECT o.|order_date");
        check("SELECT o.order_date", &left.repeat(2), "SELECT |o.order_date");
        check("SELECT żółć_1 >= 'x',\r  b", &left.repeat(3), "SELECT |żółć_1 >= 'x',\n  b");
        check("SELECT a", &left.repeat(9), "|SELECT a");
    }
    for right in ["\x1bf", "\x1b[1;3C", "\x1b[1;5C", "\x1b\x1b[C", "\x1b[1;9C"] {
        check("SELECT o.order_date", &format!("\x01{}", right.repeat(2)), "SELECT o|.order_date");
        check("SELECT o.order_date", &format!("\x01{}", right.repeat(3)), "SELECT o.order_date|");
        check("SELECT a,\r  b + c", &format!("{up}\x01{}", right.repeat(3)), "SELECT a,\n  b| + c");
    }
    // Lines are those that somebody sees, and not the whole statement.
    for start in ["\x01", "\x1b[H", "\x1bOH", "\x1b[1~"] {
        check("SELECT a,\r  b + c", start, "SELECT a,\n|  b + c");
        check("SELECT a,\r  b + c", &start.repeat(2), "SELECT a,\n|  b + c");
    }
    for end in ["\x05", "\x1b[F", "\x1bOF", "\x1b[4~"] {
        check("SELECT a,\r  b + c", &format!("{up}\x01{end}"), "SELECT a,|\n  b + c");
        check("SELECT a,\r  b + c", &format!("\x01{}", end.repeat(2)), "SELECT a,\n  b + c|");
    }
    for delete in ["\x1b\x7f", "\x17"] {
        check("SELECT o.order_date", delete, "SELECT o.|");
        check("SELECT o.order_date, ", &delete.repeat(2), "SELECT |");
        // That can be undone.
        check("SELECT o.order_date", &format!("{delete}\x1f"), "SELECT o.order_date|");
    }
    for delete in ["\x1bd", "\x1b[3;3~", "\x1b[3;5~"] {
        check("SELECT o.order_date", &format!("\x01{}", delete.repeat(2)), "|.order_date");
    }
    check("SELECT a,\r  b + c", "\x15", "SELECT a,\n|");
    check("SELECT a,\r  b + c", &format!("{up}\x01\x0b"), "|\n  b + c");
    // Within the statement first, and then to those before it.
    check("SELECT a,\r  b,\r  c", up, "SELECT a,\n  b|,\n  c");
    check("SELECT a,\r  b,\r  c", &up.repeat(3), "SELECT 1 AS earlier;|");
    check("SELECT a,\r  b,\r  c", &format!("{}{}", up.repeat(3), down), "S|ELECT a,\n  b,\n  c");
    check("SELECT a,\r  b,\r  c", &format!("{}{}\x05", up.repeat(2), down), "SELECT a,\n  b,|\n  c");
    terminal.ends_after("\x04");
    fs::remove_dir_all(home).unwrap();
}

/// Ctrl-C stops a statement and those after it, and not the session.
#[test]
fn stopping_a_statement() {
    let home = home("stopping");
    let mut terminal = Terminal::start(&home, 120, &[]);
    terminal.enter("CREATE TABLE t AS SELECT 7 AS a;");
    terminal.types("SELECT count(*) FROM range(1000000000000) r(x) WHERE x % 7 = 3; SELECT 1 AS never;\r");
    terminal.wait_until_it_runs();
    terminal.types("\x03");
    terminal.wait_for("error: the query was cancelled\n> ");
    assert!(terminal.enter("SELECT a FROM t;").contains("       7\n1 row, "));
    assert!(!terminal.shown().contains(" never\n"));
    terminal.ends_after("\x04");
    fs::remove_dir_all(home).unwrap();
}

/// Another signal ends it, and the terminal works as before then.
#[test]
fn ending_at_a_signal() {
    let home = home("signal");
    for sql in ["", "SELECT count(*) FROM range(1000000000000) r(x) WHERE x % 7 = 3;\r"] {
        let mut terminal = Terminal::start(&home, 120, &[]);
        assert!(!terminal.is_usual());
        terminal.types(sql);
        if !sql.is_empty() {
            terminal.wait_until_it_runs();
        }
        terminal.send(libc::SIGTERM);
        assert_eq!(terminal.ends_after("").signal(), Some(libc::SIGTERM));
        assert!(terminal.is_usual());
    }
    fs::remove_dir_all(home).unwrap();
}

/// The prompt isn't a result.
#[test]
fn results_in_a_file() {
    let home = home("output");
    let file = home.join("results.tsv");
    let mut terminal = Terminal::with(&home, 120, &[], |command| {
        command.stdout(fs::File::create(&file).unwrap());
    });
    assert_eq!(terminal.enter("SELECT 1 AS a, 'x' AS b;"), "");
    terminal.ends_after("\x04");
    assert_eq!(fs::read_to_string(&file).unwrap(), "a\tb\n1\tx\n");
    fs::remove_dir_all(home).unwrap();
}

/// A mistake in there is no reason to end a session.
#[test]
fn what_runs_first() {
    let home = home("init");
    fs::create_dir_all(home.join(".config/asmsql")).unwrap();
    fs::write(home.join(".config/asmsql/init.sql"), "CREATE VIEW v AS SELECT 7 AS a; CREATE TABLE").unwrap();
    let mut terminal = Terminal::start(&home, 120, &[]);
    assert!(terminal.shown().contains("\nerror: in "), "{}", terminal.shown());
    assert!(terminal.enter("SELECT 5 AS b;").contains("       5\n"));
    terminal.ends_after("\x04");
    fs::write(home.join(".config/asmsql/init.sql"), "CREATE VIEW v AS SELECT 7 AS a").unwrap();
    let mut terminal = Terminal::start(&home, 120, &[]);
    assert!(terminal.enter("FROM v;").contains("       7\n"));
    terminal.ends_after("\x04");
    fs::remove_dir_all(home).unwrap();
}

/// Statements can also come from a file or another program. Then there's no prompt, and the first error is the end.
#[test]
fn scripts() {
    let home = home("scripts");
    fs::write(home.join("a.sql"), "CREATE VIEW v AS SELECT 7 AS a;\n-- A comment; with a semicolon.\nSELECT a FROM v;\nSELECT a + 1 AS b\nFROM v").unwrap();
    fs::write(home.join("b.sql"), "SELECT 1 AS a; SELECT * FROM nothing; SELECT 2 AS b;").unwrap();
    fs::write(home.join("c.sql"), "SELECT sum(a) AS s FROM '/dev/stdin';").unwrap();
    fs::write(home.join("x.csv"), "a\n1\n2\n").unwrap();
    let asmsql = env!("CARGO_BIN_EXE_asmsql");
    let missing = "error: there is no table `nothing`\n";
    let usage = "usage: asmsql [OPTIONS] [SQL]\nTry `asmsql --help` for more information.\n";
    for (shell, code, out, errors) in [
        ("asmsql < a.sql", 0, "a\n7\n\nb\n8\n", ""),
        ("asmsql -f a.sql", 0, "a\n7\n\nb\n8\n", ""),
        ("cat a.sql | asmsql --no-init", 0, "a\n7\n\nb\n8\n", ""),
        ("asmsql < b.sql", 1, "a\n1\n", missing),
        ("asmsql -f b.sql", 1, "a\n1\n", missing),
        ("echo 'SELECT 1; SELEC 2' | asmsql 2> /dev/null", 1, "", ""),
        ("echo 'CREATE TABLE t AS SELECT 1' | asmsql 2> /dev/null", 1, "", ""),
        // The values can still come from there.
        ("asmsql -f c.sql < x.csv", 0, "s\n3\n", ""),
        ("asmsql < /dev/null", 0, "", ""),
        ("asmsql -f nothing.sql", 1, "", "error: nothing.sql: No such file or directory (os error 2)\n"),
        ("asmsql -f", 2, "", usage),
        ("asmsql -f a.sql 'SELECT 1'", 2, "", usage),
        ("asmsql --timin < a.sql", 2, "", usage),
        ("asmsql SELECT 1", 2, "", usage),
        ("asmsql '-- A comment.\nSELECT 1 AS a'", 0, "a\n1\n", ""),
    ] {
        let output = Command::new("sh").args(["-c", &shell.replace("asmsql", asmsql)]).current_dir(&home).env("HOME", &home).env_remove("XDG_CONFIG_HOME").stdin(Stdio::null()).output().unwrap();
        let [found, found_errors] = [output.stdout, output.stderr].map(|text| String::from_utf8(text).unwrap());
        assert_eq!((output.status.code(), &found[..], &found_errors[..]), (Some(code), out, errors), "{shell}");
    }
    // Only somebody who types has a history.
    assert!(!home.join(".local").exists());
    fs::remove_dir_all(home).unwrap();
}
