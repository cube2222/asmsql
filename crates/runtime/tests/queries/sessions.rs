//! Sessions: several scripts, each of which can use what those before it have made.

use crate::common::{Directory, make_engine};
use crate::scripts::{engine, results_in};
use extension::{BoxFuture, FileFormat, GivenOption, Names, NewTable, OpenFile, Opener, Storage, Table, WrongOption};
use parquet::{ParquetFormat, ParquetOptions};
use runtime::{Cancel, Engine, Init, Options, Session};
use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}},
    thread,
    time::Duration,
};

/// Runs scripts after each other, with what each of them returns, or the last part of its error.
fn check(session: &mut Session, scripts: &[(&str, &[&str], Option<&str>)]) {
    for (sql, expected, error) in scripts {
        let (found, failed) = results_in(session, sql);
        assert_eq!(found, *expected, "{sql}: {failed:?}");
        assert!(failed.is_some() == error.is_some() && failed.iter().zip(*error).all(|(failed, error)| failed.ends_with(error)), "{sql}: {failed:?}");
    }
}

/// If a statement fails, those before it count, and nothing of the others is left.
#[test]
fn names_after_errors() {
    let engine = engine();
    check(&mut engine.session(), &[
        ("CREATE VIEW v AS SELECT 1 AS a; CREATE TEMP TABLE x AS SELECT 2 AS a", &[], None),
        ("SELECT v.a, x.a AS b FROM v, x", &["a b: 1 2"], None),
        ("CREATE VIEW one AS SELECT 3 AS a; SELECT nothing FROM one; CREATE VIEW two AS SELECT 4 AS a", &[], Some("there is no column `nothing`")),
        ("FROM one", &["a: 3"], None),
        ("FROM two", &[], Some("there is no table `two`")),
        // Nothing of it runs if there's a mistake in the syntax.
        ("CREATE VIEW two AS SELECT 4 AS a; SELECT FROM WHERE", &[], Some("Expected an expression, found: FROM at Line: 1, Column: 47")),
        ("FROM two", &[], Some("there is no table `two`")),
        // Several views are only checked together, but those before the one with the mistake are still there.
        ("CREATE VIEW c AS SELECT 5 AS a; CREATE VIEW d AS SELECT a + 1 AS a FROM c; CREATE VIEW e AS SELECT nothing FROM d; CREATE VIEW f AS SELECT * FROM e", &[], Some("in the view `e`: there is no column `nothing`")),
        ("SELECT c.a, d.a AS b FROM c, d", &["a b: 5 6"], None),
        ("FROM e", &[], Some("there is no table `e`")),
        ("FROM f", &[], Some("there is no table `f`")),
        // What couldn't be replaced stays, and so does what couldn't be dropped.
        ("CREATE OR REPLACE VIEW v AS SELECT nothing FROM t", &[], Some("in the view `v`: there is no column `nothing`")),
        ("CREATE OR REPLACE TEMP TABLE x AS SELECT 1 // 0 AS a", &[], Some("divided by 0")),
        ("SELECT 1 // 0; DROP VIEW v; DROP TABLE x", &[], Some("divided by 0")),
        ("SELECT v.a, x.a AS b FROM v, x", &["a b: 1 2"], None),
        ("DROP VIEW v; DROP TABLE x; SELECT 1 // 0", &[], Some("divided by 0")),
        ("FROM v", &[], Some("there is no table `v`")),
        ("FROM x", &[], Some("there is no table `x`")),
        ("CREATE VIEW x AS SELECT 7 AS a; CREATE TEMP TABLE v AS SELECT 8 AS a; SELECT v.a, x.a AS b FROM v, x", &["a b: 8 7"], None),
        ("CREATE VIEW x AS SELECT 7 AS a", &[], Some("a second view called `x`. `CREATE OR REPLACE VIEW` replaces the first one")),
        ("CREATE TEMP TABLE x AS SELECT 7 AS a", &[], Some("a view and a table that are both called `x`")),
    ]);
    // Another session knows nothing of that.
    check(&mut engine.session(), &[("FROM x", &[], Some("there is no table `x`"))]);
}

/// All tables are temporary, so a session doesn't ask for that word. A single call does, because a table would be gone right after it.
#[test]
fn tables_without_temp() {
    let engine = engine();
    check(&mut engine.session(), &[
        ("CREATE TABLE x AS SELECT 1 AS a; FROM x", &["a: 1"], None),
        ("SHOW TABLES", &["name kind: x temporary table, t table, u table"], None),
        ("CREATE TABLE IF NOT EXISTS x AS SELECT 2 AS a; CREATE TEMP TABLE IF NOT EXISTS x AS SELECT 2 AS a; FROM x", &["a: 1"], None),
        ("CREATE OR REPLACE TABLE x (b) AS SELECT 3; FROM x", &["b: 3"], None),
        ("DROP TABLE x; FROM x", &[], Some("there is no table `x`")),
        ("CREATE TABLE x (a INTEGER)", &[], Some("Its rows and types come from a query, as in `CREATE TEMP TABLE x AS SELECT ...`")),
    ]);
    let (found, error) = results_in(&mut engine.single_call(), "CREATE TABLE x AS SELECT 1 AS a; FROM x");
    assert!(found.is_empty() && error.as_ref().is_some_and(|error| error.contains("nothing is stored after the last statement")), "{error:?}");
}

/// Everything in a statement needs a place of its own, and views that were written in the same one, but in other scripts, would share theirs.
#[test]
fn places_of_views() {
    let engine = engine();
    let mut session = engine.session();
    for name in ["a", "b", "c", "d", "e", "f"] {
        let number = name.as_bytes()[0] - b'a';
        check(&mut session, &[(&format!("CREATE VIEW {name} AS SELECT (SELECT {number}) AS n, random() AS r UNION ALL SELECT (SELECT max(a) + {number} FROM t), 2"), &[], None)]);
    }
    let sum = "SELECT (SELECT sum(n) FROM a) AS a, (SELECT sum(n) FROM b) AS b, (SELECT sum(n) FROM e) AS e, (SELECT sum(n) FROM f) AS f";
    check(&mut session, &[
        (sum, &["a b e f: 3 5 11 13"], None),
        ("SELECT count(DISTINCT r) AS n FROM (FROM a UNION ALL FROM b UNION ALL FROM c UNION ALL FROM d UNION ALL FROM e UNION ALL FROM f UNION ALL SELECT (SELECT 1), random())", &["n: 8"], None),
    ]);
}

/// A syntax tree can be too deep for the stack of a thread, and a view keeps its own for longer than the script that made it.
#[test]
fn views_with_long_conditions() {
    let engine = engine();
    let conditions = (0..50_000).map(|number| format!("a = {}", 2 * number)).collect::<Vec<_>>().join(" OR ");
    let mut session = engine.session();
    check(&mut session, &[
        (&format!("CREATE VIEW v AS SELECT a FROM t WHERE {conditions}"), &[], None),
        ("FROM v", &["a: 2"], None),
        (&format!("CREATE OR REPLACE VIEW v AS SELECT a + 1 AS a FROM t WHERE {conditions}"), &[], None),
        ("FROM v; DROP VIEW v; SELECT 1 AS a", &["a: 3", "a: 1"], None),
        (&format!("CREATE VIEW v AS SELECT a FROM t WHERE {conditions}; CREATE VIEW w AS FROM v"), &[], None),
    ]);
}

#[test]
fn showing_tables() {
    let engine = engine();
    check(&mut engine.session(), &[
        ("SHOW TABLES", &["name kind: t table, u table"], None),
        (
            "CREATE VIEW \"Orders of 2026\" AS SELECT 1 AS a; CREATE VIEW Small AS SELECT 2 AS a; CREATE TEMP TABLE \"select\" AS SELECT 3 AS a; CREATE TEMP TABLE sort AS SELECT 4 AS a; CREATE TEMP TABLE \"order\" AS SELECT 5 AS a; SHOW TABLES",
            &["name kind: \"Orders of 2026\" view, Small view, order temporary table, \"select\" temporary table, sort temporary table, t table, u table"],
            None,
        ),
        ("SELECT * FROM \"Orders of 2026\", Small, \"select\", sort, order WHERE sort.a = 4", &["a a a a a: 1 2 3 4 5"], None),
        ("DROP VIEW small; show tables;", &["name kind: \"Orders of 2026\" view, order temporary table, \"select\" temporary table, sort temporary table, t table, u table"], None),
        ("SHOW TABLES FROM x", &[], Some("`SHOW TABLES` of `x`, because nothing was attached with that name")),
        ("SHOW DATABASES", &[], Some("`SHOW` of anything but `TABLES`")),
    ]);
}

/// Parquet with another name, which counts how often a file is opened.
struct Counting<T>(T, Arc<AtomicUsize>);

impl FileFormat for Counting<ParquetFormat> {
    fn names(&self) -> &'static Names {
        &Names { name: "counted", endings: &["counted"], can_be_compressed: false, functions: &["read_counted"], options: &[] }
    }

    fn recognizes(&self, _: &[u8]) -> bool {
        false
    }

    fn check(&self, _: &[GivenOption]) -> Result<(), WrongOption> {
        Ok(())
    }

    fn opener(&self, table: &NewTable) -> Arc<dyn Opener> {
        Arc::new(Counting(self.0.opener(table), self.1.clone()))
    }
}

impl Opener for Counting<Arc<dyn Opener>> {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<extension::Result<OpenFile>> {
        self.1.fetch_add(1, Relaxed);
        self.0.clone().open(file)
    }

    fn knows_columns(&self) -> bool {
        self.0.knows_columns()
    }

    fn table(self: Arc<Self>, files: Vec<OpenFile>, like: Option<Arc<dyn Table>>) -> BoxFuture<extension::Result<Arc<dyn Table>>> {
        self.0.clone().table(files, like)
    }

    fn more(&self, files: Vec<OpenFile>, first: &dyn Table, reads: &BTreeSet<usize>) -> extension::Result<Option<Arc<dyn Table>>> {
        self.0.more(files, first, reads)
    }
}

/// An engine that counts, and a folder for its files.
struct Files {
    engine: Engine,
    opened: Arc<AtomicUsize>,
    folder: Directory,
}

/// A file that was changed this recently could change again without getting another time.
const TOO_RECENT: Duration = Duration::from_millis(2100);

impl Files {
    fn new(name: &str, kept_files: usize) -> Files {
        let opened = Arc::<AtomicUsize>::default();
        let engine = make_engine(Options { threads: 2, kept_files, ..Default::default() }).with_format(Counting(ParquetFormat { options: ParquetOptions::default() }, opened.clone()));
        Files { engine, opened, folder: Directory::new(name) }
    }

    /// A file with these numbers, which takes the place of the one before.
    fn write(&self, name: &str, numbers: std::ops::Range<usize>) {
        let (new, path) = (self.folder.0.join("new.parquet"), self.folder.0.join(name));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        self.engine.query(&format!("COPY (SELECT x AS a FROM generate_series({}, {}) AS s(x)) TO '{}'", numbers.start, numbers.end - 1, new.display())).unwrap();
        fs::rename(new, path).unwrap();
    }

    /// The result of a query, and how many files it has opened. `~` stands for the folder.
    fn run(&self, session: &mut Session, sql: &str) -> (String, usize) {
        self.opened.store(0, Relaxed);
        let (mut found, error) = results_in(session, &sql.replace('~', &self.folder.0.display().to_string()));
        assert_eq!(error, None, "{sql}");
        (found.pop().unwrap(), self.opened.load(Relaxed))
    }
}

fn modified(path: &Path) -> std::time::SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

#[test]
fn files_are_opened_again_if_they_have_changed() {
    let files = Files::new("session-files", 1 << 30);
    (0..40).for_each(|number| files.write(&format!("all/{number:02}.counted"), number * 10..number * 10 + 10));
    let mut session = files.engine.session();
    let mut run = |sql: &str| files.run(&mut session, sql);
    let sum = "SELECT sum(a) AS n FROM '~/all/*.counted'";
    // They were only just written.
    assert_eq!([run(sum), run(sum)], [("n: 79800".to_string(), 40), ("n: 79800".to_string(), 40)]);
    thread::sleep(TOO_RECENT);
    assert_eq!([run(sum), run(sum)], [("n: 79800".to_string(), 40), ("n: 79800".to_string(), 0)]);
    // Other tables with the same files, and ways that don't need all of them.
    for (sql, expected) in [
        ("SELECT sum(a) AS n FROM '~/all/3?.counted'", "n: 34950"),
        ("SELECT sum(a) AS n FROM '~/all/07.counted'", "n: 745"),
        ("SELECT max(a) AS n FROM '~/all/*.counted' WHERE filename LIKE '%/0_.counted'", "n: 99"),
        ("SELECT count(*) AS n FROM (SELECT a FROM '~/all/*.counted' WHERE a >= 0 LIMIT 250)", "n: 250"),
        ("SELECT count(*) AS n FROM '~/all/*.counted' AS x JOIN '~/all/1?.counted' AS y USING (a)", "n: 100"),
        ("DESCRIBE '~/all/*.counted'", "column_name column_type: a BIGINT"),
    ] {
        assert_eq!(run(sql), (expected.into(), 0), "{sql}");
    }
    // But not if they're read in another way.
    assert_eq!(run("SELECT sum(a) AS n FROM read_counted('~/all/07.counted', union_by_name = true)"), ("n: 745".into(), 1));

    // One more, one that has changed, and one that's gone.
    files.write("all/40.counted", 0..1);
    files.write("all/00.counted", 1000..1002);
    fs::remove_file(files.folder.0.join("all/39.counted")).unwrap();
    let changed = (79800 - 45 - 3945 + 2001).to_string();
    assert_eq!(run(sum), (format!("n: {changed}"), 2));

    // Another file with the same name, size and time. Without writing anything into it, only its number says that it's another one.
    let (path, other) = (files.folder.0.join("all/05.counted"), files.folder.0.join("other.counted"));
    files.write("other.counted", 60..70);
    fs::File::open(&other).unwrap().set_modified(modified(&path)).unwrap();
    thread::sleep(TOO_RECENT);
    assert_eq!(run(sum), (format!("n: {changed}"), 2));
    assert_eq!(run(sum), (format!("n: {changed}"), 0));
    assert_eq!((fs::metadata(&path).unwrap().len(), modified(&path)), (fs::metadata(&other).unwrap().len(), modified(&other)));
    fs::rename(&other, &path).unwrap();
    assert_eq!(run(sum), (format!("n: {}", 79800 - 45 - 3945 + 2001 - 545 + 645), 1));

    // Within a script, nothing changes, unless it writes files itself.
    assert_eq!(run("SELECT count(*) AS n FROM '~/all/0?.counted'; SELECT count(*) AS n FROM '~/all/0?.counted'"), ("n: 92".into(), 1));
}

/// Another thread can open files before a script needs them, and knows what the session has made. It never asks anything of another machine, and leaves pipes alone.
#[test]
fn opening_files_beside_a_session() {
    let files = Files::new("beside", 1 << 30);
    (0..3).for_each(|i| files.write(&format!("{i}.counted"), i..i + 5));
    thread::sleep(TOO_RECENT);
    let pipe = files.folder.0.join("pipe.counted");
    assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    // Whoever asks for something there has to connect first.
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let url = format!("http://{}/x.counted", server.local_addr().unwrap());
    let mut session = files.engine.session();
    session.start(&Init { name: "init.sql".into(), sql: format!("CREATE VIEW far AS SELECT 1 AS a UNION ALL FROM '{url}'") }).unwrap();
    session.run("CREATE VIEW v AS SELECT 1 AS \"b c\"; CREATE TABLE t AS SELECT 1 AS x, 2 AS y", &Cancel::new(), |_| {}).unwrap();

    let beside = session.beside();
    assert_eq!(beside.tables(), ["far", "t", "v"]);
    let columns = |table: &str| thread::scope(|scope| scope.spawn(|| beside.columns(&table.replace('~', &files.folder.0.display().to_string()), &Cancel::new())).join().unwrap());
    for (table, expected) in [("v", &["b c"][..]), ("T", &["x", "y"]), ("range(5) AS r(z)", &["z"]), ("'~/?.counted'", &["a"]), ("read_counted('~/0.counted')", &["a"])] {
        assert_eq!(columns(table).as_deref(), Some(&expected.iter().map(|name| name.to_string()).collect::<Vec<_>>()[..]), "{table}");
    }
    for table in ["far", &format!("'{url}'"), &format!("read_counted(['~/0.counted', '{url}'])"), "'s3://bucket/x.counted'", "'/dev/stdin'", "'~/pipe.counted'", "nothing", "'nothing.counted'", "(SELECT"] {
        assert_eq!(columns(table), None, "{table}");
    }
    assert_eq!(server.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    // All of them are open already.
    let (result, opened) = files.run(&mut session, "SELECT sum(a) FROM '~/?.counted' WHERE a < 100");
    assert_eq!((result.contains("45"), opened), (true, 0), "{result}");
}

/// If there isn't enough room, what was used longest ago goes first.
#[test]
fn kept_files_have_a_limit() {
    // Each of them takes between 1 and 3 KB.
    let files = Files::new("session-limit", 60_000);
    for folder in ["a", "b", "c"] {
        (0..10).for_each(|number| files.write(&format!("{folder}/{number}.counted"), 0..10));
    }
    files.write("many/0.counted", 0..10);
    (1..100).for_each(|number| assert!(fs::copy(files.folder.0.join("many/0.counted"), files.folder.0.join(format!("many/{number}.counted"))).unwrap() > 0));
    thread::sleep(TOO_RECENT);
    let mut session = files.engine.session();
    let mut run = |folder: &str| files.run(&mut session, &format!("SELECT count(*) AS n FROM '~/{folder}/*.counted'"));
    assert_eq!(["a", "b", "a", "b"].map(&mut run), [10, 10, 0, 0].map(|opened| ("n: 100".to_string(), opened)));
    // That's far too much, so most of them are opened each time, but nothing is ever wrong.
    for _ in 0..2 {
        let (found, opened) = run("many");
        assert!(found == "n: 1000" && opened > 50, "{found}, {opened}");
    }
    assert_eq!(run("a"), ("n: 100".into(), 10));
    assert_eq!(run("a"), ("n: 100".into(), 0));
    // Without any room, it's as before.
    let files = Files { engine: make_engine(Options::default()).with_format(Counting(ParquetFormat { options: ParquetOptions::default() }, files.opened.clone())), ..files };
    for _ in 0..2 {
        files.opened.store(0, Relaxed);
        files.engine.query(&format!("SELECT count(*) FROM '{}/a/*.counted'", files.folder.0.display())).unwrap();
        assert_eq!(files.opened.load(Relaxed), 10);
    }
}

/// They take memory for as long as they are there.
#[test]
fn memory_of_temporary_tables() {
    let engine = make_engine(Options { threads: 2, query_memory: 100 << 20, ..Default::default() });
    let mut session = engine.session();
    // Each of them takes 24 MB.
    let table = |name: &str| format!("CREATE OR REPLACE TEMP TABLE {name} AS SELECT x, x + 1 AS y FROM generate_series(1, 1500000) AS s (x)");
    let count = ("SELECT count(*) AS n FROM generate_series(1, 5)", &["n: 5"][..], None);
    for _ in 0..5 {
        check(&mut session, &[(&table("a"), &[], None), count]);
    }
    let error = ["b", "c", "d", "e"].into_iter().find_map(|name| results_in(&mut session, &table(name)).1).unwrap();
    assert!(error.contains("memory"), "{error}");
    // What was there before still is.
    check(&mut session, &[("SELECT sum(y - x) AS n FROM a", &["n: 1500000"], None), ("DROP TABLE a; DROP TABLE b", &[], None), (&table("f"), &[], None), count]);
}
