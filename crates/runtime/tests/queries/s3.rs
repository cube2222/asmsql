//! Queries files on a fake S3 server, which is slow, fails, and answers out of order.

use crate::{
    common::*,
    lines::compressed,
    s3_server::{Answer, NOW, Server},
};
use runtime::{Cancel, Engine, Error, Options, S3Options};
use std::{
    ops::Range,
    sync::{LazyLock, atomic::Ordering::SeqCst},
    time::{Duration, Instant},
};

const FILES: usize = 120;
/// How often the server is asked to find all of them, as it only returns a few at a time.
const LISTS: usize = 35;
/// Rows in each of the small files, which are larger than a usual footer this way.
const ROWS: usize = 10_000;
/// Row groups of about 150 KB in one of the files.
const GROUPS: usize = 100;

/// Many small files, a large one, and one with many row groups. In the large one, the columns `a` and `v`
/// are far apart, and too large for a single request.
static DATA: LazyLock<Vec<(String, Vec<u8>)>> = LazyLock::new(|| {
    let directory = Directory::new("s3-test");
    let path = |name: &str| directory.0.join(name.replace('/', "_"));
    let copy_with = |rows: String, name: &str, group: usize| {
        let codec = if name.ends_with("5.parquet") { "zstd" } else { "snappy" };
        format!("COPY ({rows}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE {group}, COMPRESSION {codec});\n", path(name).display())
    };
    let copy = |rows: String, name: &str| copy_with(rows, name, 1_000_000);
    let mut names: Vec<String> = (0..FILES).map(|i| format!("small/part-{i:03}.parquet")).collect();
    let small = |i| format!("SELECT (hash(range) % 1000)::INTEGER a, (hash(range, 1) % 1000003)::BIGINT v FROM range({}, {})", i * ROWS, (i + 1) * ROWS);
    let mut script: String = names.iter().enumerate().map(|(i, name)| copy(small(i), name)).collect();
    let column = |i| format!("(hash(range, {i}) >> 24)::BIGINT");
    let large = format!("SELECT {} a, {} x, {} y, {} v FROM range(600000)", column(1), column(2), column(3), column(4));
    script += &copy(large, "large.parquet");
    script += &copy_with(format!("SELECT {} a, {} v FROM range({})", column(1), column(2), GROUPS * 10240), "groups.parquet", 10240);
    duckdb(&script);
    names.extend(["large.parquet".into(), "groups.parquet".into()]);
    names.into_iter().map(|name| (name.clone(), std::fs::read(path(&name)).unwrap())).collect()
});

fn setup_with(memory: usize, patience: Duration) -> (Engine, Server) {
    let server = Server::start(DATA.clone(), 10);
    let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, patience };
    (Engine::new(Options { threads: 3, memory, s3, ..Default::default() }), server)
}

fn setup() -> (Engine, Server) {
    setup_with(1 << 30, PATIENT)
}

/// For tests where every request is answered at some point, even if the machine is busy.
const PATIENT: Duration = Duration::from_secs(5);
const IMPATIENT: Duration = Duration::from_millis(200);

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

/// If a Bloom filter says that a value isn't in a row group, nothing else of it is read. Of the filter, that only takes the part with this value.
#[test]
fn bloom_filters_come_first() {
    let (engine, server) = setup();
    let directory = Directory::new("s3-filters");
    let path = directory.0.join("x.parquet");
    // The numbers of a group are somewhere between all others, so the footer doesn't rule out anything.
    let rows = "SELECT i // 100000 + i * 7919 % 100 * 10 AS k, md5(i::VARCHAR) AS s FROM range(800000) r(i)";
    duckdb(&format!("COPY ({rows}) TO '{}' (ROW_GROUP_SIZE 102400, COMPRESSION uncompressed);", path.display()));
    let bytes = std::fs::read(&path).unwrap();
    let size = bytes.len();
    server.files.lock().unwrap().insert("x.parquet".into(), bytes.into());
    let sql = "SELECT count(*), min(s) FROM 's3://bucket/x.parquet' WHERE k = 503";
    server.answer(|_| NOW);
    let ours = engine.query(sql);
    let ranges = server.ranges();
    check(sql, ours, &expected(&format!("CREATE VIEW x AS {rows};\n"), &[sql.replace("'s3://bucket/x.parquet'", "x")])[0]);
    let read: usize = ranges.iter().map(|(_, range)| range.len()).sum();
    // The end of the file, and then two of eight row groups, because groups of 100,000 rows don't fit theirs.
    assert!(read < (512 << 10) + size * 2 / 8 + 300_000, "{read} of {size} bytes: {ranges:?}");
    let filters = ranges.iter().filter(|(_, range)| range.len() < 5000).count();
    assert!((8..=16).contains(&filters), "{ranges:?}");
}

/// The page index comes with the footer, and then only the pages with rows that can pass are read, of all columns.
#[test]
fn only_needed_pages_are_read() {
    let (engine, server) = setup();
    let directory = Directory::new("s3-indexes");
    let path = directory.0.join("x.parquet");
    // 41 pages with 160 KB of numbers and 740 KB of texts each, in two row groups.
    let rows = "SELECT range AS i, md5(range::VARCHAR) AS s, [range, 1] AS l FROM range(800000)";
    Engine::new(options()).query(&format!("COPY ({rows}) TO '{}' (ROW_GROUP_SIZE 400000, COMPRESSION none)", path.display())).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    server.files.lock().unwrap().insert("x.parquet".into(), bytes.into());
    let end = 512 << 10;
    for (columns, rest, pages) in [
        ("count(*), min(s)", "WHERE i BETWEEN 500000 AND 500005", 1),
        ("i, s", "WHERE i IN (500000, 700000)", 2),
        ("i, s", "WHERE i = 7 OR i = 799999", 2),
        ("i, s", "ORDER BY i DESC LIMIT 5", 1),
        ("count(*), max(s)", "WHERE i < 0", 0),
    ] {
        let sql = format!("SELECT {columns} FROM 's3://bucket/x.parquet' {rest}");
        server.answer(|_| NOW);
        let ours = engine.query(&sql);
        let ranges = server.ranges();
        check(&sql, ours, &expected(&format!("CREATE VIEW x AS {rows};\n"), &[sql.replace("'s3://bucket/x.parquet'", "x")])[0]);
        let read: usize = ranges.iter().map(|(_, range)| range.len()).sum();
        assert!(read <= end + pages * 950_000 && ranges.len() <= 1 + 2 * pages, "{sql}: {read} bytes, {ranges:?}");
    }
    // Columns with lists are read as a whole.
    let sql = "SELECT l, s FROM 's3://bucket/x.parquet' WHERE i BETWEEN 500000 AND 500005";
    check(sql, engine.query(sql), &expected(&format!("CREATE VIEW x AS {rows};\n"), &[sql.replace("'s3://bucket/x.parquet'", "x")])[0]);
}

/// Only the files that a filter about their names needs are requested, and the first one, which says what the columns are.
#[test]
fn filters_about_file_names() {
    let (engine, server) = setup();
    let sql = "SELECT filename, count(*) FROM 's3://bucket/small/*.parquet' WHERE filename LIKE '%part-05_.parquet' GROUP BY filename";
    let result = engine.query(sql).unwrap();
    let mut names: Vec<String> = result.rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string()).collect();
    names.sort();
    assert_eq!(names, (50..60).map(|i| format!("s3://bucket/small/part-{i:03}.parquet")).collect::<Vec<_>>());
    let mut read: Vec<String> = server.ranges().into_iter().map(|(key, _)| key).collect();
    read.sort();
    read.dedup();
    assert_eq!(read, [0].into_iter().chain(50..60).map(|i| format!("small/part-{i:03}.parquet")).collect::<Vec<_>>());
}

/// The same for folders with values, whatever they look like.
#[test]
fn filters_about_folders() {
    let cities = ["Berlin", "S%C3%A3o%20Paulo", "__HIVE_DEFAULT_PARTITION__"];
    let key = |year: usize, city: &str| format!("events/year={year}/city={city}/part.csv");
    let files = (2020..2025).flat_map(|year| cities.map(|city| (key(year, city), format!("id,x\n{year},{}\n", city.len()).into_bytes())));
    let server = Server::start(files, 4);
    let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, patience: PATIENT };
    let engine = Engine::new(Options { threads: 3, s3, ..Default::default() });
    let first = key(2020, cities[0]);
    for (condition, needed, expected) in [
        ("year = 2023", vec![key(2023, cities[0]), key(2023, cities[1]), key(2023, cities[2])], "3 48"),
        ("city = 'São Paulo' AND year > 2022", vec![key(2023, cities[1]), key(2024, cities[1])], "2 32"),
        ("city IS NULL AND id < 2021", (2020..2025).map(|year| key(year, cities[2])).collect(), "1 26"),
        ("id = 2021", (2020..2025).flat_map(|year| cities.map(|city| key(year, city))).collect(), "3 48"),
    ] {
        server.answer(|_| NOW);
        let result = engine.query(&format!("SELECT count(*), sum(x) FROM 's3://bucket/events/*/*/*.csv' WHERE {condition}")).unwrap();
        let row: Vec<String> = result.rows.iter().next().unwrap().map(|value| value.unwrap().to_string()).collect();
        assert_eq!(row.join(" "), expected, "{condition}");
        let read: std::collections::BTreeSet<String> = server.ranges().into_iter().map(|(key, _)| key).collect();
        assert_eq!(read, needed.into_iter().chain([first.clone()]).collect(), "{condition}");
    }
}

/// The files are only listed and opened once for all statements of a call.
#[test]
fn several_statements_open_files_once() {
    let (engine, server) = setup();
    let mut results = 0;
    engine.run_all(&format!("{SMALL}; SELECT count(*) FROM 's3://bucket/small/*.parquet'; {SMALL}"), &Cancel::new(), |_| results += 1).unwrap();
    assert_eq!((results, server.ranges().len()), (3, FILES));
    assert!(server.lists.load(SeqCst) < 2 * LISTS);
}

/// A view that nothing uses only needs one file. Otherwise, its files are opened once, and all of them only if that's needed.
#[test]
fn views_open_files_once() {
    let view = "CREATE VIEW v AS SELECT *, filename AS f FROM 's3://bucket/small/*.parquet'; CREATE VIEW w AS SELECT a, f FROM v";
    for (then, files) in [("SELECT 1", 1), ("SELECT count(*) FROM w; SELECT max(v) FROM v", FILES), ("SELECT count(*) FROM w WHERE f LIKE '%part-05_.parquet'", 1 + 10)] {
        let (engine, server) = setup();
        engine.run_all(&format!("{view}; {then}"), &Cancel::new(), |_| {}).unwrap();
        assert_eq!(server.ranges().len(), files, "{then}");
        assert!(server.lists.load(SeqCst) < 2 * LISTS, "{then}");
    }
}

#[test]
fn failures_are_tried_again() {
    let (engine, server) = setup_with(1 << 30, IMPATIENT);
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
    let (engine, server) = setup_with(1 << 30, IMPATIENT);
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
    let (engine, server) = setup_with(memory, PATIENT);
    server.answer(|_| Answer::After(Duration::from_millis(5)));
    assert_correct(&engine, "SELECT sum(a) FROM 's3://bucket/large.parquet'");
    let most = server.most.load(SeqCst);
    assert!(most <= memory, "requested {most} bytes at once");

    // Not all small files can stay in memory, so some have to be read twice.
    let (engine, server) = setup_with(8 << 20, PATIENT);
    server.answer(|_| Answer::After(Duration::from_millis(1)));
    assert_correct(&engine, SMALL);
    let reads = server.reads.lock().unwrap().len();
    assert!((FILES + 10..2 * FILES).contains(&reads), "{reads} requests");
}

#[test]
fn a_limit_stops_reading() {
    let (engine, server) = setup();
    // Every row group takes about 20 ms, so reading ahead would take many requests until the first is done.
    let read = |sql: &str, rows: usize| {
        server.answer(|_| Answer::After(Duration::from_millis(20)));
        assert_eq!(engine.query(sql).unwrap().rows.len(), rows, "{sql}");
        wait_until("closing connections", || server.in_progress.lock().unwrap().is_empty());
        // The first request is for the footer.
        let footer = server.files.lock().unwrap()["groups.parquet"].len() - (512 << 10);
        let ranges = server.ranges().into_iter().map(|(_, range)| range).filter(|range| range.start < footer);
        let ranges: Vec<Range<usize>> = ranges.collect();
        (ranges.len(), ranges.iter().map(|range| range.len()).sum::<usize>())
    };
    let file = "FROM 's3://bucket/groups.parquet'";
    // The footer says how many row groups are enough, and both columns are read at once.
    let (requests, bytes) = read(&format!("SELECT a, v {file} LIMIT 10"), 10);
    assert!(requests == 1 && bytes < 200_000, "{requests} requests for {bytes} bytes");
    let (requests, _) = read(&format!("SELECT a, v {file} LIMIT 20000"), 20_000);
    assert_eq!(requests, 2);
    // Here, it can't know. It starts with a row group for each of the three threads.
    let (requests, bytes) = read(&format!("SELECT a, v {file} WHERE a > 500000000000 LIMIT 10"), 10);
    assert!(requests <= 10 && bytes < 2_000_000, "{requests} requests for {bytes} bytes");
    // Without a limit, or if all rows have to be sorted, everything is read.
    let (requests, _) = read(&format!("SELECT a, v {file} WHERE a > 500000000000 ORDER BY a LIMIT 10"), 10);
    assert!(requests > GROUPS / 2, "{requests} requests");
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
            assert!(cancelled.elapsed() < Duration::from_millis(500), "took {:?}", cancelled.elapsed());
            result
        });
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        wait_until("closing connections", || server.in_progress.lock().unwrap().is_empty());
    }
    server.answer(|_| NOW);
    assert_correct(&engine, SMALL);
}

/// The bytes of some lines.
fn lines(rows: Range<usize>, line: impl Fn(usize) -> String) -> Vec<u8> {
    rows.map(line).collect::<String>().into_bytes()
}

/// Many small CSV files, and a large one with JSON.
#[test]
fn files_with_lines() {
    const LINES: usize = 1000;
    let small = (0..FILES).map(|i| {
        let rows = lines(i * LINES..(i + 1) * LINES, |row| format!("{row},\"{}\"\n", if row % 9 == 0 { "a\nb,\"\"" } else { "c" }));
        (format!("lines/{i:03}.csv"), [b"n,s\n", &rows[..]].concat())
    });
    let large = lines(0..200_000, |row| format!("{{\"n\": {row}, \"s\": \"{}\"}}\n", "x".repeat(row % 100)));
    let size = large.len();
    let server = Server::start(small.chain([("large.json".to_string(), large)]), 10);
    let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, patience: IMPATIENT };
    let engine = Engine::new(Options { threads: 3, s3, ..Default::default() });
    let all = |count: usize| [[Some(count as i128), Some((count * (count - 1) / 2) as i128)]];

    // Slow, in another order, and with failures.
    let answers = |i: usize| match i % 15 {
        3 => Answer::Status(503),
        7 => Answer::BreakOff,
        _ => Answer::After(Duration::from_millis(Random(i as u64).below(20) as u64)),
    };
    server.answer(answers);
    assert_eq!(rows(&engine.query("SELECT count(*), sum(n) FROM 's3://bucket/lines/*.csv'").unwrap()), all(FILES * LINES));
    assert_eq!(engine.query("SELECT n FROM 's3://bucket/lines/*.csv' WHERE length(s) > 3").unwrap().rows.len(), (FILES * LINES).div_ceil(9));
    assert_eq!(rows(&engine.query("SELECT count(*), sum(n) FROM 's3://bucket/large.json'").unwrap()), all(200_000));

    // Listing says how large the small files are, and the first one has enough rows for the sample. So that's all a query needs
    // that only wants a few.
    let first = |table: &str| {
        server.answer(|_| NOW);
        let result = engine.query(&format!("SELECT n FROM 's3://bucket/{table}' LIMIT 3")).unwrap();
        assert_eq!(rows(&result), [[Some(0)], [Some(1)], [Some(2)]]);
        server.ranges().into_iter().map(|(_, range)| range).collect::<Vec<_>>()
    };
    assert_eq!(first("lines/*.csv").len(), 1);
    // One of the requests is for the size. If this machine is busy, the next piece can start before the first one has returned enough rows.
    let ranges = first("large.json");
    assert!(ranges.contains(&(0..1 << 20)) && ranges.contains(&(size - 1..size)), "{ranges:?}");
    assert!(ranges.iter().map(|range| range.len()).sum::<usize>() <= 2 << 20, "{ranges:?} of {size} bytes");
    // No bytes are read twice, apart from those of the sample if a piece only has some of them.
    server.answer(|_| NOW);
    engine.query("SELECT sum(n) FROM 's3://bucket/large.json'").unwrap();
    let total: usize = server.ranges().into_iter().map(|(_, range)| range.len()).sum();
    assert!(total <= size + (1 << 20) + 1, "{total} of {size} bytes");
}

/// Many small CSV files with gzip, and large ones with JSON in all ways that they are decompressed.
#[test]
fn compressed_files() {
    const LINES: usize = 1000;
    const LARGE: usize = 200_000;
    let small = (0..FILES).map(|i| {
        let rows = lines(i * LINES..(i + 1) * LINES, |row| format!("{row},\"{}\"\n", if row % 9 == 0 { "a\nb,\"\"" } else { "c" }));
        (format!("lines/{i:03}.csv.gz"), compressed(&[b"n,s\n", &rows[..]].concat(), true, 1 + i % 2))
    });
    // It's still a few pieces after that.
    let random = &mut Random(4);
    let large: String = (0..LARGE).map(|row| format!("{{\"n\": {row}, \"s\": \"{:016x}{:016x}\"}}\n", random.next(), random.next())).collect();
    let large = [("large.json.gz", true, 1), ("large.json.zst", false, 1), ("frames.json.zst", false, 30)].map(|(name, is_gzip, parts)| (name.to_string(), compressed(large.as_bytes(), is_gzip, parts)));
    let names = large.clone().map(|(name, bytes)| (name, bytes.len()));
    let server = Server::start(small.chain(large), 10);
    let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, patience: IMPATIENT };
    let engine = Engine::new(Options { threads: 3, s3, ..Default::default() });
    let all = |count: usize| [[Some(count as i128), Some((count * (count - 1) / 2) as i128)]];

    server.answer(|i| match i % 15 {
        3 => Answer::Status(503),
        7 => Answer::BreakOff,
        _ => Answer::After(Duration::from_millis(Random(i as u64).below(20) as u64)),
    });
    assert_eq!(rows(&engine.query("SELECT count(*), sum(n) FROM 's3://bucket/lines/*.csv.gz'").unwrap()), all(FILES * LINES));
    assert_eq!(engine.query("SELECT n FROM 's3://bucket/lines/*.csv.gz' WHERE length(s) > 3").unwrap().rows.len(), (FILES * LINES).div_ceil(9));
    for (name, size) in &names {
        let table = format!("'s3://bucket/{name}'");
        assert_eq!(rows(&engine.query(&format!("SELECT count(*), sum(n) FROM {table} WHERE length(s) = 32")).unwrap()), all(LARGE), "{name}");
        assert!(*size > 4 << 20, "{name} only has {size} bytes");
    }

    let read = |sql: &str| {
        server.answer(|_| NOW);
        let result = engine.query(sql).unwrap();
        (rows(&result), server.ranges().into_iter().map(|(_, range)| range.len()).collect::<Vec<_>>())
    };
    let first = [[Some(0)], [Some(1)], [Some(2)]];
    // The sample is already enough.
    let (found, ranges) = read("SELECT n FROM 's3://bucket/lines/*.csv.gz' LIMIT 3");
    assert!(found == first && ranges.len() == 1, "{ranges:?}");
    for (name, size) in names {
        let (found, ranges) = read(&format!("SELECT n FROM 's3://bucket/{name}' LIMIT 3"));
        assert!(found == first && ranges.iter().sum::<usize>() <= 3 << 20, "{ranges:?} of {size} bytes in {name}");
        // No bytes are read twice, apart from those of the sample.
        let (_, ranges) = read(&format!("SELECT sum(n) FROM 's3://bucket/{name}'"));
        assert!(ranges.iter().sum::<usize>() <= size + (1 << 20) + 1, "{ranges:?} of {size} bytes in {name}");
    }
}
