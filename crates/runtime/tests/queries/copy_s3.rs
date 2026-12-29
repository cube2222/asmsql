//! Files that `COPY` writes to a fake S3 server, which is slow, fails, and loses answers.

use crate::{
    common::*,
    s3_server::{Answer, LEAST_PART, NOW, Server},
};
use runtime::{Cancel, CopyOptions, Engine, Error, MemoryColumn, MemoryTable, Options, S3Options};
use std::{
    collections::BTreeMap,
    fs,
    ops::Range,
    path::Path,
    sync::{Arc, atomic::Ordering::SeqCst},
    time::{Duration, Instant},
};

const ROWS: i64 = 20_000;

fn engine(url: &str, options: Options) -> Engine {
    let s3 = S3Options { endpoint: Some(url.into()), region: Some("here".into()), sign: false, patience: Duration::from_secs(2) };
    let mut engine = Engine::new(Options { s3, ..options });
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&(0..ROWS).collect::<Vec<_>>()))]));
    engine
}

/// With parts that are as small as the server allows.
fn setup(files: &[(&str, &str)]) -> (Engine, Server) {
    setup_with(files, 4)
}

fn setup_with(files: &[(&str, &str)], threads: usize) -> (Engine, Server) {
    let server = Server::start(files.iter().map(|(key, text)| (key.to_string(), text.as_bytes().to_vec())), 10);
    let copy = CopyOptions { part: LEAST_PART, block: 3000, compressed: 20_000, ..Default::default() };
    (engine(&server.url, Options { threads, copy, ..options() }), server)
}

impl Server {
    fn file(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.files.lock().unwrap().get(key).cloned()
    }

    fn changed(&self) -> Vec<String> {
        self.changes.lock().unwrap().clone()
    }

    fn assert_no_uploads(&self) {
        assert!(self.uploads.lock().unwrap().is_empty(), "uploads that nobody has cancelled: {:?}", self.changed());
    }
}

/// Fails every now and then, in every way.
fn unreliable(i: usize) -> Answer {
    match i % 13 {
        2 => Answer::Status(503),
        5 => Answer::Close,
        7 => Answer::LateError,
        10 => Answer::BreakOff,
        _ => Answer::After(Duration::from_millis(Random(i as u64).below(10) as u64)),
    }
}

/// DuckDB reads what arrived there.
#[test]
fn every_format() {
    let (engine, server) = setup(&[]);
    let directory = Directory::new("copy-s3-formats");
    let rows = "SELECT id, 'text ' || id % 700 AS s, id * 7919 % 1000003 AS n FROM t";
    let theirs = |sql: &str| expected(&format!("CREATE VIEW t AS SELECT range AS id FROM range({ROWS});\n"), &[sql.to_string()]).remove(0);
    let all = theirs(rows);
    for (name, options) in [("a b+ü.csv", ""), ("x.csv.gz", ""), ("x.json.zst", ""), ("x.json", ""), ("x.parquet", "(ROW_GROUP_SIZE 3000, PARQUET_VERSION v2)")] {
        for is_calm in [true, false] {
            server.answer(if is_calm { |_| NOW } else { unreliable });
            engine.query(&format!("COPY ({rows}) TO 's3://bucket/out/{name}' {options}")).unwrap_or_else(|error| panic!("{name}: {error}"));
            let bytes = server.file(&format!("out/{name}")).expect("it's there");
            let path = directory.0.join(name);
            fs::write(&path, &*bytes).unwrap();
            assert!(theirs(&format!("SELECT * FROM '{}'", path.display())) == all, "{name} is something else, with {:?}", server.changed());
            if is_calm {
                let changed = server.changed();
                let parts = bytes.len().div_ceil(LEAST_PART);
                assert!(changed.len() == parts + 2 && changed[0].starts_with("POST ") && changed[parts + 1].starts_with("POST "), "{changed:?} for {} bytes", bytes.len());
                server.assert_no_uploads();
            }
        }
    }
    // Without any rows, there may be nothing to write.
    engine.query("COPY (SELECT id FROM t WHERE id < 0) TO 's3://bucket/empty.csv' (HEADER false)").unwrap();
    assert_eq!(server.file("empty.csv").unwrap().len(), 0);
}

/// The old file stays, and nobody has to pay for parts of a new one.
#[test]
fn failures() {
    // With a single thread, the last rows only come after some parts.
    let (engine, server) = setup_with(&[("x.csv", "old")], 1);
    let error = |sql: &str| engine.query(sql).unwrap_err().to_string();
    let check = |found: String, expected: &str| {
        assert!(found.contains(expected), "`{found}` instead of `{expected}`");
        assert_eq!(server.file("x.csv").unwrap()[..], *b"old");
        server.assert_no_uploads();
    };
    check(error("COPY (SELECT range // (range - 1900000) AS x FROM range(2000000)) TO 's3://bucket/x.csv'"), "divided by 0");
    assert!(server.changed().iter().any(|change| change.contains("partNumber")), "it already had some parts");
    // That's known before the query runs.
    server.answer(|_| Answer::Status(403));
    let started = Instant::now();
    check(error("COPY (SELECT 1 // 0 AS x FROM t) TO 's3://bucket/x.csv'"), "s3://bucket/x.csv: SlowDown");
    server.answer(|_| NOW);
    check(error("COPY t TO 's3://nowhere/x.csv'"), "NoSuchBucket");
    check(error("COPY t TO 's3://bucket' (FORMAT csv)"), "it should look like");
    check(error("COPY t TO 's3://bucket/x/' (FORMAT csv)"), "is a directory");
    // Only the parts are refused.
    let refuses_parts = |_, range: Range<usize>| if range.len() == LEAST_PART { Answer::Status(403) } else { NOW };
    server.answer_ranges(refuses_parts);
    check(error("COPY t TO 's3://bucket/x.csv'"), "SlowDown");
    // The server never answers, and somebody loses patience.
    server.answer_ranges(|_, range| if range.is_empty() { NOW } else { Answer::Hang });
    let cancel = Cancel::new();
    let cancelled = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            cancel.cancel();
        });
        engine.query_with("COPY t TO 's3://bucket/x.csv'", &cancel)
    });
    assert!(matches!(cancelled, Err(Error::Cancelled)));
    check(String::new(), "");
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

/// The last request makes the file appear. If its answer gets lost, S3 doesn't know the upload anymore.
#[test]
fn the_last_answer() {
    let (engine, server) = setup(&[]);
    for (number, answer) in [Answer::Close, Answer::LateError, Answer::Status(500), Answer::Last].into_iter().enumerate() {
        // A small file has three: one to start, a part, and one to finish.
        server.answer(move |i| if i == 2 { answer } else { NOW });
        let name = format!("{number}.csv");
        engine.query(&format!("COPY (SELECT id FROM t WHERE id < 100) TO 's3://bucket/{name}'")).unwrap_or_else(|error| panic!("{answer:?}: {error}"));
        assert_eq!(server.file(&name).unwrap().len(), "id\n".len() + 10 * 2 + 90 * 3);
        server.assert_no_uploads();
    }
    // Somebody else has cancelled it.
    server.answer(|i| {
        assert!(i < 100);
        NOW
    });
    let shared = server.shared.clone();
    let removed = std::thread::spawn(move || {
        while !shared.changes.lock().unwrap().iter().any(|change| change.contains("partNumber=2")) {
            std::thread::sleep(Duration::from_millis(1));
        }
        shared.uploads.lock().unwrap().clear();
    });
    let error = engine.query("COPY (SELECT id FROM t LIMIT 5000) TO 's3://bucket/gone.csv'").unwrap_err().to_string();
    removed.join().unwrap();
    assert!(error.contains("NoSuch"), "{error}");
    assert_eq!(server.file("gone.csv"), None);
}

/// The files of a folder, by their names.
fn files_in(folder: &Path, within: &str) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(folder).unwrap() {
        let entry = entry.unwrap();
        let name = format!("{within}{}", entry.file_name().to_str().unwrap());
        if entry.path().is_dir() { files.extend(files_in(&entry.path(), &(name + "/"))) } else { _ = files.insert(name, fs::read(entry.path()).unwrap()) }
    }
    files
}

/// Large files and small ones, with special characters in their names.
#[test]
fn partitions() {
    let (engine, server) = setup(&[("other/x.csv", "x"), ("out.csv", "x")]);
    let directory = Directory::new("copy-s3-partitions");
    let rows = "SELECT id, CASE WHEN id % 3 = 0 THEN 'large' ELSE 'ä b/' || id % 200 END AS k, id % 2 AS m FROM t";
    let copy = |to: &str, options: &str| engine.query(&format!("COPY ({rows}) TO '{to}' (FORMAT csv, PARTITION_BY (k, m){options})"));
    copy(&directory.0.join("local").display().to_string(), "").unwrap();
    let local = files_in(&directory.0.join("local"), "");
    assert!(local.len() > 200);
    let on_server = |folder: &str| -> BTreeMap<String, Vec<u8>> {
        server.files.lock().unwrap().iter().filter_map(|(key, bytes)| Some((key.strip_prefix(folder)?.to_string(), bytes.to_vec()))).collect()
    };
    copy("s3://bucket/out", "").unwrap();
    assert!(on_server("out/") == local);
    server.assert_no_uploads();
    // Nothing appears before all parts are there.
    let changed = server.changed();
    let first = changed.iter().position(|change| !change.contains("partNumber") && !change.contains("uploads=")).unwrap();
    assert!(!changed[first..].iter().any(|change| change.contains("partNumber")), "{changed:?}");
    assert_eq!(changed[..first].iter().filter(|change| change.contains("large")).count(), first);
    assert!(first > 5, "{changed:?}");

    let error = copy("s3://bucket/out/", "").unwrap_err();
    assert!(matches!(&error, Error::NotEmpty(name) if name == "s3://bucket/out/"), "{error}");
    server.files.lock().unwrap().insert("out/k=large/m=0/mine.csv".into(), Arc::new(vec![1]));
    server.answer(unreliable);
    copy("s3://bucket/out//", ", OVERWRITE_OR_IGNORE").unwrap();
    let mut both = local.clone();
    both.insert("k=large/m=0/mine.csv".into(), vec![1]);
    assert!(on_server("out/") == both);
    assert_eq!(on_server("other/").len(), 1);
    // If the answer to its start got lost, nobody knows about an upload.
    server.uploads.lock().unwrap().clear();
    // One that fails in the middle.
    server.answer(|_| NOW);
    let error = engine.query("COPY (SELECT id // (id - 19000) AS x, id % 3 AS k FROM t) TO 's3://bucket/new' (FORMAT csv, PARTITION_BY (k))").unwrap_err();
    assert!(error.to_string().contains("divided by 0"));
    assert!(on_server("new/").is_empty());
    server.assert_no_uploads();
}

/// If the server is slow, the query waits, because only some of it may be in memory.
#[test]
fn limited_memory() {
    let server = Server::start([], 10);
    const PART: usize = 100_000;
    let copy = CopyOptions { part: PART, waiting: 1 << 20, ..Default::default() };
    let engine = engine(&server.url, Options { copy, query_memory: 16 << 20, ..options() });
    server.answer_ranges(|_, range| Answer::After(Duration::from_millis(if range.len() == PART { 50 } else { 0 })));
    engine.query("COPY (SELECT id, repeat('x', 1000) AS s FROM t) TO 's3://bucket/x.csv'").unwrap();
    let most = server.most.load(SeqCst);
    assert_eq!(server.file("x.csv").unwrap().len(), 5 + (0..ROWS).map(|id| id.to_string().len() + 1002).sum::<usize>());
    // A quarter of the memory.
    assert!((1 << 20..=4 << 20).contains(&most), "{most} bytes at once");
}
