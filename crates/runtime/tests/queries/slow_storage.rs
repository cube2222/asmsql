//! Reads from a fake storage that is slow and answers out of order, like a remote one would.

use crate::{common::*, orders::with_last};
use futures_util::future::try_join_all;
use runtime::{AtOnce, BoxFuture, Cancel, End, Engine, Error, JoinOptions, Options, QueryResult, Storage};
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
/// One for the footer, and one for each column and row group.
const READS: usize = 1 + 2 * ROWS.div_ceil(2048);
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
    /// The shortest and the longest that a read may take.
    delay: [Duration; 2],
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

    fn is_remote(&self) -> bool {
        true
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let size = self.0.bytes.len();
        let len = len.min(size);
        let read = self.read_one((size - len) as u64..size as u64, vec![0; len]);
        Box::pin(async move { Ok(End { size: size as u64, bytes: read.await?.into() }) })
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        Box::pin(try_join_all(ranges.into_iter().map(|(range, buffer)| self.read_one(range, buffer))))
    }
}

impl Shared {
    fn read_one(&self, range: Range<u64>, mut buffer: Vec<u8>) -> BoxFuture<io::Result<Vec<u8>>> {
        let file = self.0.clone();
        let number = file.started.fetch_add(1, SeqCst);
        let len = (range.end - range.start) as usize;
        file.reads.fetch_add(1, SeqCst);
        let total = file.in_progress.fetch_add(len, SeqCst) + len;
        file.most.fetch_max(total, SeqCst);
        let in_progress = InProgress(file.reads.clone(), file.in_progress.clone(), len);
        Box::pin(async move {
            let _in_progress = in_progress;
            let [shortest, longest] = file.delay;
            tokio::time::sleep(shortest + (longest - shortest).mul_f64((Random(number as u64).below(1000) + 1) as f64 / 1000.0)).await;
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
fn table() -> String {
    format!("SELECT (hash(range) % 1000)::INTEGER a, (hash(range) % 1000000007)::BIGINT v FROM range({ROWS})")
}

/// A file with many small row groups.
fn file(rows: &str) -> Vec<u8> {
    let directory = Directory::new(&format!("slow-test-{:?}", std::thread::current().id()));
    let path = directory.0.join("t.parquet");
    let options = "FORMAT parquet, PARQUET_VERSION v2, ROW_GROUP_SIZE 2048";
    duckdb(&format!("COPY ({rows}) TO '{}' ({options});\n", path.display()));
    std::fs::read(path).unwrap()
}

fn setup(delay: Duration, fails: Fails, memory: usize) -> (Engine, Shared) {
    setup_with(&table(), delay, fails, memory)
}

fn setup_with(rows: &str, delay: Duration, fails: Fails, memory: usize) -> (Engine, Shared) {
    let mut engine = make_engine(Options { threads: 3, memory, ..Default::default() });
    let slow = add_file(&mut engine, "t", rows, delay, fails);
    (engine, slow)
}

fn add_file(engine: &mut Engine, name: &str, rows: &str, delay: Duration, fails: Fails) -> Shared {
    add_file_with(engine, name, rows, [Duration::ZERO, delay], fails)
}

fn add_file_with(engine: &mut Engine, name: &str, rows: &str, delay: [Duration; 2], fails: Fails) -> Shared {
    let slow = Shared(Arc::new(SlowFile {
        bytes: file(rows),
        delay,
        fails,
        started: Default::default(),
        finished: Default::default(),
        reads: Default::default(),
        in_progress: Default::default(),
        most: Default::default(),
    }));
    let table = engine.open_storage("parquet", &[], vec![Arc::new(slow.clone())]).unwrap();
    engine.add(name, table);
    slow
}

/// The only value of a result.
fn rows_of_one(result: &QueryResult) -> i128 {
    rows(result)[0][0].unwrap()
}

const QUERY: &str = "SELECT count(*), sum(v) FROM t WHERE a < 500";

fn assert_correct(result: QueryResult) {
    let expected = expected(&format!("CREATE VIEW t AS {};\n", table()), &[QUERY.into()]);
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

/// The columns that a subquery has, but nobody needs, are neither read nor calculated. One that's used several times only runs once.
#[test]
fn subqueries_only_read_what_they_need() {
    let (engine, slow) = setup(Duration::ZERO, Fails::Never, 1 << 30);
    let read = |sql: &str| {
        let before = slow.0.finished.load(SeqCst);
        engine.query(sql).unwrap();
        wait_until("dropping the reads", || slow.0.reads.load(SeqCst) == 0);
        slow.0.finished.load(SeqCst) - before
    };
    let column = ROWS.div_ceil(2048);
    let groups = "SELECT v % 5 AS k, sum(a) AS s, count(*) AS n FROM t GROUP BY k";
    assert_eq!(read(&format!("SELECT k, n FROM ({groups})")), column);
    assert_eq!(read(&format!("SELECT s FROM ({groups})")), 2 * column);
    assert_eq!(read(&format!("SELECT q.k, r.n FROM ({groups}) q JOIN ({groups}) r USING (k)")), 2 * column);
    // Both uses need other columns.
    assert_eq!(read(&format!("WITH q AS ({groups}) SELECT k FROM q WHERE n = (SELECT max(n) FROM q)")), column);
    assert_eq!(read(&format!("WITH q AS ({groups}) SELECT k FROM q WHERE n > (SELECT max(s) FROM q)")), 2 * column);
    assert_eq!(read(&format!("WITH q AS ({groups}) SELECT q.k FROM q JOIN q AS r ON q.k = r.n")), column);
    assert_eq!(read("WITH q AS (SELECT sum(v) AS v FROM t) SELECT sum(a) FROM t"), column);
    // Some rows are enough to know these, and none are needed if a condition is false for all.
    for sql in ["SELECT EXISTS (SELECT * FROM t WHERE v > 0)".into(), format!("SELECT count(*) FROM (SELECT * FROM ({groups}) LIMIT 3)")] {
        let few = read(&sql);
        assert!(few <= 6, "{few} reads for {sql}");
    }
    assert_eq!(read("SELECT v FROM t WHERE a < (SELECT 1 WHERE false)"), 0);
    assert_eq!(read("SELECT v FROM t WHERE NOT EXISTS (SELECT 1)"), 0);
}

/// A table is read before a subquery to see whether few of its rows are left, which can filter that. If there are too many, it's read a second time later.
#[test]
fn tables_with_too_many_rows_are_noticed_early() {
    let rows = format!("SELECT i::INTEGER i, (hash(i) % 1000)::INTEGER a FROM range({ROWS}) t(i)");
    let (mut engine, slow) = setup_with(&rows, Duration::from_millis(2), Fails::Never, 1 << 30);
    add_file(&mut engine, "u", &rows, Duration::ZERO, Fails::Never);
    // How many row groups are read, for two columns.
    let run = |most: usize| {
        let sql = format!("SELECT count(*) FROM t WHERE a < {most} AND a <= (SELECT max(a) FROM u WHERE u.i = t.i)");
        let before = slow.0.started.load(SeqCst);
        let result = engine.query(&sql).unwrap();
        wait_until("dropping the reads", || slow.0.reads.load(SeqCst) == 0);
        check(&sql, Ok(result), &expected(&format!("CREATE TABLE t AS {rows};\n"), &[format!("SELECT count(*) FROM t WHERE a < {most}")])[0]);
        (slow.0.started.load(SeqCst) - before) / 2
    };
    let all = ROWS.div_ceil(2048);
    assert_eq!(run(50), all);
    // A third of the rows would be too many, and those are in 37 row groups.
    let read = run(900);
    assert!(read > all && read < all + 25, "{read} row groups");
}

#[test]
fn a_limit_stops_reading() {
    let (engine, slow) = setup(Duration::from_millis(5), Fails::Never, 1 << 30);
    // The number of rows, and of reads.
    let run = |sql: &str| {
        let before = slow.0.started.load(SeqCst);
        let rows = engine.query(sql).unwrap().rows.len();
        wait_until("dropping the reads", || slow.0.reads.load(SeqCst) == 0);
        (rows, slow.0.started.load(SeqCst) - before)
    };
    assert_eq!(run("SELECT a, v FROM t LIMIT 0"), (0, 0));
    assert_eq!(run("SELECT count(*), sum(a) FROM t LIMIT 0"), (0, 0));
    // Without a filter, it knows how many row groups it needs.
    assert_eq!(run("SELECT a, v FROM t LIMIT 10"), (10, 2));
    assert_eq!(run("SELECT v FROM t LIMIT 2048"), (2048, 1));
    // A subquery only reads what is used.
    assert_eq!(run("SELECT v FROM (SELECT *, a + 1 AS b FROM t) LIMIT 2048"), (2048, 1));
    assert_eq!(run("SELECT b FROM (SELECT *, a + 1 AS b FROM t) LIMIT 2048"), (2048, 1));
    assert_eq!(run("SELECT v FROM t LIMIT 1 OFFSET 2048"), (1, 2));
    assert_eq!(run(&format!("SELECT a FROM t LIMIT 5 OFFSET {ROWS}")), (0, ROWS.div_ceil(2048)));
    // The footer has the answer.
    assert_eq!(run("SELECT min(a), max(v), count(*), count(a) FROM t"), (1, 0));
    assert_eq!(run("SELECT max(a) - min(a) AS x FROM t HAVING count(*) > 5"), (1, 0));
    // Otherwise, it starts with a row group for each of the 3 threads.
    let (rows, reads) = run("SELECT v FROM t WHERE a < 500 LIMIT 10");
    assert!(rows == 10 && reads <= 2 * 3, "{reads} reads for {rows} rows");
    let (rows, reads) = run("SELECT v FROM t WHERE a < 500 LIMIT 20000");
    assert!(rows == 20_000 && (2 * 20..2 * 60).contains(&reads), "{reads} reads for {rows} rows");
    // Groups need all rows, unless any of them are right.
    assert_eq!(run("SELECT a, count(*) FROM t GROUP BY a LIMIT 7"), (7, ROWS.div_ceil(2048)));
    for sql in ["SELECT DISTINCT a FROM t LIMIT 7", "SELECT a FROM t GROUP BY a LIMIT 5 OFFSET 2", "SELECT a FROM t GROUP BY a HAVING a > 5 LIMIT 7", "SELECT DISTINCT a, v FROM t WHERE a < 500 LIMIT 7"] {
        let (rows, reads) = run(sql);
        assert!((5..=7).contains(&rows) && reads < ROWS.div_ceil(2048) / 2, "{reads} reads for {rows} rows: {sql}");
    }
    assert_eq!(run("SELECT DISTINCT a % 5 FROM t LIMIT 7"), (5, ROWS.div_ceil(2048)));
    // The last one could fail, as far as the statistics know.
    for sql in ["SELECT DISTINCT a FROM t ORDER BY a LIMIT 7", "SELECT a FROM t GROUP BY a HAVING count(*) > 5 LIMIT 7", "SELECT DISTINCT count(*) FROM t GROUP BY v LIMIT 1", "SELECT DISTINCT a // (1 + a - a % 1000) FROM t LIMIT 7"] {
        assert_eq!(run(sql).1, ROWS.div_ceil(2048), "{sql}");
    }
    // With several tables, the later ones aren't even started if the first one has enough rows.
    let all = ROWS.div_ceil(2048);
    assert_eq!(run("SELECT a, v FROM t UNION ALL SELECT v, a FROM t LIMIT 10"), (10, 2));
    assert_eq!(run("SELECT a FROM t UNION ALL SELECT v FROM t UNION ALL SELECT a FROM t LIMIT 2048"), (2048, 1));
    let (rows, reads) = run(&format!("SELECT a FROM t UNION ALL SELECT v FROM t LIMIT 5 OFFSET {ROWS}"));
    // It starts with one row group for each of the 3 threads. Any of these has enough rows, and nothing after it is needed then.
    assert!(rows == 5 && (all + 1..=all + 3).contains(&reads), "{reads} reads for {rows} rows");
    assert_eq!(run("SELECT count(*), sum(a) FROM (SELECT a FROM t UNION ALL SELECT v FROM t) AS u"), (1, 2 * all));
    let (rows, reads) = run("SELECT x FROM (SELECT v AS x, a FROM t UNION ALL SELECT a, v FROM t) AS u WHERE a < 500 LIMIT 10");
    assert!(rows == 10 && reads <= 2 * 3, "{reads} reads for {rows} rows");
    let (rows, reads) = run("SELECT a FROM t UNION SELECT a FROM t LIMIT 7");
    assert!(rows == 7 && reads < all / 2, "{reads} reads for {rows} rows");
}

/// Row groups arrive in any order, and three threads take them.
#[test]
fn rows_come_in_the_order_of_the_file() {
    let (engine, _) = setup(Duration::from_millis(5), Fails::Never, 1 << 30);
    let queries = [
        "SELECT v, a FROM t",
        "SELECT v, a FROM t WHERE a < 500",
        "SELECT v, a FROM t WHERE a = 7",
        "SELECT v, a FROM t WHERE a < 100 UNION ALL SELECT a, v FROM t WHERE a > 900",
        "SELECT * FROM (SELECT v, a FROM t WHERE a = 7 UNION ALL SELECT v, a FROM t UNION ALL SELECT v + 1, a FROM t WHERE a = 7) AS u WHERE a < 500",
    ];
    for sql in queries {
        let sql = sql.to_string();
        let all = results(&format!("CREATE VIEW t AS {};\n", table()), std::slice::from_ref(&sql)).remove(0).unwrap();
        assert!(cells(&engine.query(&sql).unwrap()) == all, "{sql}");
        for (limit, offset) in [(1, 0), (10, 0), (10, 100), (3000, 0), (5000, 20_000), (100_000, 50_000)] {
            let expected = &all[offset.min(all.len())..(offset + limit).min(all.len())];
            for _ in 0..3 {
                let ours = cells(&engine.query(&format!("{sql} LIMIT {limit} OFFSET {offset}")).unwrap());
                assert!(ours == expected, "{sql} LIMIT {limit} OFFSET {offset}: {} rows instead of {}", ours.len(), expected.len());
            }
        }
    }
}

/// Nothing comes before the smallest value, so once there are enough rows with it, the rest doesn't matter.
#[test]
fn the_best_possible_rows_stop_reading() {
    // Enough for 7 row groups at once.
    let (engine, slow) = setup(Duration::from_millis(5), Fails::Never, 20_000);
    for (sql, value) in [("SELECT a FROM t ORDER BY a LIMIT 5", 0), ("SELECT a FROM t ORDER BY a DESC LIMIT 5", 999)] {
        let before = slow.0.started.load(SeqCst);
        assert_eq!(rows(&engine.query(sql).unwrap()), vec![vec![Some(value)]; 5]);
        let reads = slow.0.started.load(SeqCst) - before;
        assert!(reads < ROWS.div_ceil(2048) / 2, "{reads} reads");
    }
}

/// The footer says which row groups can have the best rows.
#[test]
fn only_the_best_row_groups_are_read() {
    // `s` is sorted, and `n` as well, but it's null in the last 10 of the 98 row groups, and in some rows of the 9th.
    // `w` has the largest and the smallest number, so together with null, it takes 65 bits.
    let rows = format!(
        "SELECT i::INTEGER s, (hash(i) % 1000)::INTEGER a,
            CASE WHEN i < {} AND i NOT BETWEEN 17000 AND 17010 THEN i::BIGINT * 1000 END n,
            CASE WHEN i = 100 THEN NULL WHEN i = 5000 THEN {} WHEN i = 100000 THEN {} ELSE hash(i)::HUGEINT - 9223372036854775808 END::BIGINT w
         FROM range({ROWS}) t(i)",
        88 * 2048,
        i64::MIN,
        i64::MAX,
    );
    let (engine, slow) = setup_with(&rows, Duration::from_millis(5), Fails::Never, 1 << 30);
    // How many row groups are read, at most.
    let all = ROWS.div_ceil(2048);
    let queries = [
        ("SELECT s, a FROM t ORDER BY s LIMIT 10", 1),
        ("SELECT s, a FROM t ORDER BY s DESC LIMIT 10", 1),
        // The last row group has 1344 rows.
        ("SELECT s, a FROM t ORDER BY s DESC LIMIT 10 OFFSET 1334", 1),
        ("SELECT s, a FROM t ORDER BY s DESC LIMIT 10 OFFSET 1335", 2),
        ("SELECT s, a FROM t ORDER BY s LIMIT 2048 OFFSET 2048", 2),
        ("SELECT s, a FROM t ORDER BY s, a DESC LIMIT 5000", 3),
        ("SELECT n, a FROM t ORDER BY n LIMIT 10", 1),
        ("SELECT n, a FROM t ORDER BY n DESC, a LIMIT 10", 1),
        // All of the 10 have only nulls, so any of them would do. The one with some of them could have them as well.
        ("SELECT n, n FROM t ORDER BY n NULLS FIRST LIMIT 10", 11),
        // There are fewer rows with a value, so it needs those with nulls.
        ("SELECT n, a FROM t ORDER BY n, a LIMIT 10 OFFSET 180219", all),
        ("SELECT w, s FROM t ORDER BY w, s LIMIT 1", all),
        ("SELECT w, s FROM t ORDER BY w DESC, s LIMIT 1", all),
        ("SELECT a, s FROM t ORDER BY a, s LIMIT 10", all),
        // The key isn't a column.
        ("SELECT s, a FROM t ORDER BY s < 5, s LIMIT 10", all),
        // With a filter, it depends on the rows, and it starts with a row group for each of the 3 threads. Others can
        // be on their way already once there are enough.
        ("SELECT s, a FROM t WHERE a < 500 ORDER BY s DESC LIMIT 10", 9),
        // The filter also says something about the key, so a row group can have values that aren't possible in the result.
        ("SELECT s, a FROM t WHERE s > 3000 ORDER BY s LIMIT 10", 6),
        ("SELECT s, a FROM t WHERE s < 100000 ORDER BY s DESC LIMIT 10", 6),
        ("SELECT s, a FROM t WHERE s BETWEEN 5000 AND 9000 ORDER BY s DESC LIMIT 4000", 6),
        ("SELECT a, s FROM t WHERE a BETWEEN 10 AND 20 ORDER BY a DESC, s LIMIT 100", all),
        ("SELECT w, s FROM t WHERE w IS NOT NULL ORDER BY w NULLS FIRST, s LIMIT 10", all),
        ("SELECT n, a FROM t WHERE n >= 17500000 ORDER BY n NULLS FIRST, a LIMIT 10", 6),
        // About 10 rows of each row group pass, so the first one isn't enough.
        ("SELECT s, a FROM t WHERE a < 5 ORDER BY s LIMIT 100", 40),
        // Only about 2 rows of each row group pass, 200 in total, and in any order.
        ("SELECT w, a FROM t WHERE a = 7 ORDER BY w LIMIT 110", all),
        ("SELECT w, a FROM t WHERE a = 8 ORDER BY w LIMIT 130", all),
        ("SELECT w, a FROM t WHERE a = 9 ORDER BY w LIMIT 150", all),
        ("SELECT w, a FROM t WHERE a = 7 ORDER BY w LIMIT 170", all),
        ("SELECT w, a FROM t WHERE a = 8 ORDER BY w LIMIT 140", all),
        ("SELECT w, a FROM t WHERE a = 9 ORDER BY w LIMIT 120", all),
        ("SELECT s, a FROM t WHERE a < 0 ORDER BY s LIMIT 10", all),
    ];
    check_best_row_groups(&engine, &slow, &rows, &queries);
    // Only fails for the largest number, which is in the middle of the file. It has to, although the first row group has
    // enough rows.
    let error = engine.query("SELECT s FROM t WHERE w + s <> 5 ORDER BY s LIMIT 10").unwrap_err().to_string();
    assert!(error.contains("out of range"), "{error}");
}

/// Runs queries that can read at most so many row groups. If that's certain, they have to be exactly as many.
fn check_best_row_groups(engine: &Engine, slow: &Shared, rows: &str, queries: &[(&str, usize)]) {
    let sql: Vec<String> = queries.iter().map(|(sql, _)| sql.to_string()).collect();
    let expected = expected(&format!("CREATE TABLE t AS {rows};\n"), &sql);
    for ((sql, most), expected) in queries.iter().zip(expected) {
        let before = slow.0.started.load(SeqCst);
        let result = engine.query(sql);
        wait_until("dropping the reads", || slow.0.reads.load(SeqCst) == 0);
        let columns = if sql.starts_with("SELECT n, n") { 1 } else { 2 };
        let read = (slow.0.started.load(SeqCst) - before).div_ceil(columns);
        check(sql, result, &expected);
        // The others can be skipped while the query runs, which depends on how fast the reads are.
        let is_known = !sql.contains("WHERE") && *most < 11;
        assert!(if is_known { read == *most } else { read <= *most }, "{sql}: {read} instead of {most} row groups");
    }
}

/// The same for text. Most of the first bytes are the same everywhere.
#[test]
fn only_the_row_groups_with_the_best_texts_are_read() {
    // `s` and `n` are sorted, and `n` is null in the last 10 of the 98 row groups. `long` has more in common than fits into the
    // footer, and `same` only has a single value.
    let rows = format!(
        "SELECT 'https://example.com/' || printf('%06d', i) s, (hash(i) % 1000)::INTEGER a, 'the same' same,
            CASE WHEN i < {} THEN printf('%06d', i) END n, repeat('x', 300) || printf('%06d', i) long FROM range({ROWS}) t(i)",
        88 * 2048,
    );
    let (engine, slow) = setup_with(&rows, Duration::from_millis(5), Fails::Never, 1 << 30);
    let all = ROWS.div_ceil(2048);
    let queries = [
        ("SELECT s, a FROM t ORDER BY s LIMIT 10", 1),
        ("SELECT s, a FROM t ORDER BY s DESC LIMIT 10", 1),
        ("SELECT s, a FROM t ORDER BY s DESC LIMIT 10 OFFSET 1334", 1),
        ("SELECT s, a FROM t ORDER BY s DESC LIMIT 10 OFFSET 1335", 2),
        ("SELECT s, a FROM t ORDER BY s, a LIMIT 5000", 3),
        ("SELECT n, a FROM t ORDER BY n LIMIT 10", 1),
        ("SELECT n, a FROM t ORDER BY n DESC, a LIMIT 10", 1),
        // Any of the 10 with only nulls would do, and nothing is better than null.
        ("SELECT n, n FROM t ORDER BY n NULLS FIRST LIMIT 10", 11),
        ("SELECT n, a FROM t ORDER BY n, a LIMIT 10 OFFSET 180219", all),
        ("SELECT s, a FROM t WHERE a < 500 ORDER BY s DESC LIMIT 10", 9),
        ("SELECT s, a FROM t WHERE a < 5 ORDER BY s LIMIT 100", 40),
        ("SELECT s, a FROM t WHERE s > 'https://example.com/003' ORDER BY s LIMIT 10", 6),
        // Some threads don't see until later that nothing is better than what others have.
        ("SELECT same FROM t ORDER BY same LIMIT 10", all / 2),
        // But rows with the same string are better if the next key is.
        ("SELECT same, a FROM t ORDER BY same, a DESC LIMIT 10", all),
        ("SELECT long, a FROM t ORDER BY long LIMIT 10", all),
        ("SELECT long, a FROM t ORDER BY long DESC LIMIT 10", all),
        ("SELECT a, s FROM t ORDER BY a, s LIMIT 10", all),
    ];
    check_best_row_groups(&engine, &slow, &rows, &queries);
}

/// The footer also says where the smallest and largest values can be.
#[test]
fn only_the_row_groups_with_the_smallest_and_largest_values_are_read() {
    // `s` and `n` are sorted, but `n` is null in the last 10 of the 98 row groups. `long` has more in common than fits into the footer.
    let rows = format!(
        "SELECT i::INTEGER i, 'https://example.com/' || printf('%06d', i) s, (hash(i) % 1000)::INTEGER a, 'the same' same,
            CASE WHEN i < {} THEN printf('%06d', i) END n, repeat('x', 300) || printf('%06d', i) long FROM range({ROWS}) t(i)",
        88 * 2048,
    );
    let (engine, slow) = setup_with(&rows, Duration::from_millis(5), Fails::Never, 1 << 30);
    let all = ROWS.div_ceil(2048);
    // How many columns and row groups are read, at most.
    let queries = [
        ("SELECT max(s) FROM t", 1, 1),
        ("SELECT min(s) FROM t", 1, 1),
        ("SELECT min(s), max(s) FROM t", 1, 2),
        ("SELECT min(s), max(s), min(n), max(n) FROM t", 2, 3),
        ("SELECT max(n) || '!' FROM t HAVING max(n) > '1'", 1, 1),
        ("SELECT max(long) FROM t", 1, all),
        // Some threads don't see until later that nothing is better than what others have.
        ("SELECT max(same), min(same) FROM t", 1, all / 2),
        // With a filter, it depends on the rows. It starts with a row group for each of the 3 threads, and others can be on their way already.
        ("SELECT max(s) FROM t WHERE a < 500", 2, 9),
        ("SELECT max(i) FROM t WHERE a < 500", 2, 9),
        ("SELECT min(i), max(i) FROM t WHERE a < 500", 2, 12),
        ("SELECT max(i) FROM t WHERE a < 500 AND i < 100000", 2, 9),
        ("SELECT max(i) FROM (SELECT i, a FROM t UNION ALL SELECT a, a FROM t WHERE a < 5) AS u WHERE a < 500", 2, all + 9),
        ("SELECT max(s) FROM t WHERE a < 0", 2, all),
        // Not all values of one side can be converted, as far as we know.
        ("SELECT max(x), min(x) FROM (SELECT CAST(substring(s, 21) AS INTEGER) AS x, a FROM t UNION ALL SELECT i, a FROM t) AS u WHERE a < 500", 4, all),
        ("SELECT max(x), min(x) FROM (SELECT i AS x, a FROM t UNION ALL SELECT CAST(substring(s, 21) AS INTEGER), a FROM t) AS u WHERE a < 500", 4, all),
        // The footers have the counts, and the last number.
        ("SELECT max(s), count(*) FROM t", 1, 1),
        ("SELECT count(n), max(i), min(n) || count(*) AS x, count(*) FROM t", 1, 1),
        // Then the filter isn't needed either, because all rows of these row groups pass it.
        ("SELECT count(*), max(s) FROM t WHERE i < 4096", 1, 1),
        ("SELECT count(*), max(s), min(s) FROM t WHERE i >= 4096 AND i < 100 * 2048", 1, 2),
        ("SELECT count(*), max(s) FROM t WHERE i < 5000", 2, 3),
        // Everything counts for these.
        ("SELECT max(s), sum(a) FROM t", 2, all),
        ("SELECT a % 2, max(s) FROM t GROUP BY 1 ORDER BY 1", 2, all),
    ];
    let expected = expected(&format!("CREATE TABLE t AS {rows};\n"), &queries.map(|(sql, ..)| sql.to_string()));
    for ((sql, columns, most), expected) in queries.iter().zip(expected) {
        let before = slow.0.started.load(SeqCst);
        let result = engine.query(sql);
        wait_until("dropping the reads", || slow.0.reads.load(SeqCst) == 0);
        let read = (slow.0.started.load(SeqCst) - before).div_ceil(*columns);
        check(sql, result, &expected);
        let is_known = !sql.contains("WHERE") && !sql.contains("same");
        assert!(if is_known { read == *most } else { read <= *most }, "{sql}: {read} instead of {most} row groups");
    }
    // It fails for a row that would never be read otherwise.
    let error = engine.query("SELECT min(s) FROM t WHERE i * 46117090770000 % 7 <> 3").unwrap_err().to_string();
    assert!(error.contains("out of range"), "{error}");
}

#[test]
fn row_groups_that_cannot_match_are_not_read() {
    // 10 row groups. `n` is null in the first 5, and always 7 in the others, but the last has a null.
    let rows = "SELECT range::INTEGER a, range::BIGINT b,
        CASE WHEN range >= 5 * 2048 AND range <> 20000 THEN 7 END::INTEGER n,
        range < 5000 f, CASE WHEN range < 2048 THEN range % 2 = 0 WHEN range < 6144 THEN false END g FROM range(20480)";
    let rows = rows.replace('\n', " ");
    let (engine, slow) = setup_with(&rows, Duration::ZERO, Fails::Never, 1 << 30);
    // The first and last value of a row group, and what's around them.
    let cases = [
        ("a = 5000", 1),
        ("a = 4095", 1),
        ("a = 4096", 1),
        ("a = -1", 0),
        ("a = 20480", 0),
        ("a < 4096", 2),
        ("a <= 4096", 3),
        ("a < 0", 0),
        ("a <= 0", 1),
        ("a > 4095", 8),
        ("a >= 4095", 9),
        ("a > 20479", 0),
        ("a >= 20479", 1),
        ("a IN (5, 5000, 19000)", 3),
        ("a IN (-1, 5, 20479, 20480) AND a NOT IN (7, 9)", 2),
        ("a IN (5, 5000, 19000) AND b IN (5001, 19001)", 2),
        ("a IN (5, 5000) OR a = 19000 OR 19001 = a", 3),
        ("a <> 5000", 10),
        ("a > 3000000000", 0),
        ("b < 4096", 2),
        ("b = 9223372036854775807", 0),
        ("n = 7", 5),
        ("n <> 7", 0),
        ("n < 7", 0),
        ("n > 6", 5),
        ("n <> 8", 5),
        ("f", 3),
        ("NOT f", 8),
        ("f = false", 8),
        ("f IS NOT TRUE", 8),
        ("NOT (f AND g)", 10),
        ("f OR g", 10),
        ("g", 1),
        ("NOT g", 3),
        ("g AND a > 100", 1),
    ];
    let query = |filter: &str| format!("SELECT count(*), sum(b), sum(n) FROM t WHERE {filter}");
    let queries: Vec<String> = cases.iter().map(|(filter, _)| query(filter)).collect();
    let expected = expected(&format!("CREATE VIEW t AS {rows};\n"), &queries);
    for (((filter, row_groups), query), expected) in cases.iter().zip(&queries).zip(&expected) {
        let before = slow.0.finished.load(SeqCst);
        check(query, engine.query(query), expected);
        let columns = 2 + ['a', 'f', 'g'].iter().filter(|column| filter.split(|char: char| !char.is_alphanumeric()).any(|word| word.chars().eq([**column]))).count();
        assert_eq!(slow.0.finished.load(SeqCst) - before, row_groups * columns, "{filter}");
    }
}

/// The same for text, whose bounds are shortened in the footer.
#[test]
fn row_groups_with_other_texts_are_not_read() {
    // 10 row groups with numbers from 000000 on, `n` is null in the first 5 and always the same in the others, and the start
    // of `long` doesn't fit into the footer.
    let rows = "SELECT printf('%06d', range) t, CASE WHEN range >= 5 * 2048 THEN 'same' END n,
        repeat('x', 300) || printf('%06d', range) long, range::INTEGER i FROM range(20480)";
    let rows = rows.replace('\n', " ");
    let (engine, slow) = setup_with(&rows, Duration::ZERO, Fails::Never, 1 << 30);
    let long = "x".repeat(300);
    let cases = [
        ("t = '005000'", 1),
        ("t = '004095'", 1),
        ("t = '004096'", 1),
        ("t = '00409'", 1),
        ("t = '004095x'", 0),
        ("t < '004096'", 2),
        ("t <= '004096'", 3),
        ("t > '020479'", 0),
        ("t >= '020479'", 1),
        ("t BETWEEN '004000' AND '005'", 2),
        ("t >= '004000' AND i >= 0 AND t < '0050'", 2),
        ("NOT t < '018432'", 1),
        ("t IN ('000001', '000002', '002049')", 2),
        ("t IN ('a', 'b')", 0),
        ("t LIKE '0040%'", 2),
        ("t LIKE '0040%9'", 2),
        ("t LIKE '%5'", 10),
        ("t LIKE '1%'", 0),
        ("t ILIKE '1%'", 0),
        ("t LIKE '020479'", 1),
        ("t = '000000' OR t = '002048'", 2),
        ("t = '000000' OR i = 5000", 10),
        ("t <> '005000'", 10),
        ("n <> 'same'", 0),
        ("n = 'same'", 5),
        ("n NOT LIKE 'sa%'", 0),
        ("n NOT LIKE 'sa%e'", 10),
        ("n NOT IN ('same', 'other')", 10),
        ("long > 'x'", 10),
        ("long > 'y'", 0),
        ("long < 'x'", 0),
        // It may be in any of them, as far as the footer knows.
        (&format!("long = '{long}005000'"), 10),
    ];
    let query = |filter: &str| format!("SELECT count(*), sum(i) FROM t WHERE {filter}");
    let queries: Vec<String> = cases.iter().map(|(filter, _)| query(filter)).collect();
    let expected = expected(&format!("CREATE VIEW t AS {rows};\n"), &queries);
    for (((filter, row_groups), query), expected) in cases.iter().zip(&queries).zip(&expected) {
        let before = slow.0.finished.load(SeqCst);
        check(query, engine.query(query), expected);
        assert_eq!(slow.0.finished.load(SeqCst) - before, row_groups * 2, "{filter}");
    }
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
        assert!(cancelled.elapsed() < Duration::from_millis(500), "took {:?}", cancelled.elapsed());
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

/// The usual table, and a smaller one with two row groups, which has a row for each `a` and nine others.
fn setup_joins(delay: Duration, fails: Fails) -> (Engine, [Shared; 2]) {
    let (mut engine, large) = setup(delay, fails, 1 << 30);
    let rows = "SELECT range::INTEGER a, (range % 10)::INTEGER n, 'text ' || range s FROM range(4096)";
    let small = add_file(&mut engine, "small", rows, delay, fails);
    (engine, [large, small])
}

#[test]
fn joins_only_read_what_they_need() {
    let (engine, files) = setup_joins(Duration::ZERO, Fails::Never);
    let read = |sql: &str| {
        let finished = || files.each_ref().map(|file| file.0.finished.load(SeqCst));
        let before = finished();
        engine.query(sql).unwrap();
        let after = finished();
        [after[0] - before[0], after[1] - before[1]]
    };
    let all = ROWS.div_ceil(2048);
    // The keys are all that's needed to find out which rows match. The large table only has those of the small one's first row group.
    assert_eq!(read("SELECT count(*) FROM t, small WHERE t.a = small.a"), [all, 1]);
    assert_eq!(read("SELECT sum(v) FROM t JOIN small USING (a)"), [2 * all, 1]);
    assert_eq!(read("SELECT s, count(*) FROM t JOIN small USING (a) GROUP BY s"), [all, 2]);
    assert_eq!(read("SELECT count(*) FROM t JOIN small USING (a) WHERE n = 5"), [all, 2]);
    assert_eq!(read("SELECT count(*) FROM t JOIN small ON t.a = small.a WHERE small.a < 10"), [all, 1]);
    // Without a row on one side, nothing has to be read of the other one.
    assert_eq!(read("SELECT count(*), max(v) FROM t JOIN small USING (a) WHERE s = 'text 5x'"), [0, 2]);
    assert_eq!(read("SELECT a, v FROM t JOIN small USING (a) WHERE small.a < 0"), [0, 0]);
    assert_eq!(read("SELECT a, v FROM t JOIN small USING (a) LIMIT 0"), [0, 0]);
    assert_eq!(read("SELECT v, max(s) FROM t JOIN small USING (a) WHERE s LIKE '%none' GROUP BY v ORDER BY v LIMIT 5"), [0, 2]);
}

/// The keys of a finished table say which row groups of the others can have a match.
#[test]
fn finished_tables_skip_row_groups() {
    let (mut engine, files) = setup_joins(Duration::ZERO, Fails::Never);
    let rows = format!("SELECT range::INTEGER i, printf('%06d', range) s, (range / 8)::DOUBLE f, (range % 1000)::INTEGER a FROM range({ROWS})");
    let sorted = add_file(&mut engine, "sorted", &rows, Duration::ZERO, Fails::Never);
    add_file(&mut engine, "few", "SELECT unnest([5, 100000, 7])::BIGINT k, unnest(['002047', '002049', 'x']) s", Duration::ZERO, Fails::Never);
    let read = |sql: &str| {
        let before = sorted.0.finished.load(SeqCst);
        let result = rows_of_one(&engine.query(sql).unwrap());
        (result, sorted.0.finished.load(SeqCst) - before)
    };
    // Row groups have 2048 rows, and the small table has the first 4096 numbers.
    assert_eq!(read("SELECT count(*) FROM sorted JOIN small ON i = small.a"), (4096, 2));
    assert_eq!(read("SELECT count(*) FROM sorted JOIN small ON i = small.a WHERE small.n = 5"), (410, 2));
    assert_eq!(read("SELECT count(*) FROM sorted JOIN small ON i = small.a WHERE small.s IN ('text 100', 'text 2000')"), (2, 1));
    assert_eq!(read("SELECT count(*) FROM sorted JOIN small ON i = small.a WHERE small.s IN ('text 3000', 'text 4000')"), (2, 1));
    // Most of them have no key, although they are between the smallest and the largest.
    assert_eq!(read("SELECT count(*) FROM sorted JOIN few ON i = k"), (3, 2));
    // Of strings, only these two are known.
    assert_eq!(read("SELECT count(*) FROM sorted JOIN few USING (s) WHERE k <> 7"), (2, 2));
    assert_eq!(read("SELECT count(*) FROM sorted JOIN few USING (s) WHERE k = 7"), (0, 0));
    // The numbers are the same as those of floats.
    assert_eq!(read("SELECT count(*) FROM sorted JOIN small ON f = small.a WHERE small.s IN ('text 300', 'text 301')"), (2, 1));
    // Two tables between them.
    assert_eq!(read("SELECT count(*) FROM sorted, small, t WHERE i = small.a AND small.n = t.v AND t.v = 100000"), (0, 0));
    // What a condition says about one of them counts for both.
    assert_eq!(read("SELECT count(*) FROM sorted JOIN small ON i = small.a WHERE i BETWEEN 2100 AND 2200"), (101, 1));
    assert_eq!(files[0].0.reads.load(SeqCst), 0);
}

/// The smallest and largest key of a table are known from the start, so others can use them before it's read.
#[test]
fn whole_tables_skip_row_groups() {
    let joins = JoinOptions { rule: with_last(1), ..Default::default() };
    let mut engine = make_engine(Options { threads: 3, joins, ..Default::default() });
    let rows = format!("SELECT range::INTEGER i, (range + 0.5)::DOUBLE f, -range::BIGINT n FROM range({ROWS})");
    let sorted = add_file(&mut engine, "sorted", &rows, Duration::ZERO, Fails::Never);
    add_file(&mut engine, "middle", "SELECT (5000 + range)::BIGINT k, range::DOUBLE f, NULL::INTEGER e FROM range(1000)", Duration::ZERO, Fails::Never);
    let read = |sql: &str| {
        let before = sorted.0.finished.load(SeqCst);
        let result = rows_of_one(&engine.query(sql).unwrap());
        (result, sorted.0.finished.load(SeqCst) - before)
    };
    // Row groups have 2048 rows.
    assert_eq!(read("SELECT count(*) FROM sorted JOIN middle ON i = k"), (1000, 1));
    assert_eq!(read("SELECT count(*) FROM sorted JOIN middle ON i = k WHERE i < 5010"), (10, 1));
    // They have nothing in common.
    assert_eq!(read("SELECT count(*) FROM sorted JOIN middle ON n = k"), (0, 0));
    // There could be NaN in some row group, which files don't have to mention.
    assert_eq!(read("SELECT count(*) FROM sorted JOIN middle ON sorted.f = middle.f + 0.5"), (1000, ROWS.div_ceil(2048)));
}

/// A sample only reads some of the row groups, and only if it's worth it.
#[test]
fn samples_of_remote_tables() {
    let sql = "SELECT count(*) FROM t JOIN other ON t.a = other.a WHERE t.v % 7 = 1 AND other.v % 1000 = 1";
    let run = |sample_price: usize, fails: Fails| {
        let joins = JoinOptions { sample_price, ..Default::default() };
        let mut engine = make_engine(Options { threads: 3, joins, ..Default::default() });
        let files = ["t", "other"].map(|name| add_file(&mut engine, name, &table(), Duration::from_millis(5), fails));
        let reads = || files.each_ref().map(|file| file.0.started.load(SeqCst));
        let before = reads();
        let result = engine.query(sql).map(|result| rows_of_one(&result)).map_err(|error| error.to_string());
        let after = reads();
        (result, [after[0] - before[0], after[1] - before[1]])
    };
    let all = 2 * ROWS.div_ceil(2048);
    let (expected, reads) = run(JoinOptions::default().sample_price, Fails::Never);
    assert_eq!(reads, [all; 2]);
    // 16 of the row groups, with both columns.
    let (result, reads) = run(0, Fails::Never);
    assert_eq!((&result, reads), (&expected, [all + 2 * 16; 2]));
    // If a sample can't be read, that doesn't matter yet.
    let (result, reads) = run(0, Fails::Read(10));
    assert_eq!(result, expected);
    assert!(reads.iter().all(|reads| (all + 1..=all + 2 * 16).contains(reads)), "{reads:?}");
}

#[test]
fn samples_can_be_cancelled() {
    let joins = JoinOptions { sample_price: 0, ..Default::default() };
    let mut engine = make_engine(Options { threads: 3, joins, ..Default::default() });
    let files = ["t", "other"].map(|name| add_file(&mut engine, name, &table(), Duration::from_millis(500), Fails::Never));
    let cancel = Cancel::new();
    let result = std::thread::scope(|scope| {
        let query = scope.spawn(|| engine.query_with("SELECT count(*) FROM t JOIN other USING (a) WHERE t.v % 7 = 1 AND other.v % 1000 = 1", &cancel));
        wait_until("taking samples", || files.iter().all(|file| file.0.reads.load(SeqCst) > 10));
        cancel.cancel();
        query.join().unwrap()
    });
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    wait_until("dropping the reads", || files.iter().all(|file| file.0.reads.load(SeqCst) == 0));
    // One is for the footer, and the others are for the samples. Nobody waited for all of them.
    for file in files {
        let (started, finished) = (file.0.started.load(SeqCst), file.0.finished.load(SeqCst));
        assert!(finished < started && started <= 1 + 2 * 16, "{finished} of {started} reads");
    }
}

#[test]
fn a_limit_stops_reading_joined_tables() {
    let (engine, [large, small]) = setup_joins(Duration::from_millis(5), Fails::Never);
    for sql in ["SELECT v, s FROM t JOIN small USING (a) LIMIT 10", "SELECT v, s FROM t JOIN small USING (a) WHERE n = 5 LIMIT 100"] {
        let before = large.0.started.load(SeqCst);
        let rows = engine.query(sql).unwrap().rows.len();
        wait_until("dropping the reads", || large.0.reads.load(SeqCst) == 0);
        let reads = large.0.started.load(SeqCst) - before;
        assert!(rows <= 100 && rows % 10 == 0 && rows > 0 && reads <= 2 * 9, "{reads} reads for {rows} rows of {sql}");
    }
    assert_eq!(small.0.reads.load(SeqCst), 0);
}

/// Whichever table is being read.
#[test]
fn joins_can_be_cancelled_and_fail() {
    const SQL: &str = "SELECT s, sum(v) FROM t JOIN small USING (a) GROUP BY s";
    // The small table has one read for its footer and four for its columns.
    for (file, reads) in [(1, 3), (0, 10)] {
        let (engine, files) = setup_joins(Duration::from_millis(50), Fails::Never);
        let cancel = Cancel::new();
        let result = std::thread::scope(|scope| {
            let query = scope.spawn(|| engine.query_with(SQL, &cancel));
            wait_until("reading a bit", || files[file].0.started.load(SeqCst) >= reads);
            cancel.cancel();
            query.join().unwrap()
        });
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        wait_until("dropping the reads", || files.iter().all(|file| file.0.reads.load(SeqCst) == 0));
        assert_eq!(engine.query(SQL).unwrap().rows.len(), 1000);
    }
    // The first one of these is in the small table, and the second one in the large one.
    for read in [4, 30] {
        let (engine, _) = setup_joins(Duration::from_millis(1), Fails::Read(read));
        assert_eq!(engine.query(SQL).unwrap_err().to_string(), "slow: connection lost");
    }
}

/// Small tables don't wait for each other. If the first one of them decides about the query, nobody waits for the others.
/// A large table without a delay, and three small ones where each read takes this many milliseconds. The first of them can fail.
fn with_small_tables(delays: [u64; 3], fails: Fails, threads: usize, at_once: AtOnce) -> (Engine, [Shared; 3]) {
    let joins = JoinOptions { at_once, ..Default::default() };
    let mut engine = make_engine(Options { threads, joins, ..Default::default() });
    let mut add = |name: &str, rows: usize, delay: u64, fails: Fails| {
        let columns = if name == "large" { "range::INTEGER a, range::INTEGER b, range::INTEGER c" } else { "range::INTEGER id, range::INTEGER x, range::INTEGER y" };
        add_file_with(&mut engine, name, &format!("SELECT {columns} FROM range({rows})"), [delay, delay].map(Duration::from_millis), fails)
    };
    add("large", 20_000, 0, Fails::Never);
    let files = [add("first", 100, delays[0], fails), add("second", 200, delays[1], Fails::Never), add("third", 300, delays[2], Fails::Never)];
    (engine, files)
}

#[test]
fn three_tables_are_read_at_the_same_time_or_one_by_one() {
    const THREE: &str = "SELECT count(*), sum(first.x + second.x + third.y) FROM large, first, second, third WHERE a = first.id AND b = second.id AND c = third.id";
    for (threads, at_once, expected) in [(1, AtOnce::Small, 3), (3, AtOnce::Small, 3), (1, AtOnce::Never, 1), (3, AtOnce::Never, 1)] {
        let (engine, files) = with_small_tables([200; 3], Fails::Never, threads, at_once);
        let are_read = || [0, 1, 2].map(|number| files[number].0.reads.load(SeqCst) > 0);
        let most = std::thread::scope(|scope| {
            let query = scope.spawn(|| engine.query(THREE).unwrap());
            let mut most = 0;
            while !query.is_finished() {
                // If one ends while another one starts, a single look could see both.
                let (before, after) = (are_read(), are_read());
                most = most.max((0..3).filter(|number| before[*number] && after[*number]).count());
                std::thread::yield_now();
            }
            assert_eq!(rows_of_one(&query.join().unwrap()), 100);
            most
        });
        assert_eq!(most, expected, "with {threads} threads");
    }
}

#[test]
fn small_tables_are_read_at_the_same_time() {
    const SQL: &str = "SELECT count(*), sum(second.x + second.y), sum(third.x + third.y) FROM large, first, second, third WHERE a = first.id AND b = second.id AND c = third.id AND first.x < LIMIT_OF_FIRST";
    let (engine, files) = with_small_tables([200; 3], Fails::Never, 3, AtOnce::Small);
    std::thread::scope(|scope| {
        let query = scope.spawn(|| engine.query(&SQL.replace("LIMIT_OF_FIRST", "50")).unwrap());
        wait_until("reading all three", || files.iter().all(|file| file.0.reads.load(SeqCst) > 0));
        assert_eq!(rows_of_one(&query.join().unwrap()), 50);
    });

    for (limit, fails) in [("0", Fails::Never), ("50", Fails::Read(2))] {
        let (engine, files) = with_small_tables([0, 2000, 2000], fails, 3, AtOnce::Small);
        let start = Instant::now();
        let result = engine.query(&SQL.replace("LIMIT_OF_FIRST", limit)).map(|result| rows_of_one(&result)).map_err(|error| error.to_string());
        assert_eq!(result, if limit == "0" { Ok(0) } else { Err("slow: connection lost".into()) });
        // The last column of the others takes about 2 seconds.
        assert!(start.elapsed() < Duration::from_millis(1500), "{:?}", start.elapsed());
        wait_until("dropping the reads", || files.iter().all(|file| file.0.reads.load(SeqCst) == 0));
    }
}

/// If the rows are sorted by a column of the last table, it starts with the best row groups there as well.
#[test]
fn joins_read_the_best_row_groups_first() {
    let (mut engine, _) = setup_joins(Duration::ZERO, Fails::Never);
    let rows = "SELECT (20479 - range)::INTEGER down, (range % 4096)::INTEGER a, range::BIGINT up FROM range(20480)";
    let sorted = add_file(&mut engine, "sorted", rows, Duration::from_millis(5), Fails::Never);
    // How many columns the query needs of the sorted table, the number of rows, the first number in them, and how many of the 10 row
    // groups are read at most.
    for (sql, columns, count, first, most) in [
        ("SELECT up, n FROM sorted JOIN small USING (a) ORDER BY up LIMIT 10", 2, 10, 0, 6),
        ("SELECT up, n FROM sorted JOIN small USING (a) ORDER BY up DESC LIMIT 10", 2, 10, 20479, 6),
        ("SELECT up, n FROM sorted JOIN small USING (a) WHERE n = 5 ORDER BY up LIMIT 10 OFFSET 1", 2, 10, 15, 6),
        ("SELECT down, up FROM small JOIN sorted USING (a) ORDER BY down, up LIMIT 5", 3, 5, 0, 6),
        // The key is in the other table.
        ("SELECT n, up FROM sorted JOIN small USING (a) ORDER BY n DESC, up LIMIT 5", 2, 5, 9, 10),
        ("SELECT small.a, n FROM small JOIN sorted USING (a) ORDER BY small.a LIMIT 7", 1, 7, 0, 10),
    ] {
        let before = sorted.0.started.load(SeqCst);
        let result = cells(&engine.query(sql).unwrap());
        wait_until("dropping the reads", || sorted.0.reads.load(SeqCst) == 0);
        let read = (sorted.0.started.load(SeqCst) - before).div_ceil(columns);
        assert_eq!((result.len(), result[0][0].as_ref().unwrap().number()), (count, first), "{sql}");
        assert!(read <= most, "{read} row groups instead of {most}: {sql}");
    }
}
