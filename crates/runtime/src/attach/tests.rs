//! A source that writes down what it's asked for. Its tables have the numbers from 0 on in a column `a`, and as many parts as their name says. Its queries are such a number as well, and then
//! `changing` if it returns something else each time, or `twins` for two columns with the same name.

use crate::{
    Cancel, Engine, Init, Options, Session, Zone,
    formats::tests::{FromServer, NUMBERS, rows_of, with_lines},
};
use extension::{Asked, BoxFuture, Error, GivenOption, Listed, NeededFiles, ReadWith, Reading, Result, Schema, Setting, Source, SourceKind, SourceNames, Table, Type, WrongOption};
use std::{
    fs,
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering::SeqCst}},
    time::Duration,
};
use tokio::{sync::Barrier, time::timeout};

#[derive(Clone, Default)]
struct Server {
    /// What has happened, in order.
    log: Arc<Mutex<Vec<String>>>,
    /// How many tables are open.
    open: Arc<AtomicUsize>,
    /// If set, each `open` waits until so many others have started as well.
    at_once: Option<Arc<Barrier>>,
    takes_no_queries: bool,
}

struct Attached(Server, String);

struct OnServer(Arc<FromServer>, Server, String);

impl Drop for OnServer {
    fn drop(&mut self) {
        self.1.open.fetch_sub(1, SeqCst);
    }
}

impl Table for OnServer {
    fn schema(&self) -> Schema {
        if self.2.contains("twins") { Schema::unknown([("a".to_string(), Type::Int64), ("a".to_string(), Type::Int64)]) } else { self.0.schema() }
    }

    fn is_repeatable(&self) -> bool {
        !self.2.contains("changing")
    }

    fn read<'s>(self: Arc<Self>, needed: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        if !self.is_repeatable() {
            self.1.log("read".into());
        }
        self.0.clone().read(needed, with)
    }
}

impl Server {
    fn log(&self, what: String) {
        self.log.lock().unwrap().push(what);
    }

    /// What has happened since the last time.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    fn engine(&self) -> Engine {
        with_lines(Options { threads: 2, time_zone: Zone::named("Europe/Warsaw").unwrap(), ..Options::default() }).with_source(self.clone())
    }
}

impl SourceKind for Server {
    fn names(&self) -> &'static SourceNames {
        const NAMES: SourceNames = SourceNames { schemes: &["server", "srv"], options: &[("connections", &["threads"]), ("schema", &[])], query: Some("server_query") };
        if self.takes_no_queries { &SourceNames { query: None, ..NAMES } } else { &NAMES }
    }

    fn check(&self, options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        let wrong = options.iter().position(|option| option.name == "connections" && !matches!(option.setting, Setting::Number(1..)));
        wrong.map_or(Ok(()), |number| Err(WrongOption { number, why: "There has to be at least one".into() }))
    }

    fn attach(&self, url: &str, options: &[GivenOption]) -> Result<Arc<dyn Source>> {
        self.log(format!("attach {url}{}", options.iter().map(|option| format!(" {}={:?}", option.name, option.setting)).collect::<String>()));
        Ok(Arc::new(Attached(self.clone(), url.rsplit('/').next().unwrap_or_default().into())))
    }
}

impl Source for Attached {
    fn open(self: Arc<Self>, asked: Vec<Asked>, zone: Zone) -> BoxFuture<Result<Vec<Arc<dyn Table>>>> {
        Box::pin(async move {
            let Attached(server, name) = &*self;
            let all: Vec<String> = asked.iter().map(|asked| match asked { Asked::Table(name) => name.join("/"), Asked::Query(query) => format!("({query})") }).collect();
            server.log(format!("{name}: open {}{}", all.join(", "), if zone == Zone::named("Europe/Warsaw").unwrap() { "" } else { " in another zone" }));
            if let Some(barrier) = &server.at_once {
                timeout(Duration::from_secs(20), barrier.wait()).await.expect("the other one opens at the same time");
            }
            let table = |asked: &Asked| {
                let (last, more) = match asked {
                    Asked::Table(name) => (&name.last().expect("it has a name")[..], ""),
                    Asked::Query(query) => query.split_once(char::is_whitespace).unwrap_or((query, "")),
                };
                let (parts, fails) = last.trim_start_matches("fails_").parse().map(|parts| (parts, last.starts_with("fails_").then_some(1))).map_err(|_| Error::Unreadable(format!("there's no table `{last}`")))?;
                server.open.fetch_add(1, SeqCst);
                Ok(Arc::new(OnServer(Arc::new(FromServer { parts, fails, ..FromServer::default() }), server.clone(), more.into())) as _)
            };
            asked.iter().map(table).collect()
        })
    }

    fn tables(self: Arc<Self>) -> BoxFuture<Result<Vec<Listed>>> {
        Box::pin(async move {
            self.0.log(format!("{}: list", self.1));
            if self.1 == "away" {
                return Err(Error::Unreadable("nobody answers".into()));
            }
            let all = [("public", "2", "table"), ("public", "orders", "view"), ("Main", "order", "table"), ("public", "a\"b", "table")];
            Ok(all.map(|(schema, name, kind)| Listed { name: vec![schema.into(), name.into()], kind }).into())
        })
    }

    fn finish(self: Arc<Self>) -> BoxFuture<()> {
        Box::pin(async move {
            // It still runs on the runtime of the engine.
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.0.log(format!("{}: finish, {} open", self.1, self.0.open.load(SeqCst)));
        })
    }
}

const ATTACH: &str = "ATTACH 'server://me:secret@there/one' AS one; ";

/// The first value of the last result, or the error.
fn run(engine: &Engine, sql: &str) -> std::result::Result<String, String> {
    run_in(&mut engine.single_call(), sql)
}

fn run_in(session: &mut Session, sql: &str) -> std::result::Result<String, String> {
    let mut last = String::new();
    let first = |result: crate::QueryResult| last = result.rows.iter().next().map_or("nothing".into(), |mut row| row.next().unwrap().map_or("NULL".into(), |value| value.to_string()));
    session.run(sql, &Cancel::new(), first).map(|()| last).map_err(|error| error.to_string())
}

#[test]
fn tables_of_a_source() {
    let server = Server::default();
    let engine = server.engine();
    let sum = |rows: usize| (rows * (rows - 1) / 2).to_string();
    // Names are in lowercase, unless they are in quotes.
    assert_eq!(run(&engine, &format!("{ATTACH}SELECT sum(a) FROM one.public.\"3\"")), Ok(sum(3 * NUMBERS)));
    assert_eq!(server.take(), ["attach server://me:secret@there/one", "one: open public/3", "one: finish, 0 open"]);
    // Without another name, a table is called by its last part. All tables of a statement are opened together, each of them once, also those of views.
    let sql = "CREATE VIEW v AS SELECT a FROM ONE.\"Main\".\"2\" WHERE a < 10; SELECT count(*) FROM v JOIN one.b.\"1\" ON v.a = \"1\".a JOIN one.\"Main\".\"2\" AS other ON other.a = v.a";
    assert_eq!(run(&engine, &format!("{ATTACH}{sql}")), Ok("10".into()));
    let log = server.take();
    let mut opened: Vec<&str> = log[log.len() - 2].strip_prefix("one: open ").unwrap().split(", ").collect();
    opened.sort();
    assert_eq!((opened, &log[log.len() - 1][..]), (vec!["Main/2", "b/1"], "one: finish, 0 open"));
    // Each statement opens its own ones, and what was attached lasts until the last of them.
    assert_eq!(run(&engine, &format!("{ATTACH}SELECT max(a) FROM one.\"1\"; DESCRIBE one.\"2\"; SELECT count(*) FROM (SELECT a FROM one.\"2\" LIMIT 7)")), Ok("7".into()));
    assert_eq!(server.take()[1..], ["one: open 1", "one: open 2", "one: open 2", "one: finish, 0 open"]);
    // Nobody needs it, so it doesn't connect.
    assert_eq!(run(&engine, &format!("{ATTACH}SELECT 5")), Ok("5".into()));
    assert_eq!(server.take(), ["attach server://me:secret@there/one", "one: finish, 0 open"]);
}

#[test]
fn together_with_files_and_other_sources() {
    let folder = std::env::temp_dir().join(format!("attach-test-{}", std::process::id()));
    for part in 0..3 {
        fs::create_dir_all(folder.join(format!("part={part}"))).unwrap();
        fs::write(folder.join(format!("part={part}/x.csv")), format!("b\n{part}\n{}\n", part + 10)).unwrap();
    }
    let server = Server { at_once: Some(Arc::new(Barrier::new(2))), ..Server::default() };
    let two = format!("{ATTACH}ATTACH 'srv://there/two' AS two (THREADS 4, schema 'x', READ_ONLY, TYPE srv); ");
    assert_eq!(run(&server.engine(), &format!("{two}SELECT count(*) FROM one.\"1\" AS x JOIN two.\"2\" AS y ON x.a = y.a")), Ok(NUMBERS.to_string()));
    let log = server.take();
    assert_eq!(log[1], "attach srv://there/two connections=Number(4) schema=Text(\"x\")");
    let mut opened = log[2..4].to_vec();
    opened.sort();
    assert_eq!(opened, ["one: open 1", "two: open 2"]);
    // A filter about folders is planned before the files are opened, and that needs the columns of all tables.
    let server = Server::default();
    let files = format!("'{}/*/*.csv'", folder.display());
    assert_eq!(run(&server.engine(), &format!("{ATTACH}SELECT sum(a) FROM {files} JOIN one.\"1\" ON a = b WHERE part = 2")), Ok("14".into()));
    assert_eq!(run(&server.engine(), &format!("{ATTACH}SELECT sum(a) FROM {files} JOIN one.\"1\" ON a = b")), Ok("36".into()));
    assert_eq!(server.take().iter().filter(|line| line.contains("open 1")).count(), 2);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn what_goes_wrong() {
    let server = Server::default();
    let engine = server.engine();
    let with_error = |sql: &str| run(&engine, sql).unwrap_err();
    // The source is always finished, and passwords never show up.
    assert_eq!(with_error(&format!("{ATTACH}SELECT * FROM one.nothing")), "there's no table `nothing`");
    assert_eq!(server.take().last().unwrap(), "one: finish, 0 open");
    assert_eq!(with_error(&format!("{ATTACH}SELECT sum(a) FROM one.fails_5")), "the server is gone");
    assert_eq!(server.take().last().unwrap(), "one: finish, 0 open");
    assert_eq!(with_error(&format!("{ATTACH}SELECT b FROM one.\"1\"")), with_error(&format!("{ATTACH}SELECT b FROM (SELECT a FROM one.\"1\")")));
    assert_eq!(server.take().last().unwrap(), "one: finish, 0 open");
    for (sql, expected) in [
        ("ATTACH 'other://me:secret@x' AS o", "`ATTACH` of this kind of URL. There's `server://`, `srv://`"),
        ("ATTACH 'me:secret' AS o", "`ATTACH` of anything but a URL. There's `server://`, `srv://`"),
        ("ATTACH 'server://x' AS o (CONNECTIONS 0)", "this value for `connections` of `ATTACH`. There has to be at least one"),
        ("ATTACH 'server://x' AS o (SPEED 1)", "the option `speed` of `ATTACH`. There are connections, schema, read_only, type"),
        ("ATTACH 'server://x' AS o (THREADS 1, CONNECTIONS 2)", "`ATTACH` with `connections` twice"),
        ("ATTACH 'server://x' AS o (READ_ONLY false)", "writing to something that was attached"),
        ("ATTACH 'server://x' AS o (TYPE other)", "this `TYPE` of `ATTACH`, because its URL is of another one"),
        ("ATTACH 'server://x' AS o; ATTACH 'server://y' AS O", "`ATTACH` with the same name twice. `DETACH` makes room for another one"),
        ("ATTACH 'server://x'", "`ATTACH` without `AS` after the URL. It's written as `ATTACH 'postgres://...' AS shop`"),
    ] {
        assert_eq!(with_error(&format!("{sql}; SELECT 1")), format!("not supported: {expected}"), "{sql}");
    }
    assert!(Engine::new(Options::default()).query("SELECT * FROM one.\"1\"").is_err());
    // That's a file, although something has the same name. Without quotes, it's a table.
    server.take();
    assert!(with_error(&format!("{ATTACH}SELECT * FROM 'one.csv'")).contains("one.csv"));
    assert_eq!(server.take().len(), 2);
    assert_eq!(with_error(&format!("{ATTACH}SELECT * FROM one.csv")), "there's no table `csv`");
    assert_eq!(rows_of(&engine, "SELECT 1"), [[Some("1".to_string())]]);
}

/// What's attached before everything else only opens something once a query needs it, also with views of it.
#[test]
fn before_everything_else() {
    let server = Server::default();
    let views = "CREATE VIEW few AS SELECT a FROM one.\"2\" WHERE a < 10; CREATE VIEW wrong AS SELECT b FROM one.\"1\"; CREATE VIEW both AS SELECT * FROM few, wrong";
    let engine = server.engine();
    let with = |init: &str, sql: &str| {
        let mut session = engine.session();
        session.start(&Init { name: "init.sql".into(), sql: init.into() }).map_err(|error| error.to_string())?;
        run_in(&mut session, sql)
    };
    let run = |sql: &str| with(&format!("{ATTACH}{views}"), sql);
    let opened = || server.take().into_iter().filter(|line| line.contains(": open")).collect::<Vec<_>>();
    assert_eq!(run("SELECT 5"), Ok("5".into()));
    assert_eq!(server.take(), ["attach server://me:secret@there/one", "one: finish, 0 open"]);
    assert_eq!(run("SELECT count(*) FROM few"), Ok("10".into()));
    assert_eq!(opened(), ["one: open 2"]);
    assert_eq!(run("SELECT count(*) FROM one.\"3\" WHERE a < 7"), Ok("7".into()));
    // Errors say where the mistake is, but only if it's there.
    for (sql, expected) in [
        ("SELECT * FROM wrong", "in the view `wrong` of init.sql: there is no column `b`"),
        ("SELECT * FROM both", "in the view `both` of init.sql or one that it uses: there is no column `b`"),
        ("CREATE TEMP TABLE t AS SELECT * FROM wrong", "in the view `wrong` of init.sql: there is no column `b`"),
        ("CREATE VIEW v AS SELECT * FROM wrong", "in the view `v` or one that it uses: there is no column `b`"),
        ("SELECT nope FROM few", "there is no column `nope`"),
        ("ATTACH 'server://x' AS one", "not supported: `ATTACH` with the same name twice. `DETACH` makes room for another one"),
    ] {
        assert_eq!(run(sql), Err(expected.into()), "{sql}");
    }
    for (init, expected) in [
        ("ATTACH 'other://me:secret@x' AS one", "not supported: `ATTACH` of this kind of URL. There's `server://`, `srv://`"),
        ("ATTACH \"server://me:secret@x\" AS one", "not supported: `ATTACH` without single quotes around the URL. Double quotes are for names. It's written as `ATTACH 'postgres://...' AS shop`"),
    ] {
        assert_eq!(with(init, "SELECT 5"), Err(format!("in init.sql: {expected}")));
    }
}

/// `server_query('one', '...')` sends a whole query there.
#[test]
fn queries_for_a_source() {
    let server = Server::default();
    let engine = server.engine();
    let run = |sql: &str| run(&engine, &format!("{ATTACH}{sql}"));
    let asked = || server.take().into_iter().filter_map(|line| line.strip_prefix("one: open ").map(String::from).or(Some(line).filter(|line| line == "read"))).collect::<Vec<_>>();
    assert_eq!(run("SELECT sum(a) FROM server_query('one', '2')"), Ok((NUMBERS * (2 * NUMBERS - 1)).to_string()));
    assert_eq!(asked(), ["(2)"]);
    // It's called like the function if it has no other name, and the text stays as it is.
    for sql in [
        "SELECT max(server_query.a) FROM Server_Query('ONE', '1') WHERE server_query.a < 8",
        "SELECT max(q.b) FROM server_query('one', '1') AS q(b) WHERE b < 8",
        "CREATE TEMP TABLE t AS SELECT * FROM server_query('one', '1') WHERE a < 8; SELECT max(a) FROM t",
        "SELECT max(a) FROM (SELECT a FROM server_query('o' || 'ne', '1') ORDER BY a LIMIT 8)",
    ] {
        assert_eq!((run(sql), asked()), (Ok("7".into()), vec!["(1)".to_string()]), "{sql}");
    }
    // Making a view only asks for its columns.
    assert_eq!(run("CREATE VIEW v AS SELECT * FROM server_query('one', '1 changing'); SELECT max(a) FROM v WHERE a < 8"), Ok("7".into()));
    assert_eq!(asked(), ["(1 changing)", "(1 changing)", "read"]);
    for (text, sent) in [("'1 it''s \"A\".b) (C; -- x'", "1 it's \"A\".b) (C; -- x"), ("$$1 it's 'B'$$", "1 it's 'B'"), ("'1\n  LIMIT 5'", "1\n  LIMIT 5")] {
        assert_eq!(run(&format!("SELECT count(*) FROM server_query('one', {text})")), Ok(NUMBERS.to_string()));
        assert_eq!(asked(), [format!("({sent})")]);
    }
    assert!(run("DESCRIBE SELECT * FROM server_query('one', '1')").is_ok());
    // Everything of a statement is opened together. The same query is there once for each place, but the same table only once.
    server.take();
    let join = "JOIN server_query('one', '1') AS y ON x.a = y.a JOIN server_query('one', '1') AS z ON x.a = z.a JOIN one.\"2\" AS t ON t.a = x.a";
    assert_eq!(run(&format!("SELECT count(*) FROM one.\"2\" AS x {join}")), Ok(NUMBERS.to_string()));
    let opened = asked();
    let mut opened: Vec<&str> = opened[0].split(", ").collect();
    opened.sort();
    assert_eq!(opened, ["(1)", "(1)", "2"]);
    // If it returns something else each time, each place only reads it once, also if the statement needs its rows twice. Views and names from `WITH` are a single place.
    let changing = "SELECT * FROM server_query('one', '1 changing')";
    for (sql, times) in [
        (format!("WITH q AS ({changing}) SELECT count(*) FROM q AS x JOIN q AS y ON x.a = y.a + 1 WHERE x.a < 9"), 1),
        (format!("WITH q AS ({changing}) SELECT count(*) FROM q WHERE a < (SELECT avg(a) FROM q WHERE a < 16)"), 1),
        (format!("CREATE VIEW v AS {changing}; SELECT count(*) FROM v AS x JOIN v AS y ON x.a = y.a WHERE x.a < 8"), 1),
        (format!("SELECT count(*) FROM ({changing}) AS x JOIN ({changing}) AS y ON x.a = y.a WHERE x.a < 8"), 2),
    ] {
        assert_eq!(run(&sql), Ok("8".into()), "{sql}");
        let asked = asked()[sql.starts_with("CREATE VIEW") as usize..].to_vec();
        assert_eq!(asked[0], vec!["(1 changing)"; times].join(", "), "{sql}");
        assert_eq!(asked[1..], vec!["read"; times], "{sql}");
    }
    // Two columns can have the same name. As in a subquery, it's the first of them.
    assert_eq!(run("SELECT count(*) FROM (SELECT * FROM server_query('one', '1 twins'))"), Ok(NUMBERS.to_string()));
    assert_eq!(run("SELECT x + y FROM server_query('one', '1 twins') AS t(x, y) ORDER BY 1 DESC LIMIT 1"), Ok((2 * NUMBERS - 2).to_string()));
    assert_eq!(run("SELECT max(a) FROM server_query('one', '1 twins')"), Ok((NUMBERS - 1).to_string()));
    for (sql, expected) in [
        ("SELECT * FROM server_query('two', '1')", "not supported: `server_query` for `two`, because nothing was attached with that name"),
        ("SELECT * FROM server_query('one')", "not supported: `server_query` without exactly two constant texts, as in `server_query('shop', 'SELECT 1')`: the name of something that was attached, and a query for it"),
        ("SELECT * FROM (SELECT 'x' AS s), server_query('one', s)", "not supported: `server_query` without exactly two constant texts, as in `server_query('shop', 'SELECT 1')`: the name of something that was attached, and a query for it"),
        ("SELECT * FROM server_query('one', 'nothing')", "there's no table `nothing`"),
        ("SELECT sum(a) FROM server_query('one', 'fails_3')", "the server is gone"),
    ] {
        assert_eq!(run(sql), Err(expected.into()), "{sql}");
    }
    // Only its own function is taken, and any other one is as if nothing was attached.
    for sql in ["SELECT * FROM other_query('one', '1')", "SELECT * FROM jsonb_path_query('[1, 2]')"] {
        assert_eq!(run(sql).unwrap_err(), Engine::new(Options::default()).query(sql).unwrap_err().to_string(), "{sql}");
    }
    let of_paths = "(SELECT '[1, 2, 3]'::JSON AS items) AS t, jsonb_path_query(items, '$[*]') AS item";
    assert_eq!(run(&format!("SELECT count(*) FROM server_query('one', '1') AS x JOIN (SELECT item::INTEGER AS item FROM {of_paths}) AS y ON x.a = y.item")), Ok("3".into()));
    let without = Server { takes_no_queries: true, ..Server::default() }.engine();
    let sql = "SELECT * FROM server_query('one', '1')";
    assert_eq!(self::run(&without, &format!("{ATTACH}{sql}")).unwrap_err(), Engine::new(Options::default()).query(sql).unwrap_err().to_string());
}

/// Whatever is wrong with an `ATTACH`, the error only shows names of options.
#[test]
fn passwords_stay_secret() {
    let engine = Server::default().engine();
    for (sql, expected) in [
        ("ATTACH \"server://me:secret@x/shop\" AS o", "`ATTACH` without single quotes around the URL. Double quotes are for names. It's written as `ATTACH 'postgres://...' AS shop`"),
        ("ATTACH server://me:secret@x/shop AS o", "`ATTACH` without a URL in single quotes. It's written as `ATTACH 'postgres://...' AS shop`"),
        ("ATTACH secret", "`ATTACH` without a URL in single quotes. It's written as `ATTACH 'postgres://...' AS shop`"),
        ("ATTACH 'a' AS 'server://me:secret@x'", "`ATTACH` without a name after `AS`. It's written as `ATTACH 'postgres://...' AS shop`"),
        ("ATTACH 'a' AS o.secret", "`ATTACH` without a name after `AS`. It's written as `ATTACH 'postgres://...' AS shop`"),
        ("ATTACH 'a' 'server://me:secret@x'", "`ATTACH` without `AS` after the URL. It's written as `ATTACH 'postgres://...' AS shop`"),
        ("ATTACH 'a' AS o 'secret'", "`ATTACH` with something else after it. Maybe there's no semicolon in between"),
        ("ATTACH 'a' AS o ('secret')", "`ATTACH` with an option that has no name"),
        ("ATTACH 'a' AS o (schema -'secret')", "this value for `schema` of `ATTACH`. It has to be a constant"),
        ("ATTACH 'a' AS o (schema 'x' 'secret')", "`ATTACH` without `,` or `)` after the option `schema`"),
        ("ATTACH 'a:secret' AS o", "`ATTACH` of anything but a URL. There's `server://`, `srv://`"),
        ("ATTACH 'secret://x' AS o", "`ATTACH` of this kind of URL. There's `server://`, `srv://`"),
        ("ATTACH 'server://x' AS o (TYPE 'secret')", "this `TYPE` of `ATTACH`, because its URL is of another one"),
        ("ATTACH 'server://x' AS o (READ_ONLY 'secret')", "writing to something that was attached"),
        ("ATTACH 'server://x' AS o (CONNECTIONS 'secret')", "this value for `connections` of `ATTACH`. There has to be at least one"),
        ("ATTACH 'server://x' AS \"a secret\"; ATTACH 'server://x' AS \"a secret\"", "`ATTACH` with the same name twice. `DETACH` makes room for another one"),
        // Without a semicolon, it belongs to the statement before.
        ("SELECT 1\nATTACH 'server://me:secret@x' AS o", "`ATTACH` within another statement. Maybe there's no semicolon before it"),
        ("SELECT * FROM x.csv ATTACH DATABASE \"server://me:secret@x\" AS o", "`ATTACH` within another statement. Maybe there's no semicolon before it"),
        ("CREATE VIEW v AS SELECT 1 ATTACH 'server://me:secret@x' AS o", "`ATTACH` within another statement. Maybe there's no semicolon before it"),
        ("ATTACH 'server://x' AS a ATTACH 'server://me:secret@x' AS b", "`ATTACH` within another statement. Maybe there's no semicolon before it"),
        ("EXPLAIN ATTACH 'server://me:secret@x' AS o", "`ATTACH` within another statement. Maybe there's no semicolon before it"),
    ] {
        assert_eq!(run(&engine, sql).unwrap_err(), format!("not supported: {expected}"), "{sql}");
    }
    for sql in [
        "'server://me:secret@x'",
        "\"server://me:secret@x\"",
        "ATTACH 'server://me:secret@x AS o",
        "ATTACH \"server://me:secret@x AS o",
        "ATTACH 'server://me:secret@x AS o; SELECT 'a'",
        "ATTACH 'a' AS o (schema 'secret",
        "ATTACH server://me:$secret$@x",
        "ATTACH server://from/my-secret.csv 'a",
        "ATTACH server://me:secret@from/* AS o",
    ] {
        let error = run(&engine, sql).unwrap_err();
        assert!(!error.contains("secret"), "{sql}: {error}");
    }
}

/// `one.public.orders` is also called `public.orders`, as in PostgreSQL.
#[test]
fn columns_with_the_whole_name_of_their_table() {
    let engine = Server::default().engine();
    let run = |sql: &str| run(&engine, &format!("{ATTACH}{sql}"));
    for sql in [
        "SELECT max(one.public.\"2\".a) FROM one.public.\"2\" WHERE PUBLIC.\"2\".a < 8 AND \"2\".a < 9",
        "SELECT public.\"1\".* FROM one.public.\"1\" WHERE public.\"1\".a < 8 ORDER BY public.\"1\".a DESC LIMIT 1",
        "SELECT count(*) - 1 FROM one.public.\"1\" JOIN one.other.\"2\" ON public.\"1\".a = other.\"2\".a WHERE other.\"2\".a < 8",
        "SELECT (SELECT max(t.a) FROM one.\"2\" AS t WHERE t.a < public.\"1\".a) FROM one.public.\"1\" WHERE a = 8",
    ] {
        assert_eq!(run(sql), Ok("7".into()), "{sql}");
    }
    // Not if it's called something else.
    assert!(run("SELECT public.\"1\".a FROM one.public.\"1\" AS x").unwrap_err().contains("there is no column"));
}

/// Whoever cancels a statement doesn't have to wait for its source for long.
#[test]
fn cancelling() {
    let server = Server::default();
    let engine = server.engine();
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(engine.run_all(&format!("{ATTACH}SELECT sum(a) FROM one.\"1000\""), &cancel, |_| {}).is_err());
    assert_eq!(server.take().last().unwrap(), "one: finish, 0 open");
}

/// What's attached stays for all scripts of a session, until somebody detaches it.
#[test]
fn in_a_session() {
    let server = Server::default();
    let engine = server.engine();
    let mut session = engine.session();
    assert_eq!(run_in(&mut session, ATTACH), Ok("".into()));
    assert_eq!(run_in(&mut session, "SELECT count(*) FROM one.\"2\" WHERE a < 5"), Ok("5".into()));
    assert!(run_in(&mut session, "SELECT nope FROM one.\"2\"").is_err());
    assert!(run_in(&mut session, "SELECT a FROM one.fails_3").is_err());
    assert_eq!(run_in(&mut session, "CREATE VIEW v AS SELECT a FROM one.\"2\"; CREATE TEMP TABLE few AS SELECT a FROM v WHERE a < 3"), Ok("".into()));
    assert_eq!(server.take(), ["attach server://me:secret@there/one", "one: open 2", "one: open 2", "one: open fails_3", "one: open 2", "one: open 2"]);
    assert_eq!(run_in(&mut session, "DETACH ONE"), Ok("".into()));
    assert_eq!(server.take(), ["one: finish, 0 open"]);
    assert_eq!(run_in(&mut session, "SELECT count(*) FROM few"), Ok("3".into()));
    assert_eq!(run_in(&mut session, "SELECT count(*) FROM v"), Err("there is no table `one.2`".into()));
    for (sql, expected) in [
        ("DETACH one", "not supported: `DETACH` of `one`, because nothing was attached with that name"),
        ("DETACH DATABASE IF EXISTS one; SELECT a FROM one.\"2\"", "there is no table `one.2`"),
        // If one statement fails, nothing after it was done.
        ("ATTACH 'server://x/one' AS one; SELECT 1 // 0; ATTACH 'server://x/two' AS two", "divided by 0"),
        ("DETACH two", "nothing was attached with that name"),
    ] {
        let error = run_in(&mut session, sql).unwrap_err();
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert_eq!(server.take(), ["attach server://x/one"]);
    // The view is about whatever has that name.
    assert_eq!(run_in(&mut session, "SELECT min(a) FROM v; DETACH one; ATTACH 'server://x/other' AS one; SELECT min(a) FROM v"), Ok("0".into()));
    assert_eq!(server.take(), ["one: open 2", "one: finish, 0 open", "attach server://x/other", "other: open 2"]);
    // Nobody has to wait for a statement that was cancelled, and the session goes on.
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(session.run("SELECT sum(a) FROM v", &cancel, |_| {}).is_err());
    assert_eq!(run_in(&mut session, "SELECT min(a) FROM v"), Ok("0".into()));
    server.take();
    drop(session);
    assert_eq!(server.take(), ["other: finish, 0 open"]);
}

#[test]
fn showing_tables() {
    let server = Server::default();
    let engine = server.engine();
    let mut session = engine.session();
    let mut rows = |sql: &str| {
        let result = session.query_with(sql, &Cancel::new()).map_err(|error| error.to_string())?;
        assert_eq!(result.names, ["name", "kind"]);
        Ok::<_, String>(result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect::<Vec<_>>().join(": ")).collect::<Vec<_>>())
    };
    let tables = ["one.public.\"2\": table", "one.public.orders: view", "one.\"Main\".order: table", "one.public.\"a\"\"b\": table"];
    assert_eq!(rows(&format!("{ATTACH}SHOW TABLES")).unwrap(), tables);
    let away = ["away: can't be read: nobody answers"];
    assert_eq!(rows("ATTACH 'server://x/away' AS away; CREATE VIEW v AS SELECT 1 AS a; SHOW TABLES").unwrap(), [&["v: view"][..], &away, &tables].concat());
    assert_eq!(rows("SHOW TABLES FROM one").unwrap(), tables);
    assert_eq!(rows("SHOW TABLES FROM away").unwrap_err(), "nobody answers");
    assert_eq!(rows("SHOW TABLES FROM two").unwrap_err(), "not supported: `SHOW TABLES` of `two`, because nothing was attached with that name");
}
