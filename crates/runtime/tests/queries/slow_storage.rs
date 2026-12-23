//! Reads from a fake storage that is slow and answers out of order, like a remote one would.

use crate::common::*;
use runtime::{BoxFuture, Cancel, Engine, Error, Options, QueryResult, Storage};
use std::{
    io,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

const ROWS: usize = 200_000;
/// Two for the footer, and one for each column and row group.
const READS: usize = 2 + 2 * ROWS.div_ceil(2048);
/// Enough for a few morsels at once, out of about 1 MB.
const LITTLE_MEMORY: usize = 200_000;

/// Which read goes wrong.
#[derive(Clone, Copy)]
enum Fails {
    Never,
    Read(usize),
    Panics(usize),
}

struct SlowFile {
    bytes: Vec<u8>,
    /// The longest a read may take.
    delay: Duration,
    fails: Fails,
    started: AtomicUsize,
    finished: AtomicUsize,
    /// Reads and bytes in progress, and the most bytes there were at once.
    reads: Arc<AtomicUsize>,
    in_progress: Arc<AtomicUsize>,
    most: AtomicUsize,
}

/// Counts a read as in progress until its future finishes or is dropped.
struct InProgress(Arc<AtomicUsize>, Arc<AtomicUsize>, usize);

impl Drop for InProgress {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
        self.1.fetch_sub(self.2, SeqCst);
    }
}

#[derive(Clone)]
struct Shared(Arc<SlowFile>);

impl Storage for Shared {
    fn name(&self) -> String {
        "slow".into()
    }

    fn size(&self) -> BoxFuture<io::Result<u64>> {
        let size = self.0.bytes.len() as u64;
        Box::pin(async move { Ok(size) })
    }

    fn read(&self, range: Range<u64>, mut buffer: Vec<u8>) -> BoxFuture<io::Result<Vec<u8>>> {
        let file = self.0.clone();
        let number = file.started.fetch_add(1, SeqCst);
        let len = (range.end - range.start) as usize;
        file.reads.fetch_add(1, SeqCst);
        let total = file.in_progress.fetch_add(len, SeqCst) + len;
        file.most.fetch_max(total, SeqCst);
        let in_progress = InProgress(file.reads.clone(), file.in_progress.clone(), len);
        Box::pin(async move {
            let _in_progress = in_progress;
            tokio::time::sleep(file.delay.mul_f64((Random(number as u64).below(1000) + 1) as f64 / 1000.0)).await;
            match file.fails {
                Fails::Read(n) if n == number => return Err(io::Error::other("connection lost")),
                Fails::Panics(n) if n == number => panic!("bug in the storage"),
                _ => {}
            }
            buffer[..len].copy_from_slice(&file.bytes[range.start as usize..range.end as usize]);
            file.finished.fetch_add(1, SeqCst);
            Ok(buffer)
        })
    }
}

/// Columns `a` and `v`, which don't compress well.
fn rows() -> String {
    format!("SELECT (hash(range) % 1000)::INTEGER a, (hash(range) % 1000000007)::BIGINT v FROM range({ROWS})")
}

/// A file with many small row groups.
fn file() -> Vec<u8> {
    let directory = Directory::new(&format!("slow-test-{:?}", std::thread::current().id()));
    let path = directory.0.join("t.parquet");
    let options = "FORMAT parquet, PARQUET_VERSION v2, ROW_GROUP_SIZE 2048";
    duckdb(&format!("COPY ({}) TO '{}' ({options});\n", rows(), path.display()));
    std::fs::read(path).unwrap()
}

fn setup(delay: Duration, fails: Fails, memory: usize) -> (Engine, Shared) {
    let slow = Shared(Arc::new(SlowFile {
        bytes: file(),
        delay,
        fails,
        started: Default::default(),
        finished: Default::default(),
        reads: Default::default(),
        in_progress: Default::default(),
        most: Default::default(),
    }));
    let mut engine = Engine::new(Options { threads: 3, memory });
    let table = engine.open_storage(vec![Arc::new(slow.clone())]).unwrap();
    engine.add("t", table);
    (engine, slow)
}

const QUERY: &str = "SELECT count(*), sum(v) FROM t WHERE a < 500";

fn assert_correct(result: QueryResult) {
    let expected = expected(&format!("CREATE VIEW t AS {};\n", rows()), &[QUERY.into()]);
    check(QUERY, Ok(result), &expected[0]);
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(5), "{what} takes too long");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn delayed_and_reordered() {
    let (engine, slow) = setup(Duration::from_millis(100), Fails::Never, 1 << 30);
    let start = Instant::now();
    let result = engine.query(QUERY).unwrap();
    // One after the other would take about 10 seconds.
    assert!(start.elapsed() < Duration::from_secs(1), "reads don't overlap: {:?}", start.elapsed());
    assert_eq!(slow.0.finished.load(SeqCst), READS);
    assert_correct(result);
}

#[test]
fn only_used_columns_are_read() {
    let (engine, slow) = setup(Duration::ZERO, Fails::Never, 1 << 30);
    let read = |sql: &str| {
        let before = slow.0.finished.load(SeqCst);
        engine.query(sql).unwrap();
        slow.0.finished.load(SeqCst) - before
    };
    let column = ROWS.div_ceil(2048);
    assert_eq!(read("SELECT sum(v), count(*) FROM t"), column);
    assert_eq!(read("SELECT count(*) FROM t WHERE a < 500"), column);
    assert_eq!(read("SELECT sum(a), count(*) FROM t WHERE a < 500"), column);
    assert_eq!(read(QUERY), 2 * column);
    assert_eq!(read("SELECT count(*) FROM t"), 0);
}

#[test]
fn stays_within_the_memory_budget() {
    let (engine, slow) = setup(Duration::from_millis(5), Fails::Never, LITTLE_MEMORY);
    slow.0.most.store(0, SeqCst);
    assert_correct(engine.query(QUERY).unwrap());
    let most = slow.0.most.load(SeqCst);
    assert!((LITTLE_MEMORY / 2..=LITTLE_MEMORY).contains(&most), "read {most} bytes at once");

    // Even a morsel that doesn't fit is processed.
    let (engine, _) = setup(Duration::from_millis(1), Fails::Never, 10);
    assert_correct(engine.query(QUERY).unwrap());
}

#[test]
fn cancelling_stops_reading() {
    let (engine, slow) = setup(Duration::from_millis(50), Fails::Never, LITTLE_MEMORY);
    let cancel = Cancel::new();
    let result = std::thread::scope(|scope| {
        let query = scope.spawn(|| engine.query_with(QUERY, &cancel));
        wait_until("reading a bit", || slow.0.finished.load(SeqCst) >= 20);
        cancel.cancel();
        let cancelled = Instant::now();
        let result = query.join().unwrap();
        assert!(cancelled.elapsed() < Duration::from_millis(40), "took {:?}", cancelled.elapsed());
        result
    });
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    wait_until("dropping the reads", || slow.0.reads.load(SeqCst) == 0);
    let started = slow.0.started.load(SeqCst);
    assert!(started < READS / 2, "it started {started} of {READS} reads");
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(slow.0.started.load(SeqCst), started);
    // The engine still works.
    assert_correct(engine.query(QUERY).unwrap());
}

#[test]
fn cancelled_before_it_starts() {
    let (engine, slow) = setup(Duration::from_millis(1), Fails::Never, 1 << 30);
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(matches!(engine.query_with(QUERY, &cancel), Err(Error::Cancelled)));
    wait_until("dropping the reads", || slow.0.reads.load(SeqCst) == 0);
}

#[test]
fn a_failed_read_fails_the_query() {
    let (engine, slow) = setup(Duration::from_millis(50), Fails::Read(30), LITTLE_MEMORY);
    let error = engine.query(QUERY).unwrap_err();
    assert_eq!(error.to_string(), "slow: connection lost");
    wait_until("dropping the reads", || slow.0.reads.load(SeqCst) == 0);
    assert!(slow.0.started.load(SeqCst) < READS / 2, "it kept reading");
}

/// Without its rows, the result would be wrong.
#[test]
#[should_panic(expected = "reading doesn't panic")]
fn a_panic_while_reading_is_not_ignored() {
    let (engine, _) = setup(Duration::from_millis(1), Fails::Panics(30), 1 << 30);
    let _ = engine.query(QUERY);
}
