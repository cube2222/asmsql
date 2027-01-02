//! Everything with a real server.

use crate::common::{ENCODED, PASSWORD, Postgres, Proxy, ask, connect, open, settings, trips, until, value};
use postgres::{Connection, Error, Event, Format, Parameter, Query, Server, Transaction};
use std::{fs, sync::LazyLock, time::{Duration, Instant}};
use tokio::time::{sleep, timeout};

/// Without TLS.
static SERVER: LazyLock<Option<Postgres>> = LazyLock::new(|| Postgres::start("ssl = off", |_| {}));

/// None of them may have a password in it.
async fn refused(url: &str) -> Error {
    let error = connect(url).await.err().unwrap_or_else(|| panic!("{url} works"));
    let texts = format!("{error} {error:?}");
    assert!(!texts.contains(PASSWORD) && !texts.contains(ENCODED) && !texts.contains("wrong-one"), "{texts}");
    error
}

#[tokio::test]
async fn ways_to_log_in() {
    let Some(server) = &*SERVER else { return };
    for user in ["trusted", "scram", "md5", "plain", "open"] {
        let mut connection = open(&server.url(user)).await;
        assert_eq!(value(&mut connection, "SELECT current_user").await, user);
        connection.close().await;
    }
    for user in ["trusted", "scram"] {
        assert_eq!(value(&mut open(&server.local_url(user)).await, "SELECT current_user || (inet_client_addr() IS NULL)").await, format!("{user}true"));
    }
    for user in ["scram", "md5", "plain"] {
        let Error::Server(error) = refused(&server.url(user).replace(ENCODED, "wrong-one")).await else { panic!() };
        assert_eq!((&error.code[..], error.is_fatal(), error.hint.as_deref()), ("28P01", true, Some("The password came from the URL.")));
        assert_eq!(error.message, format!("password authentication failed for user \"{user}\""));
        let none = refused(&server.url(user).replace(&format!(":{ENCODED}"), "")).await.to_string();
        assert!(none.starts_with("can't log in to PostgreSQL: no password supplied."), "{none}");
    }
    // The server doesn't want them.
    for user in ["encrypted", "nobody"] {
        let Error::Server(error) = refused(&server.url(user)).await else { panic!() };
        assert_eq!(&error.code[..], "28000");
    }
    let Error::Server(error) = refused(&server.url("trusted").replace("/postgres", "/nothing")).await else { panic!() };
    assert_eq!((&error.code[..], &error.message[..]), ("3D000", "database \"nothing\" does not exist"));

    for (user, setting, expected) in [
        ("trusted", "require_auth=scram-sha-256", "doesn't ask for a password, which `require_auth` doesn't allow"),
        ("trusted", "require_auth=!none", "doesn't ask for a password, which"),
        ("plain", "require_auth=md5,scram-sha-256", "asks for a cleartext password, which"),
        ("md5", "require_auth=scram-sha-256", "asks for an MD5 password, which"),
        ("scram", "require_auth=!scram-sha-256", "asks for SCRAM, which"),
        ("scram", "channel_binding=require", "`channel_binding=require` needs SSL"),
        ("trusted", "channel_binding=require", "doesn't support channel binding"),
    ] {
        let error = refused(&format!("{}?{setting}", server.url(user))).await;
        assert!(matches!(&error, Error::Login(text) if text.contains(expected)), "{user}, {setting}: {error}");
    }
    open(&format!("{}?require_auth=scram-sha-256,none", server.url("scram"))).await;
}

#[tokio::test]
async fn what_the_server_knows() {
    let Some(server) = &*SERVER else { return };
    let mut connection = open(&format!("{}?application_name=some%20name&options=-c%20geqo%3Doff%20-c%20statement_timeout%3D5s", server.url("trusted"))).await;
    let parameter = |connection: &Connection, name: &str| connection.session().parameters[name].clone();
    assert!(parameter(&connection, "server_version").starts_with("18"));
    assert_eq!((parameter(&connection, "client_encoding"), parameter(&connection, "in_hot_standby")), ("UTF8".into(), "off".into()));
    assert_eq!(value(&mut connection, "SELECT current_setting('application_name') || current_setting('geqo') || current_setting('statement_timeout')").await, "some nameoff5s");
    // It says so if one of them changes.
    ask(&mut connection, "SET application_name = 'other'").await.unwrap();
    assert_eq!(parameter(&connection, "application_name"), "other");
}

/// Each of these would be another 50 ms if the server was in the next country.
#[tokio::test(flavor = "multi_thread")]
async fn round_trips() {
    let Some(server) = &*SERVER else { return };
    let proxy = Proxy::start(server.port, Duration::from_millis(10)).await;
    let through = |user: &str, mode: &str| server.url(user).replace(&server.port.to_string(), &proxy.port.to_string()) + "?sslmode=" + mode;
    for (user, expected) in [("trusted", 1), ("plain", 2), ("md5", 2), ("scram", 3)] {
        // Asking whether the server can encrypt takes another one.
        for (mode, more) in [("disable", 0), ("prefer", 1)] {
            let connection = open(&through(user, mode)).await;
            assert_eq!(proxy.seen.take(), (1, expected + more), "{user}, {mode}");
            connection.close().await;
            sleep(Duration::from_millis(50)).await;
            proxy.seen.take();
        }
    }
    // Together with a query, and then again when the server is known already. These numbers are in `docs/research/20261230-postgresql.md`.
    for (user, first, later) in [("trusted", 2, 1), ("plain", 2, 1), ("md5", 2, 2), ("scram", 3, 2)] {
        for (mode, more) in [("disable", 0), ("prefer", 1)] {
            let url = format!("{}?sslmode={mode}", server.url(user));
            assert_eq!(trips(&proxy, server.port, &url).await, [(1, first + more), (1, later), (1, later)], "{user}, {mode}");
        }
    }
    let mut connection = open(&through("trusted", "disable")).await;
    proxy.seen.take();
    let queries = ["BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY", "SELECT pg_export_snapshot()", "SELECT oid, relname FROM pg_class", "COMMIT"].map(Query::new);
    connection.send(&queries).unwrap();
    assert_eq!(connection.tables(100 << 20).await.unwrap().len(), 4);
    assert_eq!(proxy.seen.take(), (0, 1));
}

/// What we know about the server isn't true anymore, so it has to be done step by step.
#[tokio::test(flavor = "multi_thread")]
async fn servers_that_change() {
    let Some(postgres) = Postgres::start("ssl = off", |_| {}) else { return };
    let mut control = open(&postgres.local_url("trusted")).await;
    let mut change = async |login: &str| {
        let loaded = "SELECT pg_conf_load_time()::text";
        let before = value(&mut control, loaded).await;
        fs::write(postgres.folder.join("pg_hba.conf"), format!("local all trusted trust\nhost all scram 127.0.0.1/32 {login}\n")).unwrap();
        value(&mut control, "SELECT pg_reload_conf()").await;
        until("the server should read its settings again", async || value(&mut open(&postgres.local_url("trusted")).await, loaded).await != before).await;
    };
    let five = [Query::new("SELECT 5").as_text()];
    let ways = ["trust", "password", "scram-sha-256"];
    for before in ways {
        for after in ways.into_iter().filter(|after| *after != before) {
            let server = Server::new(settings(&postgres.url("scram"))).unwrap();
            for login in [before, after, before] {
                change(login).await;
                let mut connection = server.connect(&five).await.unwrap_or_else(|error| panic!("{before}, {after}: {error}"));
                assert_eq!(connection.tables(1000).await.unwrap()[0].rows, [[Some(b"5".to_vec())]], "{before}, {after}");
            }
        }
    }
    let server = Server::new(settings(&postgres.url("scram"))).unwrap();
    let mut connection = server.connect(&five).await.unwrap();
    connection.tables(1000).await.unwrap();
    change("scram-sha-256").await;
    // The same password has another salt now.
    let set = |password: &str| format!("ALTER USER scram PASSWORD '{password}'");
    ask(&mut open(&postgres.local_url("trusted")).await, &set(PASSWORD)).await.unwrap();
    server.connect(&five).await.unwrap().tables(1000).await.unwrap();
    ask(&mut open(&postgres.local_url("trusted")).await, &set("another")).await.unwrap();
    assert!(matches!(server.connect(&five).await, Err(Error::Server(error)) if error.code == "28P01"));
    // Queries that go out early and take long, with others after them.
    let server = Server::new(settings(&(postgres.url("scram") + "?sslmode=disable"))).unwrap();
    ask(&mut open(&postgres.local_url("trusted")).await, &set(PASSWORD)).await.unwrap();
    for first in ["SELECT 5, pg_sleep(0.5)", "SELECT 5 / (random() * 0)::int, pg_sleep(0.5)", "SELECT 5"] {
        let mut connection = server.connect(&[Query::new(first).as_text()]).await.unwrap();
        connection.send(&[Query::new("SELECT 7").as_text()]).unwrap();
        let result = connection.tables(1000).await;
        assert!(if first.contains('/') { result.is_err() } else { result.unwrap()[0].rows[0][0] == Some(b"5".to_vec()) }, "{first}");
        assert!(!connection.is_idle());
        assert_eq!(connection.tables(1000).await.unwrap()[0].rows, [[Some(b"7".to_vec())]], "{first}");
        assert!(connection.is_idle());
        assert_eq!(value(&mut connection, "SELECT 8").await, "8");
    }
    // Errors of the first queries are like all others.
    let server = Server::new(settings(&postgres.local_url("trusted"))).unwrap();
    for _ in 0..2 {
        let mut connection = server.connect(&[Query::new("SELECT 1 / 0"), Query::new("SELECT 5")]).await.unwrap();
        assert!(matches!(connection.tables(1000).await, Err(Error::Server(error)) if error.code == "22012"));
        assert_eq!(value(&mut connection, "SELECT 1").await, "1");
    }
    assert!(matches!(server.connect(&[Query::new("\0")]).await, Err(Error::Settings(_))));
}

#[tokio::test]
async fn results() {
    let Some(server) = &*SERVER else { return };
    let mut connection = open(&server.url("trusted")).await;
    let parameter = |ty, value| Parameter { ty, format: Format::Binary, value };
    let sql = "SELECT $1 + 1 AS sum, $2 || '!' AS text, $3::numeric(10, 2) AS none, oid FROM pg_class WHERE relname = 'pg_type'";
    let parameters = [parameter(23, Some(&[0, 0, 1, 0][..])), Parameter { ty: 0, format: Format::Text, value: Some("it's $1; '--".as_bytes()) }, parameter(0, None)];
    let queries = [Query::new("BEGIN"), Query { parameters: &parameters, ..Query::new(sql) }, Query::new(""), Query { results: Format::Text, ..Query::new("SELECT 5 AS a, NULL, true") }, Query::new("COMMIT")];
    connection.send(&queries).unwrap();
    let mut events = vec![];
    while !connection.is_idle() {
        events.push(match connection.next().await.unwrap() {
            Event::Columns(columns) => format!("{:?}", columns.iter().map(|column| (&column.name[..], column.ty, column.modifier, column.table, column.number, column.format)).collect::<Vec<_>>()),
            Event::Rows(rows) => format!("{:?}", rows.iter().map(|row| row.unwrap()).collect::<Vec<_>>()),
            Event::Done(tag) => tag,
            Event::Paused => "paused".into(),
            Event::Ready(transaction) => format!("{transaction:?}"),
        });
    }
    assert_eq!(events, [
        "[]", "BEGIN",
        "[(\"sum\", 23, -1, 0, 0, Binary), (\"text\", 25, -1, 0, 0, Binary), (\"none\", 1700, 655366, 0, 0, Binary), (\"oid\", 26, -1, 1259, 1, Binary)]",
        &format!("{:?}", [[Some(&[0u8, 0, 1, 1][..]), Some(b"it's $1; '--!"), None, Some(&[0, 0, 4, 223])]]),
        "SELECT 1", "[]", "", "[(\"a\", 23, -1, 0, 0, Text), (\"?column?\", 25, -1, 0, 0, Text), (\"?column?\", 16, -1, 0, 0, Text)]",
        &format!("{:?}", [[Some(&b"5"[..]), None, Some(b"t")]]), "SELECT 1", "[]", "COMMIT", "None",
    ]);
    // Rows without any columns, and results without any rows.
    connection.send(&[Query::new("SELECT FROM generate_series(1, 3)"), Query::new("SELECT 1 WHERE false")]).unwrap();
    let tables = connection.tables(1000).await.unwrap();
    assert_eq!(tables.iter().map(|table| (table.columns.len(), table.rows.len())).collect::<Vec<_>>(), [(0, 3), (1, 0)]);
    assert!(matches!(connection.send(&[Query::new("SELECT '\0'")]), Err(Error::Settings(_))));
    assert_eq!(value(&mut connection, "SELECT 1").await, "1");
}

#[tokio::test]
async fn errors() {
    let Some(server) = &*SERVER else { return };
    let mut connection = open(&server.url("trusted")).await;
    let Err(Error::Server(error)) = ask(&mut connection, "SELECT 1,\n nothing FROM pg_class").await else { panic!() };
    assert_eq!((&error.severity[..], &error.code[..], &error.message[..], error.position), ("ERROR", "42703", "column \"nothing\" does not exist", Some(12)));
    // What comes after an error in the same transaction is left out, and what's sent later works.
    connection.send(&[Query::new("BEGIN"), Query::new("SELECT 1 / 0"), Query::new("SELECT 2")]).unwrap();
    connection.send(&[Query::new("SELECT 3")]).unwrap();
    connection.send(&[Query::new("ROLLBACK"), Query::new("SELECT 4").as_text()]).unwrap();
    let codes = [connection.tables(1000).await, connection.tables(1000).await].map(|result| match result {
        Err(Error::Server(error)) => error.code,
        _ => panic!(),
    });
    assert_eq!(codes, ["22012", "25P02"]);
    assert_eq!(connection.tables(1000).await.unwrap()[1].rows, [[Some(b"4".to_vec())]]);
    // One that comes after some of the rows.
    connection.send(&[Query::new("SELECT 1 / (100000 - n) FROM generate_series(1, 200000) AS s(n)")]).unwrap();
    let mut count = 0;
    let error = loop {
        match connection.next().await {
            Ok(Event::Rows(rows)) => count += rows.len(),
            Ok(_) => {}
            Err(error) => break error,
        }
    };
    assert!(matches!(&error, Error::Server(error) if error.code == "22012") && (1..100_000).contains(&count) && !connection.is_over(), "{count}: {error}");
    assert!(matches!(connection.next().await, Ok(Event::Ready(Transaction::None))));

    // Details, hints and where it was, also for something that's only a note.
    let table = "CREATE TEMP TABLE t (a int CONSTRAINT positive CHECK (a > 0))";
    ask(&mut connection, table).await.unwrap();
    let Err(Error::Server(error)) = ask(&mut connection, "INSERT INTO t VALUES (-5)").await else { panic!() };
    assert_eq!((error.table.as_deref(), error.constraint.as_deref(), error.detail.as_deref()), (Some("t"), Some("positive"), Some("Failing row contains (-5).")));
    assert!(error.to_string().ends_with("(23514)\nDetail: Failing row contains (-5)."), "{error}");
    connection.notices();
    ask(&mut connection, "DO $$ BEGIN RAISE NOTICE 'some %', 'note' USING HINT = 'read it'; END $$").await.unwrap();
    let [notice] = &connection.notices()[..] else { panic!() };
    assert_eq!((&notice.severity[..], &notice.message[..], notice.hint.as_deref()), ("NOTICE", "some note", Some("read it")));
    assert!(notice.context.is_some() && connection.notices().is_empty());
    // If there are very many of them, only the last ones stay.
    ask(&mut connection, "DO $$ BEGIN FOR i IN 1..50000 LOOP RAISE NOTICE '%', i; END LOOP; END $$").await.unwrap();
    let last: Vec<String> = connection.notices().into_iter().map(|notice| notice.message).collect();
    assert!(last.len() <= 20 && last.last().unwrap() == "50000", "{last:?}");

    let Err(Error::Broken(text)) = ask(&mut connection, "COPY (SELECT 1) TO STDOUT").await else { panic!() };
    assert!(text.contains("wants to copy") && connection.is_over());
    assert!(matches!(connection.next().await, Err(Error::Lost(_))));
}

/// All of a large result comes in the right order, in buffers that aren't larger than they should be.
#[tokio::test(flavor = "multi_thread")]
async fn many_rows() {
    let Some(server) = &*SERVER else { return };
    for url in [server.url("trusted"), server.local_url("trusted")] {
        let mut connection = open(&url).await;
        connection.send(&[Query::new("SELECT n, repeat('x', n % 100) FROM generate_series(1, 1000000) AS s(n)")]).unwrap();
        let (mut last, mut buffers, mut bytes) = (0, 0, 0);
        loop {
            match connection.next().await.unwrap() {
                Event::Rows(rows) => {
                    (buffers, bytes) = (buffers + 1, bytes + rows.bytes().len());
                    assert_eq!(rows.memory(), 256 << 10);
                    let mut count = 0;
                    for row in rows.iter() {
                        let row = row.unwrap();
                        last += 1;
                        count += 1;
                        assert_eq!((row[0].unwrap(), row[1].unwrap().len()), (&(last as i32).to_be_bytes()[..], last % 100));
                    }
                    assert_eq!(count, rows.len());
                }
                Event::Done(tag) => assert_eq!(tag, "SELECT 1000000"),
                Event::Ready(_) => break,
                _ => {}
            }
        }
        assert_eq!(last, 1_000_000);
        // Nearly all of them are full, unless something else keeps the machine busy.
        assert!(buffers < 3 * bytes.div_ceil(256 << 10), "{buffers} buffers for {bytes} bytes");
    }
}

/// If nobody takes the rows, the server has to wait.
#[tokio::test(flavor = "multi_thread")]
async fn slow_readers() {
    let Some(server) = &*SERVER else { return };
    let mut connection = open(&server.local_url("trusted")).await;
    let id = value(&mut connection, "SELECT pg_backend_pid()").await;
    connection.send(&[Query::new("SELECT repeat('x', 1000) FROM generate_series(1, 300000)")]).unwrap();
    while !matches!(connection.next().await.unwrap(), Event::Rows(_)) {}
    let mut other = open(&server.url("trusted")).await;
    let waits = format!("SELECT coalesce(wait_event, 'none') FROM pg_stat_activity WHERE pid = {id}");
    until("the server should wait for us", async || value(&mut other, &waits).await == "ClientWrite").await;
    let mut count = 0;
    while let event = connection.next().await.unwrap() && !matches!(event, Event::Ready(_)) {
        if let Event::Rows(rows) = event {
            count += rows.len();
        }
    }
    assert!(count > 299_000, "{count}");
}

/// The first rows come long before the last ones.
#[tokio::test]
async fn rows_that_come_slowly() {
    let Some(server) = &*SERVER else { return };
    let mut connection = open(&server.url("trusted")).await;
    // The server only sends something once it has 8 KB.
    connection.send(&[Query::new("SELECT repeat('x', 10000), CASE WHEN n = 4 THEN pg_sleep(3) END FROM generate_series(1, 6) AS s(n)")]).unwrap();
    let start = Instant::now();
    let mut counts = vec![];
    while !connection.is_idle() {
        if let Event::Rows(rows) = connection.next().await.unwrap() {
            counts.push((rows.len(), start.elapsed().as_secs() >= 3));
        }
    }
    let of = |late: bool| counts.iter().filter(|(_, is_late)| *is_late == late).map(|(count, _)| count).sum::<usize>();
    assert!((2..=3).contains(&of(false)) && of(false) + of(true) == 6, "{counts:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn large_rows() {
    let Some(server) = &*SERVER else { return };
    let mut connection = open(&server.url("trusted")).await;
    connection.send(&[Query::new("SELECT n, repeat('x', n) FROM unnest(ARRAY[1, 100, 262144, 300000, 5, 50000000, 7, 262100, 8]) AS u(n)")]).unwrap();
    let tables = connection.tables(100 << 20).await.unwrap();
    let lens: Vec<usize> = tables[0].rows.iter().map(|row| row[1].as_ref().unwrap().len()).collect();
    assert_eq!(lens, [1, 100, 262144, 300000, 5, 50000000, 7, 262100, 8]);

    connection.set_longest_row(1 << 20);
    connection.send(&[Query::new("SELECT 1, repeat('x', 2000000)")]).unwrap();
    assert!(matches!(connection.tables(100 << 20).await, Err(Error::TooLarge { bytes: 2_000_019, limit: 1_048_576 })));
    assert!(connection.is_over());
    let mut connection = open(&server.url("trusted")).await;
    connection.send(&[Query::new("SELECT generate_series(1, 1000000)")]).unwrap();
    assert!(matches!(connection.tables(1 << 20).await, Err(Error::TooLarge { .. })) && connection.is_over());
}

/// The server can't take more queries before somebody reads its results, and we have to do both at the same time.
#[tokio::test(flavor = "multi_thread")]
async fn both_directions() {
    let Some(server) = &*SERVER else { return };
    for url in [server.url("trusted"), server.local_url("trusted")] {
        let mut connection = open(&url).await;
        let long = vec![b'x'; 1 << 20];
        let parameters = [Parameter { ty: 25, format: Format::Text, value: Some(&long) }];
        connection.send(&[Query { parameters: &parameters, ..Query::new("SELECT $1 || 'y'") }; 100]).unwrap();
        // This can only send a part of it, because nobody takes the results yet.
        timeout(Duration::from_secs(20), connection.flush()).await.unwrap();
        let tables = timeout(Duration::from_secs(60), connection.tables(200 << 20)).await.unwrap().unwrap();
        assert!(tables.len() == 100 && tables.iter().all(|table| table.rows[0][0].as_ref().unwrap().len() == (1 << 20) + 1));
    }
}

#[tokio::test]
async fn pausing() {
    let Some(server) = &*SERVER else { return };
    let mut connection = open(&server.url("trusted")).await;
    connection.send(&[Query::new("BEGIN"), Query { most: 3, ..Query::new("SELECT generate_series(1, 7)") }]).unwrap();
    let mut events = vec![];
    for most in [2, 0] {
        while !connection.is_idle() {
            match connection.next().await.unwrap() {
                Event::Rows(rows) => events.push(rows.len().to_string()),
                Event::Paused => events.push("paused".into()),
                Event::Done(tag) => events.push(tag),
                _ => {}
            }
        }
        connection.more(most);
    }
    assert_eq!(events, ["BEGIN", "3", "paused", "2", "paused"]);
    let rest = async {
        let mut count = 0;
        loop {
            match connection.next().await.unwrap() {
                Event::Rows(rows) => count += rows.len(),
                Event::Done(tag) => assert_eq!(tag, "SELECT 2"),
                Event::Ready(transaction) => return (count, transaction),
                _ => panic!(),
            }
        }
    };
    assert_eq!(rest.await, (2, Transaction::Open));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling() {
    let Some(server) = &*SERVER else { return };
    for url in [server.url("scram"), server.local_url("trusted")] {
        let mut connection = open(&url).await;
        let canceller = connection.canceller();
        // The key is as good as a password for this.
        assert!(format!("{canceller:?}").contains("(secret)"));
        connection.send(&[Query::new("SELECT pg_sleep(60)")]).unwrap();
        // Nothing gets lost if somebody stops waiting.
        for _ in 0..3 {
            let waited = timeout(Duration::from_millis(50), async { while !matches!(connection.next().await.unwrap(), Event::Done(_)) {} }).await;
            assert!(waited.is_err());
        }
        let start = Instant::now();
        canceller.cancel().await.unwrap();
        let Err(Error::Server(error)) = connection.tables(1000).await else { panic!() };
        assert!(error.is_cancelled() && !error.is_fatal() && start.elapsed() < Duration::from_secs(10), "{error}");
        assert_eq!(value(&mut connection, "SELECT 1").await, "1");
        // Without anything to cancel, nothing happens.
        canceller.cancel().await.unwrap();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(value(&mut connection, "SELECT 2").await, "2");
    }
    // Everything that was thrown away while waiting comes later.
    let mut connection = open(&server.url("trusted")).await;
    connection.send(&[Query::new("SELECT repeat('x', 1000) FROM generate_series(1, 20000)")]).unwrap();
    let mut count = 0;
    while !connection.is_idle() {
        if let Ok(Event::Rows(rows)) = timeout(Duration::from_micros(300), connection.next()).await.map_or(Ok(Event::Paused), |event| event) {
            count += rows.len();
        }
    }
    assert_eq!(count, 20_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn broken_connections() {
    let Some(server) = &*SERVER else { return };
    let mut other = open(&server.url("trusted")).await;
    let mut connection = open(&server.url("trusted")).await;
    let id = value(&mut connection, "SELECT pg_backend_pid()").await;
    connection.send(&[Query::new("SELECT pg_sleep(60)")]).unwrap();
    connection.flush().await;
    assert_eq!(value(&mut other, &format!("SELECT pg_terminate_backend({id}, 10000)")).await, "t");
    // It says why.
    let Err(Error::Server(error)) = connection.tables(1000).await else { panic!() };
    assert!(error.is_fatal() && error.code == "57P01" && connection.is_over(), "{error}");
    assert!(matches!(connection.next().await, Err(Error::Lost(_))));

    // Also if we send something after that, and before we have read it.
    let mut connection = open(&server.url("trusted")).await;
    let id = value(&mut connection, "SELECT pg_backend_pid()").await;
    assert_eq!(value(&mut other, &format!("SELECT pg_terminate_backend({id}, 10000)")).await, "t");
    connection.send(&[Query::new("SELECT 1")]).unwrap();
    assert!(matches!(connection.tables(1000).await, Err(Error::Server(error)) if error.code == "57P01"));

    // Once a connection is closed or dropped, the server doesn't go on.
    let count = "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'left'";
    let left = format!("{}?application_name=left", server.url("trusted"));
    let (closed, mut dropped) = (open(&left).await, open(&left).await);
    dropped.send(&[Query::new("SELECT repeat('x', 1000) FROM generate_series(1, 100000000)")]).unwrap();
    dropped.next().await.unwrap();
    assert_eq!(value(&mut other, count).await, "2");
    closed.close().await;
    drop(dropped);
    until("the server should notice it", async || value(&mut other, count).await == "0").await;
}

#[tokio::test]
async fn several_hosts() {
    let Some(server) = &*SERVER else { return };
    // Nobody listens on port 1.
    let hosts = |settings: &str| format!("postgres://trusted@127.0.0.1:1,127.0.0.1:{}/postgres?{settings}", server.port);
    assert_eq!(value(&mut open(&hosts("")).await, "SELECT 1").await, "1");
    for wanted in ["any", "read-write", "primary", "prefer-standby"] {
        open(&hosts(&format!("target_session_attrs={wanted}"))).await;
    }
    for wanted in ["read-only", "standby"] {
        let error = refused(&hosts(&format!("target_session_attrs={wanted}"))).await;
        let text = error.to_string();
        assert!(matches!(error, Error::NotConnected(_)) && text.contains("`127.0.0.1` on port 1: Connection refused") && text.contains(&format!("on port {}: doesn't match", server.port)), "{text}");
    }
    let read_only = hosts("options=-c%20default_transaction_read_only%3Don&target_session_attrs=");
    open(&(read_only.clone() + "read-only")).await;
    refused(&(read_only.clone() + "read-write")).await;
    open(&(read_only + "primary")).await;
    // If the password is wrong, others aren't tried.
    let both = format!("postgres://scram:wrong-one@127.0.0.1:{0},127.0.0.1:{0}/postgres?load_balance_hosts=random", server.port);
    let logged = || server.log().matches("password authentication failed for user \"scram\"").count();
    let before = logged();
    assert!(matches!(refused(&both).await, Error::Server(_)));
    assert_eq!(logged(), before + 1);
}

/// Somebody who never answers.
#[tokio::test]
async fn patience() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("postgres://x@localhost:{}/x?connect_timeout=1", listener.local_addr().unwrap().port());
    let start = Instant::now();
    let error = refused(&url).await.to_string();
    assert!(error.contains("no answer within 1 s") && start.elapsed() < Duration::from_secs(5), "{error}");
    let missing = refused("postgres://x@/x?host=/nowhere").await.to_string();
    assert!(missing.contains("`/nowhere/.s.PGSQL.5432`: No such file"), "{missing}");
}
