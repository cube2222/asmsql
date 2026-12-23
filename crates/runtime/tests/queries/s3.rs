//! Queries files on a fake S3 server, which is slow, fails, and answers out of order.

use crate::{
    common::*,
    s3_server::{Answer, NOW, Server},
};
use runtime::{Cancel, Engine, Error, Options, S3Options};
use std::{
    ops::Range,
    sync::{LazyLock, atomic::Ordering::SeqCst},
    time::{Duration, Instant},
};

const FILES: usize = 120;
/// Rows in each of the small files, which are larger than a usual footer this way.
const ROWS: usize = 10_000;

/// Many small files, and a large one. Its two columns `a` and `v` are far apart, and too large for a
/// single request.
static DATA: LazyLock<Vec<(String, Vec<u8>)>> = LazyLock::new(|| {
    let directory = Directory::new("s3-test");
    let path = |name: &str| directory.0.join(name.replace('/', "_"));
    let copy = |rows: String, name: &str| format!("COPY ({rows}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 1000000);\n", path(name).display());
    let mut names: Vec<String> = (0..FILES).map(|i| format!("small/part-{i:03}.parquet")).collect();
    let small = |i| format!("SELECT (hash(range) % 1000)::INTEGER a, (hash(range, 1) % 1000003)::BIGINT v FROM range({}, {})", i * ROWS, (i + 1) * ROWS);
    let mut script: String = names.iter().enumerate().map(|(i, name)| copy(small(i), name)).collect();
    let column = |i| format!("(hash(range, {i}) >> 24)::BIGINT");
    let large = format!("SELECT {} a, {} x, {} y, {} v FROM range(600000)", column(1), column(2), column(3), column(4));
    script += &copy(large, "large.parquet");
    duckdb(&script);
    names.push("large.parquet".into());
    names.into_iter().map(|name| (name.clone(), std::fs::read(path(&name)).unwrap())).collect()
});

fn setup_with(memory: usize) -> (Engine, Server) {
    let server = Server::start(DATA.clone(), 10);
    let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, patience: Duration::from_millis(100) };
    (Engine::new(Options { threads: 3, memory, s3, ..Default::default() }), server)
}

fn setup() -> (Engine, Server) {
    setup_with(1 << 30)
}

const SMALL: &str = "SELECT a, sum(v), count(*) FROM 's3://bucket/small/*.parquet' GROUP BY a";
const LARGE: &str = "SELECT count(*), sum(v) FROM 's3://bucket/large.parquet' WHERE a > 500000000000";

fn assert_correct(engine: &Engine, sql: &str) {
    let small = format!("SELECT (hash(range) % 1000)::INTEGER a, (hash(range, 1) % 1000003)::BIGINT v FROM range({})", FILES * ROWS);
    let large = "SELECT (hash(range, 1) >> 24)::BIGINT a, (hash(range, 4) >> 24)::BIGINT v FROM range(600000)";
    let views = format!("CREATE VIEW small AS {small};\nCREATE VIEW large AS {large};\n");
    let local = sql.replace("'s3://bucket/small/*.parquet'", "small").replace("'s3://bucket/large.parquet'", "large");
    check(sql, engine.query(sql), &expected(&views, &[local])[0]);
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(5), "{what} takes too long");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn small_files_take_one_request() {
    let (engine, server) = setup();
    // Slow, and in another order.
    server.answer(|i| Answer::After(Duration::from_millis(30 + Random(i as u64).below(20) as u64)));
    let start = Instant::now();
    let result = engine.query(SMALL).unwrap();
    // One after the other would take about 5 seconds.
    assert!(start.elapsed() < Duration::from_secs(1), "requests don't overlap: {:?}", start.elapsed());
    assert_eq!(result.rows.len(), 1000);
    let reads = server.ranges();
    assert_eq!(reads.len(), FILES);
    for (i, (key, range)) in reads.iter().enumerate() {
        assert_eq!((key, range), (&format!("small/part-{i:03}.parquet"), &(0..server.files.lock().unwrap()[key].len())));
    }
    let lists = server.lists.load(SeqCst);
    assert!(lists < 60, "it listed {lists} pages");
    assert_correct(&engine, SMALL);
    // Connections are used again.
    let connections = server.connections.load(SeqCst);
    assert!(connections <= FILES + lists, "{connections} connections");
}

#[test]
fn only_what_is_needed_is_read() {
    let (engine, server) = setup();
    let read = |sql: &str| {
        server.answer(|_| NOW);
        assert_correct(&engine, sql);
        server.ranges().into_iter().map(|(_, range)| range).collect::<Vec<Range<usize>>>()
    };
    let size = server.files.lock().unwrap()["large.parquet"].len();
    // Three for each of the columns, with a bit less than 4.8 MB, and the footer.
    let ranges = read(LARGE);
    assert_eq!((ranges.len(), ranges.last()), (7, Some(&(size - (512 << 10)..size))));
    let column = 600_000 * 8;
    let total: usize = ranges[..6].iter().map(|range| range.len()).sum();
    assert!((2 * column * 9 / 10..2 * column).contains(&total), "{ranges:?}");
    assert!([0, 1, 3, 4].iter().all(|i| ranges[*i].end == ranges[i + 1].start), "{ranges:?}");
    // The statistics rule out all rows.
    assert_eq!(read("SELECT count(*), sum(v) FROM 's3://bucket/large.parquet' WHERE a < 0").len(), 1);
}

#[test]
fn failures_are_tried_again() {
    let (engine, server) = setup();
    server.answer(|i| match i % 18 {
        0 => Answer::Status(503),
        1 => Answer::Close,
        2 => Answer::BreakOff,
        3 => Answer::Stall,
        4 => Answer::Last,
        5 => Answer::Status(500),
        _ => NOW,
    });
    assert_correct(&engine, SMALL);
    assert_correct(&engine, LARGE);
}

#[test]
fn hanging_requests_are_repeated() {
    let (engine, server) = setup();
    assert_correct(&engine, SMALL);
    // Now it knows how long it usually takes, and doesn't wait for a timeout.
    server.answer(|i| if i == 20 { Answer::After(Duration::from_secs(5)) } else { NOW });
    let start = Instant::now();
    engine.query(SMALL).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
    let reads = server.reads.lock().unwrap().len();
    assert!(reads < FILES + 10, "{reads} requests");
    // If most of them hang, it has to wait.
    server.answer(|i| if i < 50 { Answer::Hang } else { NOW });
    assert_correct(&engine, SMALL);
}

#[test]
fn a_request_continues_where_it_broke_off() {
    let (engine, server) = setup();
    // The first part of the column, after a magic number.
    server.answer_ranges(|_, range| if range.start == 4 { Answer::BreakOff } else { NOW });
    assert_correct(&engine, "SELECT sum(a), count(*) FROM 's3://bucket/large.parquet'");
    // Three parts, the rest of the one that broke off, and the footer.
    let reads = server.ranges();
    let [(_, broken), (_, rest), _, _, _] = &reads[..] else { panic!("{reads:?}") };
    assert_eq!(*rest, broken.start + broken.len() / 2..broken.end);
}

#[test]
fn errors() {
    let (engine, server) = setup();
    let error = |sql: &str| engine.query(sql).unwrap_err().to_string();
    assert_eq!(error("SELECT count(*) FROM 's3://bucket/no*.parquet'"), "there is no table `s3://bucket/no*.parquet`");
    assert_eq!(error("SELECT count(*) FROM 's3://bucket/no.parquet'"), "s3://bucket/no.parquet: NoSuchKey: That's what it says.");
    assert_eq!(error("SELECT count(*) FROM 's3://other/*.parquet'"), "s3://other/*.parquet: NoSuchBucket: That's what it says.");
    server.answer(|i| if i == 30 { Answer::Status(400) } else { NOW });
    let start = Instant::now();
    assert!(error(SMALL).ends_with(".parquet: SlowDown: That's what it says."));
    assert!(start.elapsed() < Duration::from_secs(1));
    // Something that never works is an error in the end.
    server.answer(|i| if i > 0 { Answer::Status(501) } else { NOW });
    let first = server.files.lock().unwrap()["large.parquet"].clone();
    server.files.lock().unwrap().insert("not.parquet".into(), b"not a file".to_vec().into());
    server.answer(|_| NOW);
    assert_eq!(error("SELECT count(*) FROM 's3://bucket/not.parquet'"), "not a Parquet file");

    // If a file changes, its footer doesn't fit to the rest.
    let table = engine.open_s3("s3://bucket/large.parquet", &Cancel::new()).unwrap();
    let mut engine = engine;
    engine.add("t", table);
    server.files.lock().unwrap().insert("large.parquet".into(), first[1..].to_vec().into());
    let message = "s3://bucket/large.parquet: the file was replaced while reading it";
    assert_eq!(engine.query("SELECT sum(a) FROM t").unwrap_err().to_string(), message);
}

#[test]
fn names_and_patterns() {
    let (engine, server) = setup();
    let file = server.files.lock().unwrap()["small/part-000.parquet"].clone();
    let names = ["x/a b+c&d=é%20.parquet", "x/1/a.parquet", "x/1/b.parquet", "x/2/a.parquet", "x/2/a.csv", "xy.parquet"];
    server.files.lock().unwrap().extend(names.map(|name| (name.to_string(), file.clone())));
    for (pattern, files) in [
        ("x/a b+c&d=é%20.parquet", 1),
        ("x/a*.parquet", 1),
        ("x/*.parquet", 1),
        ("x/*/*.parquet", 3),
        ("x/*/a.parquet", 2),
        ("x/[13]/?.parquet", 2),
        ("x/**/*.parquet", 4),
        ("x*.parquet", 1),
        ("*/part-0[0-4]*.parquet", 50),
    ] {
        let result = engine.query(&format!("SELECT count(*) FROM 's3://bucket/{pattern}'")).unwrap();
        assert_eq!(rows(&result), [[Some(ROWS as i128 * files)]], "{pattern}");
    }
}

#[test]
fn stays_within_the_memory_budget() {
    // Enough for one of the two columns.
    let memory = 6_000_000;
    let (engine, server) = setup_with(memory);
    server.answer(|_| Answer::After(Duration::from_millis(5)));
    assert_correct(&engine, "SELECT sum(a) FROM 's3://bucket/large.parquet'");
    let most = server.most.load(SeqCst);
    assert!(most <= memory, "requested {most} bytes at once");

    // Not all small files can stay in memory, so some have to be read twice.
    let (engine, server) = setup_with(8 << 20);
    server.answer(|_| Answer::After(Duration::from_millis(1)));
    assert_correct(&engine, SMALL);
    let reads = server.reads.lock().unwrap().len();
    assert!((FILES + 10..2 * FILES).contains(&reads), "{reads} requests");
}

#[test]
fn cancelling() {
    let (engine, server) = setup();
    // While listing, while opening the files, and while reading a large one.
    for (sql, hangs) in [(SMALL, 0), (SMALL, 40), (LARGE, 2)] {
        server.answer(move |i| if i >= hangs { Answer::After(Duration::from_secs(10)) } else { NOW });
        let cancel = Cancel::new();
        let result = std::thread::scope(|scope| {
            let query = scope.spawn(|| engine.query_with(sql, &cancel));
            wait_until("sending requests", || server.reads.lock().unwrap().len() + server.lists.load(SeqCst) > hangs);
            cancel.cancel();
            let cancelled = Instant::now();
            let result = query.join().unwrap();
            assert!(cancelled.elapsed() < Duration::from_millis(40), "took {:?}", cancelled.elapsed());
            result
        });
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        wait_until("closing connections", || server.in_progress.lock().unwrap().is_empty());
    }
    server.answer(|_| NOW);
    assert_correct(&engine, SMALL);
}
