//! Files from servers on the web, which can do very different things if they are asked for a part of a file.

use crate::{common::*, web_server::{WAYS, WebServer}};
use runtime::{Options, QueryResult};
use std::time::Instant;

/// Files of all kinds, larger and smaller than what's read at first. They're also in the folder.
fn setup(name: &str) -> (Directory, WebServer) {
    let directory = Directory::new(name);
    let root = directory.0.display().to_string();
    let table = |rows: usize| format!("SELECT range AS a, hash(range) AS h, 'text ' || hash(range * 7) AS s, range % 5 AS few FROM range({rows})");
    duckdb(&format!(
        "COPY ({large}) TO '{root}/large.parquet' (FORMAT parquet, ROW_GROUP_SIZE 20000); COPY ({small}) TO '{root}/small.parquet' (FORMAT parquet);
        COPY ({large}) TO '{root}/large.csv' (FORMAT csv, HEADER); COPY ({small}) TO '{root}/small.csv' (FORMAT csv, HEADER);
        COPY ({large}) TO '{root}/large.json' (FORMAT json); COPY ({large}) TO '{root}/large.csv.gz' (FORMAT csv, HEADER, COMPRESSION gzip); COPY ({small}) TO '{root}/small.json.zst' (FORMAT json, COMPRESSION zstd);",
        large = table(100_000), small = table(1000)
    ));
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(&directory.0).unwrap().map(|file| file.unwrap().path()).map(|path| (path.file_name().unwrap().display().to_string(), std::fs::read(path).unwrap())).collect();
    files.extend(["parquet", "csv", "json"].map(|kind| (format!("without-ending-{kind}"), std::fs::read(directory.0.join(format!("large.{kind}"))).unwrap())));
    files.extend(["year=2024", "year=2025"].map(|folder| (format!("{folder}/x y.parquet"), std::fs::read(directory.0.join("small.parquet")).unwrap())));
    files.push(("empty.csv".into(), vec![]));
    (directory, WebServer::start(files))
}

fn shown(result: &QueryResult) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect();
    rows.sort();
    rows
}

#[test]
fn all_kinds_of_servers() {
    let (directory, server) = setup("web-servers");
    let root = directory.0.display().to_string();
    let queries = ["SELECT count(*), sum(a), max(s), min(h) FROM t", "SELECT a, s FROM t WHERE a % 499 = 7", "SELECT few, count(*) FROM t WHERE a > 100 GROUP BY few", "SELECT * FROM t ORDER BY h LIMIT 5", "SELECT count(*) FROM t x JOIN t y ON x.a = y.a + 1"];
    for file in ["large.parquet", "small.parquet", "large.csv", "small.csv", "large.json", "large.csv.gz", "small.json.zst"] {
        let local: Vec<_> = queries.iter().map(|sql| shown(&engine().query(&sql.replace("FROM t", &format!("FROM '{root}/{file}'")).replace("JOIN t", &format!("JOIN '{root}/{file}'"))).unwrap())).collect();
        for way in WAYS {
            for (sql, expected) in queries.iter().zip(&local) {
                let url = format!("{}/{way}/{file}", server.url);
                let sql = sql.replace("FROM t", &format!("FROM '{url}'")).replace("JOIN t", &format!("JOIN '{url}'"));
                let result = engine().query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
                assert!(shown(&result) == *expected, "{sql}");
            }
        }
    }
}

/// Small files take a single request, and of large ones, only what's needed is read.
#[test]
fn few_requests() {
    let (_directory, server) = setup("web-requests");
    let run = |sql: &str| {
        engine().query(&sql.replace('~', &server.url)).unwrap();
        server.take_requests()
    };
    let last = Some("bytes=-524288".to_string());
    assert_eq!(run("SELECT sum(a) FROM '~/good/small.parquet'"), [("/good/small.parquet".to_string(), last.clone())]);
    assert_eq!(run("SELECT sum(a) FROM '~/good/small.csv'"), [("/good/small.csv".to_string(), Some("bytes=0-1048575".into()))]);
    assert_eq!(run("SELECT sum(a) FROM '~/whole/large.parquet'"), [("/whole/large.parquet".to_string(), last.clone())]);
    // From then on, it asks at the right place.
    let moved = run("SELECT max(s) FROM '~/moved/large.parquet'");
    assert_eq!(moved[..2], [("/moved/large.parquet".to_string(), last.clone()), ("/good/large.parquet".to_string(), last)]);
    assert!(moved[2..].iter().all(|(path, _)| path == "/good/large.parquet"), "{moved:?}");
    let read = |requests: &[(String, Option<String>)]| -> usize {
        let len = |range: &str| { let (start, end) = range.strip_prefix("bytes=").unwrap().split_once('-').unwrap(); end.parse::<usize>().unwrap() + 1 - start.parse::<usize>().unwrap() };
        requests[1..].iter().map(|(_, range)| len(range.as_ref().unwrap())).sum()
    };
    let one_group = read(&run("SELECT max(s) FROM '~/good/large.parquet' WHERE a < 100"));
    assert!(one_group < server.size("large.parquet") / 4, "{one_group}");
    // In a session, each script asks whether it's still the same file, if the server says something about that. Otherwise, it's read again.
    let (lasting, last) = (engine(), Some("bytes=-524288".to_string()));
    let mut session = lasting.session();
    let mut run = |sql: &str| {
        session.query_with(&sql.replace('~', &server.url), &runtime::Cancel::new()).unwrap();
        server.take_requests().into_iter().map(|(_, range)| range).collect::<Vec<_>>()
    };
    for (way, is_known) in [("good", true), ("date", true), ("nothing", false)] {
        let sql = format!("SELECT max(s) FROM '~/{way}/large.parquet' WHERE a < 100");
        let (first, second) = (run(&sql), run(&sql));
        assert!(first[0] == last && second.contains(&last) != is_known, "{way}: {first:?}, {second:?}");
    }
    // Several statements ask only once.
    let script = "SELECT max(s) FROM '~/whole/large.csv'; SELECT min(s) FROM '~/whole/large.csv'".replace('~', &server.url);
    let mut count = 0;
    engine().run_all(&script, &runtime::Cancel::new(), |_| count += 1).unwrap();
    assert_eq!((count, server.take_requests().len()), (2, 1));
}

#[test]
fn names_and_lists() {
    let (directory, server) = setup("web-names");
    let run = |sql: &str| shown(&engine().query(&sql.replace('~', &server.url).replace('#', &directory.0.display().to_string())).unwrap_or_else(|error| panic!("{sql}: {error}")));
    assert_eq!(run("SELECT count(*), sum(a) FROM read_parquet(['~/good/small.parquet', '~/whole/large.parquet', '#/small.parquet'])"), [["102000", "5000949000"]]);
    assert_eq!(run("SELECT count(*) FROM read_csv(['~/good/small.csv', '~/pieces/small.csv'], header = true) WHERE filename LIKE '%/pieces/%'"), [["1000"]]);
    assert_eq!(run("SELECT year, count(*), min(filename) FROM read_parquet(['~/good/year=2024/x y.parquet', '~/good/year=2025/x%20y.parquet']) GROUP BY year"), [["2024", "1000", &format!("{}/good/year=2024/x y.parquet", server.url)], ["2025", "1000", &format!("{}/good/year=2025/x%20y.parquet", server.url)]]);
    // What comes after the path isn't a part of the name, but the server gets it.
    assert_eq!(run("SELECT count(*) FROM '~/good/small.parquet?token=a/b=c.d'"), [["1000"]]);
    assert_eq!(run("SELECT * EXCLUDE (h, s) FROM '~/good/small.csv?a=1/b=2' WHERE a = 7"), [["7", "2"]]);
    // Without an ending, the first bytes say what it is.
    for kind in ["parquet", "csv", "json"] {
        for way in ["good", "whole"] {
            assert_eq!(run(&format!("SELECT count(*), sum(a) FROM '~/{way}/without-ending-{kind}?download=1'")), [["100000", "4999950000"]], "{kind}");
        }
    }
    assert_eq!(run("SELECT count(*) FROM read_csv('~/good/empty.csv', columns = {'a': 'INTEGER'})"), [["0"]]);
    assert_eq!(run("SELECT count(*) FROM read_csv('~/strict/empty.csv', columns = {'a': 'INTEGER'})"), [["0"]]);
}

#[test]
fn mistakes() {
    let (_directory, server) = setup("web-mistakes");
    let start = Instant::now();
    for (sql, expected) in [
        ("SELECT * FROM '~/good/missing.parquet'", "/good/missing.parquet: the server doesn't have this file (HTTP status 404 Not Found)"),
        ("SELECT * FROM '~/secret/small.csv'", "HTTP status 403 Forbidden"),
        ("SELECT * FROM '~/confused/small.csv'", "the server only sends parts of the file that nobody asked for"),
        ("SELECT * FROM '~/confused/small.parquet'", "the server only sends parts of the file that nobody asked for"),
        ("SELECT * FROM '~/huge/small.csv'", "the server says that the file has 18446744073709551615 bytes"),
        ("SELECT * FROM '~/loop/small.csv'", "again and again that the file is somewhere else"),
        ("SELECT max(s) FROM '~/replaced/large.parquet'", "the file was replaced while reading it"),
        ("SELECT * FROM '~/good/*.parquet'", "wildcards don't work here"),
        ("SELECT * FROM 'https://user:password@localhost/x.csv'", "URLs with a user and a password aren't supported yet"),
        ("SELECT * FROM 'http://127.0.0.1:1/x.csv'", "refused"),
        ("SELECT * FROM 'https:///x.csv'", "isn't a valid URL"),
        ("COPY (SELECT 1 AS a) TO '~/good/x.parquet'", "servers on the web can't be written to"),
    ] {
        let error = engine().query(&sql.replace('~', &server.url)).map(|result| shown(&result)).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    // What has to be kept in memory counts.
    let small = make_engine(Options { query_memory: 4 << 20, threads: 1, ..options() });
    for (way, expected) in [("whole", "which needs more memory than the limit of 4 MB allows"), ("pieces", "which needs more memory than the limit of 4 MB allows"), ("until-closed", "which needs more memory than the limit of 4 MB allows")] {
        let error = small.query(&format!("SELECT count(*) FROM '{}/{way}/large.csv'", server.url)).unwrap_err().to_string();
        assert!(error.contains(expected), "{way}: {error}");
    }
    // The same if each of them would fit.
    let two = |count: &str| small.query(&format!("SELECT {count} FROM read_csv(['{0}/whole/large.csv.gz', '{0}/whole/large.csv.gz?again'])", server.url));
    assert!(2 * server.size("large.csv.gz") > 4 << 20 && server.size("large.csv.gz") < 4 << 20);
    assert!(two("count(*)").unwrap_err().to_string().contains("which needs more memory than the limit of 4 MB allows"));
    assert_eq!(shown(&small.query(&format!("SELECT count(*) FROM '{}/good/large.csv'", server.url)).unwrap()), [["100000"]]);
}

/// If an answer doesn't come, a second request does.
#[test]
fn hanging_requests() {
    let (_directory, server) = setup("web-hanging");
    let start = Instant::now();
    assert_eq!(shown(&engine().query(&format!("SELECT count(*), max(few) FROM '{}/hangs/large.parquet'", server.url)).unwrap()), [["100000", "4"]]);
    assert!(start.elapsed().as_millis() < 900, "{:?}", start.elapsed());
}
