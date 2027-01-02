//! Queries that need more memory than they may take, and put the rest on disk. Whether they return the right results in all kinds of cases is a part of the tests about groups and
//! subqueries, and of the end-to-end suite. This is about limits, and about disks with problems.

use crate::common::*;
use runtime::{Cancel, Disk, Engine, Error, Folder, GroupOptions, JoinOptions, MemoryColumn, MemoryTable, MergeEarly, Optimization, OptimizerOptions, Options, Place, ResultOptions, SortOptions, SpillOptions, Strategy, Type, UseZstd, Value};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
    io,
    ops::Range,
    sync::{Arc, Mutex, Weak, atomic::{AtomicUsize, Ordering::Relaxed}},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Problem {
    #[default]
    None,
    /// It's full after so many bytes.
    Full(usize),
    Slow(Duration),
    /// What comes back is different.
    Broken,
    Unreadable,
}

/// A disk in memory that knows what happens to it.
#[derive(Default)]
struct Fake {
    problem: Problem,
    /// Those that were opened, some of which may be gone.
    all: Mutex<Vec<Weak<FakeDisk>>>,
    /// The most that were open at the same time, and what was written to all of them, and read again.
    most_open: AtomicUsize,
    written: Arc<AtomicUsize>,
    read: Arc<AtomicUsize>,
    /// How often something was written or read, and what's cancelled the time with this number.
    calls: Arc<AtomicUsize>,
    cancels: Option<(usize, Cancel)>,
}

struct FakeDisk {
    problem: Problem,
    calls: Arc<AtomicUsize>,
    cancels: Option<(usize, Cancel)>,
    blocks: Mutex<HashMap<u64, Vec<u8>>>,
    written: Arc<AtomicUsize>,
    read: Arc<AtomicUsize>,
}

impl Fake {
    /// No query waits for the last writes, or until the last space is given back, but that doesn't take long.
    fn is_closed_soon(&self, query: &str) {
        let start = Instant::now();
        while self.all.lock().unwrap().iter().any(|disk| disk.strong_count() > 0) {
            assert!(start.elapsed() < Duration::from_secs(5), "{query}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl FakeDisk {
    fn count(&self) {
        let call = self.calls.fetch_add(1, Relaxed) + 1;
        if let Some((_, cancel)) = self.cancels.as_ref().filter(|(at, _)| *at == call) {
            cancel.cancel();
        }
    }
}

struct Shared(Arc<Fake>);

impl Place for Shared {
    fn name(&self) -> String {
        "a fake".into()
    }

    fn open(&self) -> io::Result<Arc<dyn Disk>> {
        let disk = Arc::new(FakeDisk { problem: self.0.problem, calls: self.0.calls.clone(), cancels: self.0.cancels.clone(), blocks: Mutex::default(), written: self.0.written.clone(), read: self.0.read.clone() });
        let mut all = self.0.all.lock().unwrap();
        all.push(Arc::downgrade(&disk));
        self.0.most_open.fetch_max(all.iter().filter(|disk| disk.strong_count() > 0).count(), Relaxed);
        Ok(disk)
    }
}

impl Disk for FakeDisk {
    fn write(&self, at: u64, parts: &[&[u8]]) -> io::Result<()> {
        self.count();
        if let Problem::Slow(time) = self.problem {
            std::thread::sleep(time);
        }
        let bytes = parts.concat();
        let before = self.written.fetch_add(bytes.len(), Relaxed);
        if matches!(self.problem, Problem::Full(room) if before + bytes.len() > room) {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        self.blocks.lock().unwrap().insert(at, bytes);
        Ok(())
    }

    fn read(&self, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.count();
        self.read.fetch_add(bytes.len(), Relaxed);
        if self.problem == Problem::Unreadable {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        bytes.copy_from_slice(&self.blocks.lock().unwrap()[&at]);
        if self.problem == Problem::Broken {
            bytes[bytes.len() / 3] ^= 1;
        }
        Ok(())
    }

    fn free(&self, range: Range<u64>) {
        self.blocks.lock().unwrap().retain(|start, _| !range.contains(start));
    }
}

const ROWS: usize = 1_500_000;
const KEYS: usize = 500_000;

/// Each key comes three times, far apart from each other, and has a text of its own.
fn table() -> Vec<(String, MemoryColumn)> {
    let key = |row: usize| (row * 7919 % KEYS) as i64;
    let numbers = |number: &dyn Fn(usize) -> i64| MemoryColumn::int64(&(0..ROWS).map(number).collect::<Vec<_>>());
    let texts: Vec<Option<String>> = (0..ROWS).map(|row| Some(format!("the text of key number {}", key(row)))).collect();
    vec![("k".into(), numbers(&key)), ("v".into(), numbers(&|row| row as i64)), ("t".into(), MemoryColumn::text(&texts))]
}

fn engine_with(megabytes: usize, spill: SpillOptions, table: &[(String, MemoryColumn)]) -> InTime {
    let mut engine = make_engine(Options { query_memory: megabytes << 20, spill, record: true, ..options() });
    engine.add("t", MemoryTable::new(table.to_vec()));
    engine.into()
}

fn numbers(result: &runtime::QueryResult) -> Vec<i64> {
    result.rows.iter().next().unwrap().map(|value| if let Some(Value::Integer(number)) = value { number } else { panic!("{value:?}") }).collect()
}

/// These need far more memory than the limit, and only work with a disk. Nothing is left there after that.
#[test]
fn groups_that_do_not_fit() {
    let table = table();
    let all = ROWS as i64;
    let sum = all * (all - 1) / 2;
    let queries = [
        ("SELECT count(*), sum(n), sum(s), min(n) FROM (SELECT k, count(*) AS n, sum(v) AS s FROM t GROUP BY k)", vec![KEYS as i64, all, sum, 3]),
        ("SELECT count(*), sum(n), sum(s), max(length(t)) FROM (SELECT t, count(*) AS n, sum(v) AS s FROM t GROUP BY t)", vec![KEYS as i64, all, sum, 29]),
        ("SELECT count(*), sum(l), sum(n) FROM (SELECT k, length(max(t || '!')) AS l, count(*) AS n FROM t GROUP BY k)", vec![KEYS as i64, (0..KEYS).map(|key| format!("the text of key number {key}!").len() as i64).sum(), all]),
        // The different values are groups as well.
        ("SELECT count(DISTINCT t), count(DISTINCT k), count(*) FROM t", vec![KEYS as i64, KEYS as i64, all]),
        ("SELECT max(n), sum(n), count(*) FROM (SELECT k % 7 AS k, count(DISTINCT t) AS n FROM t GROUP BY 1)", vec![KEYS.div_ceil(7) as i64, KEYS as i64, 7]),
        // Every row is a group.
        ("SELECT count(*), sum(v) FROM (SELECT DISTINCT v, k, t FROM t)", vec![all, sum]),
    ];
    let folder = Directory::new("spilling");
    let (mut on_disk, mut failed) = (0, 0);
    for (sql, expected) in queries {
        assert!(matches!(engine_with(16, SpillOptions::default(), &table).query(sql), Err(Error::QueryMemory(_))), "{sql}");
        for megabytes in [40, 60] {
            let fake = Arc::new(Fake::default());
            // With a tiny share for each thread, even partitions that were never written are split.
            let places: [(Arc<dyn Place>, usize); 2] = [(Arc::new(Shared(fake.clone())), 1 << 20), (Arc::new(Folder(folder.0.clone())), 64 << 10)];
            for (to, least) in places {
                let spill = SpillOptions { to: Some(to), least, ..Default::default() };
                let result = match query_in_time(&engine_with(megabytes, spill, &table), sql, 60) {
                    // That's close to the smallest limit, so it depends on what threads do at the same moment.
                    Err(Error::QueryMemory(_)) if megabytes == 40 => {
                        failed += 1;
                        continue;
                    }
                    result => result.unwrap_or_else(|error| panic!("{sql} with {megabytes} MB: {error}")),
                };
                assert_eq!(numbers(&result), expected, "{sql} with {megabytes} MB");
                on_disk += (megabytes == 40 && result.record.iter().any(|note| note.text.contains("partitions went to disk"))) as usize;
            }
            fake.is_closed_soon(sql);
            assert!(fake.most_open.load(Relaxed) <= 1);
        }
        assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 0);
    }
    // If a thread merges its partitions early enough, the smallest ones sometimes fit.
    assert!(on_disk >= 6 && failed <= 2, "of 12, {on_disk} went to disk, and {failed} failed");
}

/// Sorted rows go to a file part by part, so with a disk, they never have to fit into memory.
#[test]
fn sorted_rows_that_do_not_fit() {
    let table = table();
    let folder = Directory::new("spilling-sorts");
    let path = folder.0.join("sorted.parquet");
    let run = |sql: &str, order: &str, wanted: Range<usize>, is_file: bool| {
        // By the number of the row, which comes last in each order.
        let mut expected: Vec<usize> = (0..ROWS).collect();
        let key = |row: usize| row * 7919 % KEYS;
        match order {
            "t DESC, v" => expected.sort_by_cached_key(|row| (std::cmp::Reverse(key(*row).to_string()), *row)),
            "k, v DESC" => expected.sort_by_key(|row| (key(*row), std::cmp::Reverse(*row))),
            _ => panic!("{order}"),
        }
        assert!(matches!(engine_with(60, SpillOptions::default(), &table).query(sql), Err(Error::QueryMemory(_))), "{sql}");
        let fake = Arc::new(Fake::default());
        let result = query_in_time(&engine_with(60, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table), sql, 60).unwrap();
        assert!(result.record.iter().any(|note| note.text.contains("ranges of sorted rows went to disk")), "{sql}");
        fake.is_closed_soon(sql);
        let result = if is_file { crate::common::engine().query(&format!("SELECT * FROM '{}'", path.display())).unwrap() } else { result };
        assert_eq!(result.rows.len(), wanted.len());
        for (row, expected) in result.rows.iter().zip(&expected[wanted]) {
            let cells: Vec<String> = row.map(|value| value.unwrap().to_string()).collect();
            assert_eq!(cells, [expected.to_string(), key(*expected).to_string(), format!("the text of key number {}", key(*expected))], "{sql}");
        }
        fake
    };
    for order in ["t DESC, v", "k, v DESC"] {
        run(&format!("COPY (SELECT v, k, t FROM t ORDER BY {order}) TO '{}'", path.display()), order, 0..ROWS, true);
        // Half of all rows, which is fewer than each thread would keep otherwise.
        run(&format!("COPY (SELECT v, k, t FROM t ORDER BY {order} LIMIT 700000) TO '{}'", path.display()), order, 0..700_000, true);
        // Only a few of the ranges have these.
        let fake = run(&format!("SELECT v, k, t FROM t ORDER BY {order} LIMIT 10 OFFSET 1400000"), order, 1_400_000..1_400_010, false);
        let [written, read] = [&fake.written, &fake.read].map(|bytes| bytes.load(Relaxed));
        assert!(read > 0 && read < written / 4, "{read} of {written} bytes were read");
    }
}

/// If a query works with little memory, because most of it goes to disk, it also has to work with more. Just before everything fits, something can still need a lot of memory at once, when all rows are
/// there already: a copy for sorting, or the index of a stored table. `least` says from which limit on each query has to work.
fn every_limit_is_enough(limits: impl Iterator<Item = usize> + Clone, times: usize) {
    let table = table();
    let joined = "FROM t AS a JOIN t AS b ON b.v = a.v + 1";
    let mut wrong = vec![];
    for (least, sql) in [
        (16, "SELECT v, k FROM t ORDER BY v DESC LIMIT 1 OFFSET 1400000".to_string()),
        (40, "SELECT v, t FROM t ORDER BY t, v LIMIT 1 OFFSET 1400000".into()),
        // The table is in the same order, or the other way around.
        (30, "SELECT v, t FROM t ORDER BY v LIMIT 1 OFFSET 1400000".into()),
        (30, "SELECT v, t, k FROM t ORDER BY v DESC LIMIT 1 OFFSET 1400000".into()),
        (40, "SELECT count(*), sum(n) FROM (SELECT v, t, count(*) AS n FROM t GROUP BY v, t)".into()),
        (40, format!("SELECT count(*), sum(a.v % 1000 * (b.v % 1000)), max(b.t) {joined}")),
        (60, "WITH g AS (SELECT v % 700000 AS x, count(*) AS n, max(t) AS t FROM t GROUP BY 1) SELECT count(*), sum(g.n), max(h.t) FROM g JOIN g AS h ON h.x = g.x + 1".into()),
        (24, "SELECT count(*), sum(n) FROM (SELECT row_number() OVER (PARTITION BY k ORDER BY v) AS n FROM t)".into()),
        (24, "SELECT count(*), sum(m)::BIGINT FROM (SELECT k, median(v) AS m FROM t GROUP BY k)".into()),
        (60, "SELECT count(*), max(l) FROM (SELECT lag(t) OVER (PARTITION BY k ORDER BY v) AS l FROM t)".into()),
        (24, "SELECT count(*), sum(s % 1000), max(n), max(r) FROM (SELECT sum(v) OVER w AS s, row_number() OVER w AS n, rank() OVER w AS r FROM t WINDOW w AS (ORDER BY k))".into()),
        (24, "SELECT count(*), sum(n) FROM (SELECT row_number() OVER () AS n, v FROM t) WHERE v >= 0".into()),
        (60, "SELECT count(*), max(l), sum(n) FROM (SELECT lag(t) OVER w AS l, row_number() OVER w AS n FROM t WINDOW w AS (ORDER BY t, v))".into()),
        (80, format!("SELECT b.k, count(*) AS n, max(a.t) AS m {joined} GROUP BY b.k ORDER BY n, b.k DESC LIMIT 1 OFFSET 400000")),
        // What's left of each group goes to another grouping while the sorted rows are still there.
        (50, "SELECT count(*), sum(length(s)) FROM (SELECT k, string_agg(t, ',') AS s FROM t GROUP BY k)".into()),
        (50, "SELECT count(*), sum(length(s)), sum(n) FROM (SELECT k, string_agg(t, ',') AS s, count(*) AS n FROM t GROUP BY k)".into()),
    ] {
        let expected = sorted(&engine_with(2000, SpillOptions::default(), &table).query(&sql).unwrap());
        let (mut on_disk, mut failed) = (vec![], vec![]);
        for megabytes in limits.clone().filter(|megabytes| *megabytes >= least) {
            for _ in 0..times {
                let spill = SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), ..Default::default() };
                match query_in_time(&engine_with(megabytes, spill, &table), &sql, 60) {
                    Err(Error::QueryMemory(_)) => failed.push(megabytes),
                    result => {
                        let result = result.unwrap_or_else(|error| panic!("{sql} with {megabytes} MB: {error}"));
                        assert_eq!(sorted(&result), expected, "{sql} with {megabytes} MB");
                        on_disk.push(result.record.iter().any(|note| note.text.contains("went to disk")));
                    }
                }
            }
        }
        if !failed.is_empty() {
            wrong.push(format!("{sql} needs more than {failed:?} MB"));
        }
        // Otherwise, the limits are about something else.
        if !on_disk.first().is_some_and(|first| *first) || on_disk.last().is_some_and(|last| *last) {
            wrong.push(format!("{sql}: whether something is on disk: {on_disk:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn some_limits() {
    every_limit_is_enough([16, 20, 24, 30, 40, 50, 60, 70, 80, 100, 130, 170, 300].into_iter(), 1);
}

/// The same for far more of them, which takes some minutes.
#[test]
#[ignore]
fn all_limits() {
    every_limit_is_enough((12..100).step_by(4).chain((100..=300).step_by(10)), 3);
}

/// Medians, texts and lists of whole groups sort the rows by group, one part after the other.
#[test]
fn sorted_groups_that_do_not_fit() {
    let table = table();
    let all = ROWS as i64;
    // The rows of a key are the same number apart, and so the one in the middle is the average.
    let sum = (0..all).sum::<i64>();
    let largest_two: i64 = (0..KEYS as i64).map(|key| 2 * key + 3 * KEYS as i64).sum();
    for (megabytes, sql, expected) in [
        (80, "SELECT count(*), sum(m)::BIGINT FROM (SELECT t, median(v) AS m FROM t GROUP BY t)", vec![KEYS as i64, sum / 3]),
        (80, "SELECT count(*), sum(a[1] + a[2]), sum(array_length(a)) FROM (SELECT t, max(v, 2) AS a FROM t GROUP BY t)", vec![KEYS as i64, largest_two, 2 * KEYS as i64]),
        // Without an order, they're in the one of the table.
        (40, "SELECT count(*), sum(a[1] + a[3] - 2 * a[2]), sum(array_length(a)) FROM (SELECT k, array_agg(v) AS a FROM t GROUP BY k)", vec![KEYS as i64, 0, all]),
    ] {
        assert!(matches!(engine_with(megabytes, SpillOptions::default(), &table).query(sql), Err(Error::QueryMemory(_))), "{sql}");
        let fake = Arc::new(Fake::default());
        let spill = SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() };
        let result = query_in_time(&engine_with(megabytes, spill, &table), sql, 60).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(numbers(&result), expected, "{sql}");
        assert!(result.record.iter().any(|note| note.text.contains("rows that are sorted for groups went to disk")), "{sql}: {}", note_of(&result));
        fake.is_closed_soon(sql);
    }
}

/// After a join, several rows have the same place in the table, so the texts of a group can have any order. They still have to be the same ones.
#[test]
fn texts_of_joined_rows_that_do_not_fit() {
    let table = table();
    // The keys in the first, third and last text of a group, once its texts are sorted.
    let number = |place: usize| format!("split_part(split_part(parts, ',', {place}), ' ', 6)::BIGINT");
    let sql = "SELECT count(*), sum(length(s)), sum(number(1) * 7 + number(3) + number(5) * (k % 1000)), count(*) FILTER (WHERE c = 'a text of the query') FROM (
        SELECT *, array_to_string(list_sort(string_split(s, ',')), ',') AS parts FROM (
            SELECT a.k, CASE WHEN count(*) > 4 THEN 'a text of the query' ELSE 'another text of the query' END AS c, string_agg(b.t, ',') AS s FROM t AS a JOIN (SELECT v % 20000 AS x, t FROM t WHERE v < 100000) AS b ON b.x = a.v % 20000 WHERE a.v < 500000 GROUP BY a.k))".replace("number(1)", &number(1)).replace("number(3)", &number(3)).replace("number(5)", &number(5));
    let sql = &sql;
    let expected = engine_with(2000, SpillOptions::default(), &table).query(sql).unwrap();
    assert!(matches!(engine_with(130, SpillOptions::default(), &table).query(sql), Err(Error::QueryMemory(_))));
    let fake = Arc::new(Fake::default());
    let result = query_in_time(&engine_with(130, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table), sql, 60).unwrap();
    assert_eq!(sorted(&result), sorted(&expected));
    let notes = note_of(&result);
    assert!(notes.contains("sorts rows by their place in the table") && notes.contains("rows that are sorted for groups went to disk"), "{notes}");
    fake.is_closed_soon(sql);
}

/// Groups of other groups only keep the texts that they need themselves. All of the others were on disk, and are too many for the memory. With everything there, they'd share them.
#[test]
fn texts_of_groups_in_groups() {
    let table = table();
    let all = ROWS as i64;
    // Of all keys with the same last three digits, the one whose text comes last.
    let last: i64 = (0..1000).map(|end| (end..KEYS).step_by(1000).map(|key| key.to_string()).max().unwrap().parse::<i64>().unwrap()).sum();
    for (megabytes, sql, expected) in [
        // The key of all of them, and one that gets better all the time. Lengths would still be right if the bytes of a text were gone.
        (60, "SELECT count(*), sum(n), sum((t = 'the text of key number ' || k)::INTEGER) FROM (SELECT t, min(k) AS k, count(DISTINCT v) AS n FROM t GROUP BY t)", vec![KEYS as i64, all, KEYS as i64]),
        (60, "SELECT count(*), sum(split_part(s, 'the text of key number ', 2)::BIGINT), sum(n) FROM (SELECT k % 1000 AS k, max(t) AS s, count(*) AS n FROM (SELECT k, v, max(t) AS t FROM t GROUP BY k, v) GROUP BY 1)", vec![1000, last, all]),
        (60, "SELECT (max(t) = 'the text of key number 99999')::INTEGER, (min(t) = 'the text of key number 0')::INTEGER, count(*) FROM (SELECT k, v, max(t) AS t FROM t GROUP BY k, v)", vec![1, 1, all]),
        (130, "SELECT max(length(s)), (max(s) > 'the text of key number 99999')::INTEGER, count(*) FROM (SELECT k, string_agg(t, ',') AS s FROM t GROUP BY k)", vec![89, 1, KEYS as i64]),
    ] {
        let fake = Arc::new(Fake::default());
        let result = query_in_time(&engine_with(megabytes, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table), sql, 60).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(numbers(&result), expected, "{sql}");
        assert!(result.record.iter().any(|note| note.text.contains("partitions went to disk")), "{sql}: {}", note_of(&result));
        fake.is_closed_soon(sql);
    }
}

/// Window functions calculate one part of the rows after the other, and what they return can go to disk as well.
#[test]
fn windows_that_do_not_fit() {
    let table = table();
    let folder = Directory::new("spilling-windows");
    // The rows of each key, in their order.
    let mut of_key: Vec<Vec<i64>> = vec![vec![]; KEYS];
    (0..ROWS).for_each(|row| of_key[row * 7919 % KEYS].push(row as i64));
    let sum = |of: &dyn Fn(&[i64]) -> i64| of_key.iter().map(|rows| of(rows)).sum::<i64>();
    let running = sum(&|rows| rows.iter().scan(0, |all, row| { *all += row; Some(*all) }).sum());
    let all = ROWS as i64;
    for (megabytes, sql, expected) in [
        (60, "SELECT count(*), sum(n), sum(s), max(length(t)) FROM (SELECT t, row_number() OVER w AS n, sum(v) OVER w AS s FROM t WINDOW w AS (PARTITION BY k ORDER BY v))", vec![all, 6 * KEYS as i64, running, 29]),
        (80, "SELECT count(*), sum(n), count(l), min(length(l)) FROM (SELECT count(*) OVER (PARTITION BY t) AS n, lag(t) OVER (PARTITION BY t ORDER BY v DESC) AS l FROM t)", vec![all, 9 * KEYS as i64, all - KEYS as i64, 24]),
        // The result is read twice, and has all columns.
        (80, "WITH w AS (SELECT *, row_number() OVER (PARTITION BY k ORDER BY v) AS m FROM t) SELECT count(*), sum(a.m), max(length(b.t)) FROM w AS a JOIN w AS b ON b.v = a.v", vec![all, 6 * KEYS as i64, 29]),
        // Threads leave out rows that can't be among the best ones, as long as they know those.
        (80, "SELECT count(*), sum(v), max(length(t)) FROM (SELECT * FROM t QUALIFY row_number() OVER (PARTITION BY k ORDER BY v DESC) <= 2)", vec![2 * KEYS as i64, sum(&|rows| rows[1] + rows[2]), 29]),
        // Without any partitions, one range after the other is calculated. These functions only need a few other rows, and sums over all before.
        (16, "SELECT count(*), sum(n), sum((n = v + 1)::INTEGER) FROM (SELECT v, row_number() OVER (ORDER BY v) AS n FROM t)", vec![all, all * (all + 1) / 2, all]),
        (16, "SELECT count(*), sum(n), sum((s = n * (2 * 1500000 - n - 1) // 2)::INTEGER) FROM (SELECT row_number() OVER w AS n, sum(v) OVER w AS s FROM t WINDOW w AS (ORDER BY v DESC))", vec![all, all * (all + 1) / 2, all]),
        (60, "SELECT count(*), count(l), sum((l < t)::INTEGER), sum((a = v + 1)::INTEGER) FROM (SELECT v, t, lag(t) OVER (ORDER BY t, v) AS l, lead(v) OVER (ORDER BY v) AS a FROM t)", vec![all, all - 1, KEYS as i64 - 1, all - 1]),
        (16, "SELECT count(*), max(r), max(d), sum((r = 3 * k + 1)::INTEGER), sum((d = k + 1)::INTEGER), sum((c = 3 * k + 3)::INTEGER) FROM (SELECT k, rank() OVER w AS r, dense_rank() OVER w AS d, count(*) OVER w AS c FROM t WINDOW w AS (ORDER BY k))", vec![all, all - 2, KEYS as i64, all, all, all]),
        (16, "SELECT count(*), sum((f = 0)::INTEGER), sum((s = least(v, 3) + 1)::INTEGER) FROM (SELECT v, first_value(v) OVER (ORDER BY v) AS f, count(*) OVER (ORDER BY v ROWS 3 PRECEDING) AS s FROM t)", vec![all, all, all]),
        // Each of these partitions has to fit, but not all of them together.
        (80, "SELECT count(*), max(n), sum(n) FROM (SELECT row_number() OVER (PARTITION BY v % 20 ORDER BY t, v) AS n FROM t)", vec![all, all / 20, all / 20 * (all / 20 + 1) / 2 * 20]),
    ] {
        assert!(matches!(engine_with(megabytes, SpillOptions::default(), &table).query(sql), Err(Error::QueryMemory(_))), "{sql}");
        let fake = Arc::new(Fake::default());
        let places: [Arc<dyn Place>; 2] = [Arc::new(Shared(fake.clone())), Arc::new(Folder(folder.0.clone()))];
        for to in places {
            let result = query_in_time(&engine_with(megabytes, SpillOptions { to: Some(to), ..Default::default() }, &table), sql, 60).unwrap_or_else(|error| panic!("{sql}: {error}"));
            assert_eq!(numbers(&result), expected, "{sql}");
            assert!(result.record.iter().any(|note| note.text.contains("rows for window functions went to disk")), "{sql}: {}", note_of(&result));
        }
        fake.is_closed_soon(sql);
        assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 0);
    }
}

/// Without any order, rows have the one of their table, and that may not depend on how much memory there is. Nobody promises it in SQL, but that's how people number the lines of a file.
#[test]
fn windows_in_the_order_of_the_table() {
    let (table, all) = (table(), ROWS as i64);
    let folder = Directory::new("spilling-order");
    let file = folder.0.join("t.parquet");
    engine_with(2000, SpillOptions::default(), &table).query(&format!("COPY t TO '{}'", file.display())).unwrap();
    for (of, expected) in [
        ("sum((n = v + 1)::INTEGER) FROM (SELECT v, row_number() OVER () AS n FROM t)", all),
        ("sum((n = v // 4 + 1)::INTEGER) FROM (SELECT v, row_number() OVER () AS n FROM t WHERE v % 4 = 3)", all / 4),
        ("sum((l = v - 1)::INTEGER) FROM (SELECT v, lag(v) OVER () AS l FROM t)", all - 1),
        ("sum((s = v * (v + 1) // 2)::INTEGER) FROM (SELECT v, sum(v) OVER (ROWS UNBOUNDED PRECEDING) AS s FROM t)", all),
        // Each key comes once in each third of the table.
        ("sum((n = v // 500000 + 1)::INTEGER) FROM (SELECT v, row_number() OVER (PARTITION BY k) AS n FROM t)", all),
    ] {
        for from in ["t".to_string(), format!("'{}'", file.display())] {
            let sql = format!("SELECT {of}").replace("FROM t", &format!("FROM {from}"));
            assert_eq!(numbers(&engine_with(2000, SpillOptions::default(), &table).query(&sql).unwrap()), [expected], "{sql}");
            for megabytes in [16, 24, 40] {
                let to: Arc<dyn Place> = Arc::new(Shared(Arc::default()));
                let result = query_in_time(&engine_with(megabytes, SpillOptions { to: Some(to), ..Default::default() }, &table), &sql, 60);
                match result {
                    // Reading the file takes some of it as well.
                    Err(Error::QueryMemory(_)) if megabytes < 40 => {}
                    result => {
                        let result = result.unwrap_or_else(|error| panic!("{sql} with {megabytes} MB: {error}"));
                        assert_eq!(numbers(&result), [expected], "{sql} with {megabytes} MB: {}", note_of(&result));
                        assert!(megabytes > 16 || note_of(&result).contains("went to disk"), "{sql}: {}", note_of(&result));
                    }
                }
            }
        }
    }
}

/// What can't use the disk says what it is, but only if there's a disk.
#[test]
fn what_has_to_fit() {
    let table = table();
    for (sql, expected) in [
        ("SELECT count(*), max(n) FROM (SELECT nth_value(v, 500000) OVER (ORDER BY k, v) AS n FROM t)", "All rows have to fit there, because these window functions have no `PARTITION BY`."),
        ("SELECT count(*), sum(n) FROM (SELECT row_number() OVER (PARTITION BY v % 2 ORDER BY t, v) AS n FROM t)", "All 750,000 rows of one partition have to fit there"),
        ("SELECT count(*), sum(n) FROM (SELECT rank() OVER (ORDER BY k % 2) AS n, t FROM t) WHERE t <> ''", "All 750,000 rows with the same place in the order of a window function have to fit there"),
        ("SELECT count(*), sum(length(s)) FROM (SELECT k % 2 AS k, string_agg(t, ',' ORDER BY v) AS s FROM t GROUP BY 1)", "All 750,000 rows of one group have to fit there"),
        ("SELECT median(v), median(v * k) FROM t", "All values have to fit there, because there's no `GROUP BY`"),
        ("WITH RECURSIVE r AS (SELECT v, k, 1 AS n FROM t UNION ALL SELECT v, k, n + 1 FROM r WHERE n < 3) SELECT count(*), sum(v), sum(k) FROM r", "All rows of a `WITH RECURSIVE` have to fit there"),
        ("SELECT count(*), max(b.t) FROM t AS a ASOF JOIN t AS b ON a.k = b.k AND a.v >= b.v", "The joined table `t` has to fit there"),
    ] {
        let error = |spill: SpillOptions| query_in_time(&engine_with(20, spill, &table), sql, 60).map(|result| numbers(&result)).unwrap_err();
        let with_disk = error(SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), ..Default::default() });
        assert!(matches!(&with_disk, Error::MustFit { .. }) && with_disk.to_string().contains(expected), "{sql}: {with_disk}");
        assert!(matches!(error(SpillOptions::default()), Error::QueryMemory(_)), "{sql}");
    }
}

/// How much of the disk a query may take at the same time. That includes temporary tables of the statements before it, as long as they're there.
#[test]
fn limits_of_the_disk() {
    let table = table();
    let run = |sql: &str, limit: Option<u64>| {
        let fake = Arc::new(Fake::default());
        let spill = SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), limit, ..Default::default() };
        let result = query_in_time(&engine_with(40, spill, &table), sql, 60);
        (result.map(|result| numbers(&result)), fake.written.load(Relaxed) as u64)
    };
    let groups = "SELECT count(*), sum(s) FROM (SELECT t, sum(v) AS s FROM t GROUP BY t)";
    let other = "CREATE TEMP TABLE w AS SELECT v, k, t FROM t";
    let (expected, of_groups) = run(groups, None);
    let of_other = run(&format!("{other}; SELECT 1"), None).1;
    // About half of what the groups write is there at the same time.
    let most = of_other + of_groups / 4;
    assert_eq!(run(groups, Some(most)).0.unwrap(), expected.unwrap());
    assert_eq!(run(&format!("{other}; DROP TABLE w; {groups}"), Some(most)).0.unwrap(), run(groups, None).0.unwrap());
    for (sql, limit) in [(groups, of_groups / 4), (&format!("{other}; SELECT 1"), of_other / 4), (&format!("{other}; {groups}"), most)] {
        let error = run(sql, Some(limit)).0.unwrap_err();
        assert!(matches!(error, Error::DiskLimit(most) if most == limit), "{sql}: {error}");
    }
}

/// Results that other parts of the statement read, with too little memory for them. They have to be the same as with enough of it.
#[test]
fn stored_results_that_do_not_fit() {
    let table = table();
    let groups = "WITH g AS (SELECT v % 700000 AS x, count(*) AS n, max(t) AS t FROM t GROUP BY 1)";
    // A chunk is full after some hundred of these texts.
    let long = "WITH g AS (SELECT v, [v, v + 1] AS l, max(repeat(t, 15)) AS r FROM t WHERE v < 80000 GROUP BY 1, 2)";
    let different = |operator: &str, other: &str| format!("WITH g AS (SELECT v, t FROM t WHERE v % 3 > 0 {operator} SELECT v, t FROM t WHERE v % 5 {other}) SELECT count(*), sum(g.v), max(h.t) FROM g JOIN g AS h ON h.v = g.v + 5");
    for sql in [
        // Read twice, with all columns, or only some of them.
        format!("{groups} SELECT count(*), sum(g.n), max(h.t), min(g.t) FROM g JOIN g AS h ON h.x = g.x + 1"),
        format!("{groups} SELECT (SELECT sum(n) FROM g), (SELECT max(t) FROM g), count(*) FROM g WHERE x % 7 = 0"),
        // Whoever reads them stops early.
        format!("{groups} SELECT count(*), (SELECT count(t) FROM g) FROM (SELECT t FROM g LIMIT 1000)"),
        // Single rows are read again.
        format!("{groups} SELECT count(*), sum(x), max(t), (SELECT count(*) FROM g) FROM (SELECT DISTINCT ON (x % 1000) * FROM g ORDER BY x % 1000, x DESC)"),
        different("INTERSECT", "> 0"),
        different("EXCEPT", "= 0"),
        format!("{long} SELECT count(*), max(g.r), sum(length(h.r)), sum(h.l[1]) FROM g JOIN g AS h ON h.v = g.v + 1"),
    ] {
        let expected = engine_with(2000, SpillOptions::default(), &table).query(&sql).unwrap();
        let fake = Arc::new(Fake::default());
        let result = engine_with(80, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table).query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(sorted(&result), sorted(&expected), "{sql}");
        assert!(result.record.iter().any(|note| note.text.contains("chunks of this result went to disk")), "{sql}: {}", note_of(&result));
        drop(result);
        fake.is_closed_soon(&sql);
    }
}

/// Results that somebody prints. They don't have to be there all at once.
#[test]
fn printed_results_that_do_not_fit() {
    let table = table();
    let key = |v: usize| v * 7919 % KEYS;
    let text = |v: usize| format!("the text of key number {}", key(v));
    let of_row = |v: usize| vec![v.to_string(), key(v).to_string(), text(v), format!("[{v}, NULL]"), if v % 3 == 0 { "NULL".into() } else { "this text is a part of the query".into() }];
    let columns = "v, k, t, [v, NULL] AS l, CASE WHEN v % 3 > 0 THEN 'this text is a part of the query' END AS c";
    for (sql, count, place) in [
        (format!("SELECT {columns} FROM t"), ROWS, &(|row| row) as &dyn Fn(usize) -> usize),
        (format!("SELECT {columns} FROM t ORDER BY v DESC"), ROWS, &|row| ROWS - 1 - row),
        (format!("SELECT {columns} FROM t WHERE v % 5 = 2 ORDER BY v DESC OFFSET 1000"), ROWS / 5 - 1000, &|row| ROWS - 3 - 5 * (row + 1000)),
    ] {
        assert!(matches!(engine_with(40, SpillOptions::default(), &table).query(&sql), Err(Error::QueryMemory(_))), "{sql}");
        let fake = Arc::new(Fake::default());
        let result = query_in_time(&engine_with(40, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table), &sql, 60).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert!(note_of(&result).contains("chunks of this result went to disk"), "{sql}: {}", note_of(&result));
        assert_eq!(result.rows.len(), count);
        let check = |rows: &runtime::Rows, first: usize| rows.iter().enumerate().map(|(row, values)| {
            let values: Vec<String> = values.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect();
            assert_eq!(values, of_row(place(first + row)), "row {} of {sql}", first + row);
        }).count();
        let (mut done, mut most) = (0, 0);
        result.rows.in_parts(|rows| {
            let of_part = check(rows, done);
            (done, most) = (done + of_part, most.max(of_part));
            Ok::<_, Error>(())
        }).unwrap();
        assert!(done == count && most < count / 5, "{done} rows of {count}, and up to {most} at once: {sql}");
        // Only the first and last ones, or some that start in the middle of a chunk.
        for range in [0..20, count - 20..count, 2047..2050, 70_001..70_003, 5..5] {
            let (mut row, last) = (range.start, range.end);
            result.rows.each_in(range, |values| {
                let values: Vec<String> = values.into_iter().map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect();
                assert_eq!(values, of_row(place(row)), "row {row} of {sql}");
                row += 1;
                Ok::<_, Error>(())
            }).unwrap();
            assert_eq!(row, last);
        }
        // Whoever has enough memory can still ask for all of them, and as often as they want.
        assert_eq!([check(&result.rows, 0), result.rows.iter().count()], [count; 2]);
        drop(result);
        fake.is_closed_soon(&sql);
    }
}

/// A result can be read once the engine is gone, and with it the threads that write to the disk. What these haven't started by then is lost, and whoever reads it would wait forever. So everything is
/// on disk once a query is done.
#[test]
fn results_outlive_the_engine() {
    let fake = Arc::new(Fake { problem: Problem::Slow(Duration::from_millis(20)), ..Default::default() });
    let engine = engine_with(2000, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), from: 0, ..Default::default() }, &table());
    let result = engine.query("SELECT v, t FROM t").unwrap();
    let written = fake.written.load(Relaxed);
    drop(engine);
    assert!(written > 0 && fake.written.load(Relaxed) == written, "the last blocks came after the result");
    assert_eq!(result.rows.iter().count(), ROWS);
}

/// Tables that stay for all later statements of a call. These still have to get some memory.
#[test]
fn temporary_tables_that_do_not_fit() {
    let (table, all, keys) = (table(), ROWS as i64, KEYS as i64);
    let sum = all * (all - 1) / 2;
    for (sql, expected) in [
        (
            "CREATE TEMP TABLE w AS SELECT v, k, t, [v, k] AS l FROM t; SELECT count(*), sum(v), sum((t = 'the text of key number ' || k)::INTEGER), sum(l[1]), sum((l[2] = k)::INTEGER) FROM w",
            vec![all, sum, all, sum, all],
        ),
        (
            "CREATE TEMP TABLE w AS SELECT v, k, t FROM t; CREATE TEMP TABLE u AS SELECT k, count(*) AS n, max(t) AS t, CASE WHEN count(*) = 3 THEN 'this text is a part of the query' END AS c FROM w GROUP BY k;
             SELECT count(*), sum(n), sum((w.t = u.t)::INTEGER), sum((c = 'this text is a part of the query')::INTEGER) FROM w JOIN u ON u.k = w.k",
            vec![all, 3 * all, all, all],
        ),
        (
            "CREATE TEMP TABLE w AS SELECT v, t FROM t ORDER BY v DESC; CREATE TEMP TABLE u AS SELECT * FROM w; DROP TABLE w; SELECT count(DISTINCT t), count(*), (SELECT v FROM u LIMIT 1) FROM u",
            vec![keys, all, all - 1],
        ),
    ] {
        assert!(matches!(engine_with(60, SpillOptions::default(), &table).query(sql), Err(Error::QueryMemory(_))), "{sql}");
        let fake = Arc::new(Fake::default());
        let result = query_in_time(&engine_with(60, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table), sql, 60).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(numbers(&result), expected, "{sql}");
        assert!(fake.written.load(Relaxed) > 0);
        drop(result);
        fake.is_closed_soon(sql);
    }
}

/// Only once all tables of a join are stored, it's known that sums need 128 bits. That's right before threads make the columns of the result.
#[test]
fn stored_results_with_large_sums() {
    let table = table();
    let sums = "WITH g AS (SELECT v % 100000 AS x, sum(v::DECIMAL(18, 0) + 900000000000000000) AS s, max(t) AS t FROM t JOIN (SELECT DISTINCT k AS j FROM t) ON j = k GROUP BY 1)";
    let sql = format!("{sums} SELECT g.x, g.s, h.s - g.s, h.t FROM g JOIN g AS h ON h.x = g.x + 1");
    // Each group has 15 rows, which are 100,000 apart.
    let sum = |x: i128| 15 * (900_000_000_000_000_000 + x) + 100_000 * (0..15).sum::<i128>();
    for (from, results) in [(75, ResultOptions::default()), (75, ResultOptions { chunk: 64, gathered: 0, ..Default::default() }), (0, ResultOptions::default())] {
        let spill = SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), from, ..Default::default() };
        let mut engine = make_engine(Options { query_memory: 1 << 30, spill, results, record: true, ..options() });
        engine.add("t", MemoryTable::new(table.clone()));
        let result = InTime::from(engine).query(&sql).unwrap();
        assert!(result.record.iter().any(|note| note.text.contains("decimals have 128 bits")), "{}", note_of(&result));
        assert_eq!(result.record.iter().any(|note| note.text.contains("chunks of this result went to disk")), from == 0, "{}", note_of(&result));
        let mut rows: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect()).collect();
        rows.sort_by_key(|row| row[0].parse::<i64>().unwrap());
        assert_eq!(rows.len(), 99_999);
        for (x, row) in rows.iter().enumerate() {
            assert_eq!(row[..3], [x.to_string(), sum(x as i128).to_string(), "15".into()], "from {from}");
        }
    }
}

/// Once a `LIMIT` has enough, threads leave their parts alone. Others that wait for these have to stop as well.
#[test]
fn enough_groups() {
    let engine = engine_with(40, SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), least: 1 << 20, ..Default::default() }, &table());
    let mut failed = 0;
    for limit in [1, 100, 10_000].into_iter().cycle().take(30) {
        match engine.query(&format!("SELECT t, n + 1 FROM (SELECT t, count(*) AS n FROM t GROUP BY t) WHERE n > 2 LIMIT {limit}")) {
            // See above. That's rare, and only happens while the machine has a lot to do.
            Err(Error::QueryMemory(_)) => failed += 1,
            result => assert_eq!(result.unwrap().rows.len(), limit),
        }
    }
    assert!(failed <= 2, "{failed} of 30 failed");
}

/// With enough memory, no file is ever opened.
#[test]
fn nothing_is_written_without_need() {
    let fake = Arc::new(Fake::default());
    let engine = engine_with(1000, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table());
    engine.query("SELECT count(*) FROM (SELECT t, count(*) FROM t GROUP BY t)").unwrap();
    assert_eq!((fake.all.lock().unwrap().len(), fake.written.load(Relaxed)), (0, 0));
}

/// The less there's too little of, the less is written.
#[test]
fn only_what_does_not_fit_is_written() {
    let table = table();
    let written = |megabytes: usize| {
        let fake = Arc::new(Fake::default());
        let engine = engine_with(megabytes, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), least: 1 << 20, ..Default::default() }, &table);
        engine.query("SELECT count(*), sum(n) FROM (SELECT v, t, count(*) AS n FROM t GROUP BY v, t)").unwrap();
        fake.written.load(Relaxed)
    };
    let all: Vec<usize> = [1000, 120, 90, 60, 30].map(written).into();
    assert!(all[0] == 0 && all.is_sorted() && all[1] < all[4] / 3 * 2, "{all:?}");
}

#[test]
fn disks_with_problems() {
    let table = table();
    for (problem, message) in [
        (Problem::Full(5 << 20), "spilling to a fake: No space left on device (os error 28)"),
        (Problem::Unreadable, "spilling to a fake: Input/output error (os error 5)"),
        (Problem::Broken, "spilling to a fake: the disk returned something else than what was written"),
    ] {
        let [groups, sorted] = ["SELECT count(*) FROM (SELECT t, count(*) FROM t GROUP BY t)", "SELECT v, t FROM t ORDER BY t LIMIT 10 OFFSET 1400000"];
        for sql in [groups, sorted] {
            let fake = Arc::new(Fake { problem, ..Default::default() });
            let engine = engine_with(32, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table);
            let error = engine.query(sql).err().unwrap();
            assert_eq!(error.to_string(), message, "{sql}");
            fake.is_closed_soon(&format!("{problem:?}: {sql}"));
        }
        // With so little memory, another thread often runs out of it while one can't read something. Then the disk is still the reason, unless nothing was read before.
        let mut had_problems = 0;
        for _ in 0..if matches!(problem, Problem::Full(_)) { 0 } else { 12 } {
            let fake = Arc::new(Fake { problem, ..Default::default() });
            let engine = engine_with(16, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table);
            let error = engine.query(groups).err().unwrap();
            let has_read = fake.read.load(Relaxed) > 0;
            assert_eq!(error.to_string(), if has_read { message } else { "the query needs more than the limit of 16 MB of memory" });
            had_problems += has_read as usize;
        }
        assert!(matches!(problem, Problem::Full(_)) || had_problems > 0, "all of them ran out of memory first");
    }
    // A slow one takes longer, but it works, and it can be cancelled.
    let slow = |milliseconds: u64| {
        let fake = Arc::new(Fake { problem: Problem::Slow(Duration::from_millis(milliseconds)), ..Default::default() });
        engine_with(32, SpillOptions { to: Some(Arc::new(Shared(fake))), ..Default::default() }, &table)
    };
    // The first one of the three rows with this key.
    let (key, row) = (450_000, (0..ROWS).find(|row| row * 7919 % KEYS == 450_000).unwrap());
    let queries = [
        ("SELECT count(*), sum(n) FROM (SELECT t, count(*) AS n FROM t GROUP BY t)", [KEYS, ROWS]),
        ("SELECT k, v FROM t ORDER BY k, v, t LIMIT 1 OFFSET 1350000", [key, row]),
    ];
    for (sql, expected) in queries {
        assert_eq!(numbers(&slow(2).query(sql).unwrap()), expected.map(|number| number as i64), "{sql}");
        let (engine, cancel, start) = (slow(3000), Cancel::new(), Instant::now());
        std::thread::scope(|scope| {
            let query = scope.spawn(|| engine.query_with(sql, &cancel));
            std::thread::sleep(Duration::from_millis(800));
            cancel.cancel();
            assert!(matches!(query.join().unwrap(), Err(Error::Cancelled)), "{sql}");
        });
        assert!(start.elapsed() < Duration::from_millis(2500), "{sql}: {:?}", start.elapsed());
    }
}

/// If there isn't even enough memory for the smallest steps, that's an error, and it doesn't take forever.
#[test]
fn far_too_little_memory() {
    let table = table();
    for bytes in [1 << 10, 200 << 10, 2 << 20] {
        let fake = Arc::new(Fake::default());
        let mut engine: InTime = make_engine(Options { query_memory: bytes, spill: SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, ..options() }).into();
        engine.add("t", MemoryTable::new(table.to_vec()));
        for sql in ["SELECT count(*), sum(n) FROM (SELECT t, k, v, count(*) AS n FROM t GROUP BY t, k, v)", "SELECT v, k, t FROM t ORDER BY t, v"] {
            let start = Instant::now();
            let result = engine.query(sql);
            assert!(matches!(result, Err(Error::QueryMemory(_))), "{bytes}, {sql}: {:?} rows", result.map(|result| result.rows.len()));
            assert!(start.elapsed() < Duration::from_secs(20) && fake.written.load(Relaxed) < 1 << 30);
        }
    }
}

/// Where threads do something else all the time: parts of a table with one group, with a few, or with a group for each row, one after the other.
struct Uneven {
    k: Vec<Option<i64>>,
    v: Vec<i64>,
    /// Another number for each row, in no order.
    p: Vec<i64>,
    t: Vec<Option<String>>,
    s: Vec<Option<String>>,
}

impl Uneven {
    fn new(random: &mut Random) -> Self {
        let rows = *random.pick(&[500, 20_000, 60_000, 150_000]);
        let long = *random.pick(&[0, 20, 300]);
        let text = |number: usize| match number % 7 {
            0 => None,
            1 => Some(number.to_string()),
            _ => Some(format!("{}{number}", "-".repeat(number % (12 + long)))),
        };
        let mut table = Uneven { k: vec![], v: vec![], p: vec![], t: vec![], s: vec![] };
        while table.k.len() < rows {
            let groups = *random.pick(&[1, 30, 2500, 40_000, usize::MAX]);
            for _ in 0..random.below(rows / 3) + 1 {
                let number = if groups == usize::MAX { 1_000_000 + table.k.len() } else { random.below(groups) };
                table.p.push((table.k.len() as i64).wrapping_mul(0x9e37_79b9_7f4a_7c15_u64 as i64));
                table.k.push((number != 5).then_some(number as i64));
                table.t.push(text(number));
                table.v.push(random.below(1_000_000) as i64);
                table.s.push(text(random.below(50_000)));
            }
        }
        table
    }

    /// By the keys: how many rows, the sum of `v`, how many different values `v % 9` has, the smallest and the largest `s`, and `s` of the row with the largest `p`.
    fn groups(&self, by_k: bool, by_t: bool) -> BTreeMap<String, String> {
        let mut groups: BTreeMap<(Option<i64>, Option<&str>), Vec<usize>> = BTreeMap::new();
        for row in 0..self.k.len() {
            let key = (self.k[row].filter(|_| by_k), self.t[row].as_deref().filter(|_| by_t));
            groups.entry(key).or_default().push(row);
        }
        let shown = |text: Option<&str>| text.unwrap_or("NULL").to_string();
        let result = |rows: &[usize]| {
            let texts = || rows.iter().filter_map(|row| self.s[*row].as_deref());
            let last = rows.iter().max_by_key(|row| self.p[**row]).unwrap();
            let different = rows.iter().map(|row| self.v[*row] % 9).collect::<HashSet<_>>().len();
            let sum: i64 = rows.iter().map(|row| self.v[*row]).sum();
            [rows.len().to_string(), sum.to_string(), different.to_string(), shown(texts().min()), shown(texts().max()), self.s[*last].clone().unwrap_or("none".into())].join(" ")
        };
        let key = |(k, t): (Option<i64>, Option<&str>)| match (by_k, by_t) {
            (true, false) => shown(k.map(|k| k.to_string()).as_deref()),
            (false, true) => shown(t),
            _ => format!("{} {}", shown(k.map(|k| k.to_string()).as_deref()), shown(t)),
        };
        groups.into_iter().map(|(keys, rows)| (key(keys), result(&rows))).collect()
    }
}

/// With any limits and options, there's either the right result or too little memory. The latter only if there's really little.
#[test]
fn uneven_tables() {
    // By the limit in MB: how many queries, how many of them had enough memory, and how many put something on disk.
    let mut all: BTreeMap<usize, [usize; 3]> = BTreeMap::new();
    for seed in random::seeds("UNEVEN_SEED", "UNEVEN_TABLES", 25) {
        let mut random = Random(seed);
        let table = Uneven::new(&mut random);
        let columns = vec![
            ("k".to_string(), MemoryColumn::nullable(Type::Int64, &table.k)), ("v".into(), MemoryColumn::int64(&table.v)), ("p".into(), MemoryColumn::int64(&table.p)),
            ("t".into(), MemoryColumn::text(&table.t)), ("s".into(), MemoryColumn::text(&table.s)),
        ];
        let expected = [(true, false), (false, true), (true, true)].map(|(by_k, by_t)| table.groups(by_k, by_t));
        for _ in 0..12 {
            let groups = GroupOptions {
                strategy: *random.pick(&[Strategy::Adaptive, Strategy::Adaptive, Strategy::Partition, Strategy::Aggregate]),
                table_size: *random.pick(&[0, 1 << 17, 1 << 20]),
                merge_size: *random.pick(&[1, 1 << 16, 1 << 19]),
                few_shared: *random.pick(&[10, 40, 90, 101]),
                hash_mask: *random.pick(&[u32::MAX, u32::MAX, 0xc0ff_ffff]),
                merge_early: *random.pick(&[MergeEarly::IfNeeded, MergeEarly::IfNeeded, MergeEarly::Always, MergeEarly::Never]),
                ..Default::default()
            };
            let block = *random.pick(&[1, 4 << 10, 64 << 10]);
            let spill = SpillOptions {
                to: Some(Arc::new(Shared(Arc::default()))),
                from: *random.pick(&[0, 30, 75]),
                least: *random.pick(&[1, 64 << 10, 4 << 20]),
                block: block..=block * *random.pick(&[1, 8]),
                zstd: *random.pick(&[UseZstd::IfBusy, UseZstd::IfBusy, UseZstd::Always, UseZstd::Never]),
                limit: None,
            };
            let (threads, megabytes) = (1 + random.below(4), *random.pick(&[4, 10, 30, 100, 1000]));
            let what = format!("{threads} threads, {megabytes} MB, {groups:?}, from {}, at least {}, blocks of {:?}, zstd {:?}", spill.from, spill.least, spill.block, spill.zstd);
            let mut engine: InTime = make_engine(Options { threads, query_memory: megabytes << 20, groups, spill, record: true, ..options() }).into();
            engine.add("t", MemoryTable::new(columns.clone()));
            let which = random.below(3);
            let keys = ["k", "t", "k, t"][which];
            let values = "count(*), sum(v), count(DISTINCT v % 9), min(s), max(s), arg_max(coalesce(s, 'none'), p)";
            // Sometimes, there are smaller groups as well.
            let sets = random.below(4) == 0;
            let sql = if sets { format!("SELECT {keys}, {values} FROM t GROUP BY GROUPING SETS (({keys}), ()) HAVING grouping({keys}) = 0") } else { format!("SELECT {keys}, {values} FROM t GROUP BY {keys}") };
            let [count, fits, on_disk] = all.entry(megabytes).or_default();
            *count += 1;
            let result = match engine.query(&sql) {
                Err(Error::QueryMemory(_)) if megabytes < 1000 => continue,
                result => result.unwrap_or_else(|error| panic!("seed {seed}: {sql}, {what}: {error}")),
            };
            *fits += 1;
            *on_disk += result.record.iter().any(|note| note.text.contains("went to disk")) as usize;
            let keys = if which == 2 { 2 } else { 1 };
            let cells: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect();
            let ours: Vec<(String, String)> = cells.into_iter().map(|row| (row[..keys].join(" "), row[keys..].join(" "))).collect();
            assert_eq!(ours.len(), expected[which].len(), "seed {seed}: {sql}, {what}");
            for (key, values) in ours {
                assert_eq!(expected[which].get(&key), Some(&values), "seed {seed}, group {key}: {sql}, {what}");
            }
        }
    }
    println!("limit in MB, queries, had enough, put something on disk: {all:?}");
}

/// A key that rows are sorted by, and where it is among the columns `id, k, t, v`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SortKey {
    Id,
    K,
    T,
    /// Only a few different ones.
    Few,
}

impl SortKey {
    fn sql(self) -> &'static str {
        match self {
            SortKey::Id => "id",
            SortKey::K => "k",
            SortKey::T => "t",
            SortKey::Few => "v",
        }
    }

    /// Nulls come last, whatever the direction.
    fn compare(self, table: &Uneven, descending: bool, a: usize, b: usize) -> Ordering {
        fn nulls_last<T: Ord>(a: Option<T>, b: Option<T>, descending: bool) -> Ordering {
            match (a, b) {
                (Some(a), Some(b)) => if descending { b.cmp(&a) } else { a.cmp(&b) },
                (a, b) => a.is_none().cmp(&b.is_none()),
            }
        }
        match self {
            SortKey::Id => nulls_last(Some(a), Some(b), descending),
            SortKey::K => nulls_last(table.k[a], table.k[b], descending),
            SortKey::T => nulls_last(table.t[a].as_deref(), table.t[b].as_deref(), descending),
            SortKey::Few => nulls_last(Some(table.v[a] % 5), Some(table.v[b] % 5), descending),
        }
    }
}

/// Sorted rows of such tables, by several keys in both directions, with any limits and options. Each row has its number, so that each one can be looked up.
#[test]
fn uneven_sorts() {
    // See above. The last one is how often a range had to be split again.
    let mut all: BTreeMap<usize, [usize; 4]> = BTreeMap::new();
    let directory = Directory::new("uneven-sorts");
    let path = directory.0.join("sorted.parquet");
    for seed in random::seeds("SORTS_SEED", "SORTS_TABLES", 25) {
        let mut random = Random(seed);
        let table = Uneven::new(&mut random);
        let count = table.k.len();
        let columns = vec![
            ("id".to_string(), MemoryColumn::int64(&(0..count as i64).collect::<Vec<_>>())), ("k".into(), MemoryColumn::nullable(Type::Int64, &table.k)),
            ("t".into(), MemoryColumn::text(&table.t)), ("v".into(), MemoryColumn::int64(&table.v.iter().map(|v| v % 5).collect::<Vec<_>>())),
        ];
        for _ in 0..10 {
            let block = *random.pick(&[1, 4 << 10, 64 << 10]);
            let spill = SpillOptions {
                to: Some(Arc::new(Shared(Arc::default()))),
                from: *random.pick(&[0, 30, 75]),
                least: *random.pick(&[1, 64 << 10, 4 << 20]),
                block: block..=block * *random.pick(&[1, 8]),
                zstd: *random.pick(&[UseZstd::IfBusy, UseZstd::IfBusy, UseZstd::Always, UseZstd::Never]),
                limit: None,
            };
            let sort = SortOptions { part_size: *random.pick(&[100, 1 << 12, 1 << 16]), largest_range: *random.pick(&[usize::MAX, usize::MAX, 300_000, 5000]), ..Default::default() };
            let (threads, megabytes) = (1 + random.below(4), *random.pick(&[4, 10, 30, 100, 1000]));
            let what = format!("{threads} threads, {megabytes} MB, {sort:?}, from {}, at least {}, blocks of {:?}, zstd {:?}", spill.from, spill.least, spill.block, spill.zstd);
            let mut engine: InTime = make_engine(Options { threads, query_memory: megabytes << 20, sort, spill, record: true, ..options() }).into();
            engine.add("t", MemoryTable::new(columns.clone()));

            let mut keys: Vec<(SortKey, bool)> = vec![];
            for _ in 0..1 + random.below(3) {
                let key = *random.pick(&[SortKey::Id, SortKey::K, SortKey::K, SortKey::T, SortKey::T, SortKey::Few, SortKey::Few]);
                if keys.iter().all(|(other, _)| *other != key) {
                    keys.push((key, random.below(2) == 0));
                }
            }
            let compare = |a: usize, b: usize| keys.iter().fold(Ordering::Equal, |order, (key, descending)| order.then_with(|| key.compare(&table, *descending, a, b)));
            let order = keys.iter().map(|(key, descending)| format!("{}{}", key.sql(), if *descending { " DESC" } else { "" })).collect::<Vec<_>>().join(", ");
            let (limit, offset) = if random.below(3) == 0 { (random.below(count + 10), random.below(count)) } else { (usize::MAX, 0) };
            let limits = if limit == usize::MAX { String::new() } else { format!(" LIMIT {limit} OFFSET {offset}") };
            // Sorted groups are the same if each row is one.
            let rows = if random.below(4) == 0 { "SELECT id, max(k) AS k, max(t) AS t, max(v) AS v FROM t GROUP BY id" } else { "SELECT id, k, t, v FROM t" };
            let sql = format!("{rows} ORDER BY {order}{limits}");
            let context = || format!("seed {seed}: {sql}, {what}");

            let of_size = all.entry(megabytes).or_default();
            of_size[0] += 1;
            // Rows of a file are in its order.
            let to_file = random.below(3) == 0;
            let result = if to_file { engine.query(&format!("COPY ({sql}) TO '{}'", path.display())) } else { engine.query(&sql) };
            let result = match result {
                Err(Error::QueryMemory(_)) if megabytes < 1000 => continue,
                result => result.unwrap_or_else(|error| panic!("{}: {error}", context())),
            };
            of_size[1] += 1;
            of_size[2] += result.record.iter().any(|note| note.text.contains("went to disk")) as usize;
            of_size[3] += result.record.iter().any(|note| note.text.contains("was too large")) as usize;
            let result = if to_file { crate::common::engine().query(&format!("SELECT * FROM '{}'", path.display())).unwrap() } else { result };

            let mut expected: Vec<usize> = (0..count).collect();
            expected.sort_by(|a, b| compare(*a, *b));
            let expected = &expected[offset.min(count)..offset.saturating_add(limit).min(count)];
            assert_eq!(result.rows.len(), expected.len(), "{}", context());
            let mut seen = HashSet::new();
            for (row, expected) in result.rows.iter().zip(expected) {
                let cells: Vec<String> = row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect();
                let id: usize = cells[0].parse().unwrap();
                assert!(seen.insert(id), "{}: row {id} comes twice", context());
                assert_eq!(compare(id, *expected), Ordering::Equal, "{}: row {id} instead of {expected}", context());
                let own = [table.k[id].map(|k| k.to_string()), table.t[id].clone(), Some((table.v[id] % 5).to_string())].map(|cell| cell.unwrap_or("NULL".into()));
                assert_eq!(cells[1..], own, "{}: row {id}", context());
            }
        }
    }
    println!("limit in MB, queries, had enough, put something on disk, split a range again: {all:?}");
}

/// Rows of a file that wait for a table on disk need their texts long after the file was read, also those within JSON, and of several values that are read at once.
#[test]
fn texts_of_files_that_wait() {
    const ROWS: usize = 30_000;
    let long = |row: usize| format!("the text of the row with the number {row}");
    let folder = Directory::new("texts-that-wait");
    let ints = |values: Vec<usize>| MemoryColumn::int64(&values.into_iter().map(|value| value as i64).collect::<Vec<_>>());
    let texts: Vec<Option<String>> = (0..ROWS).map(|row| Some(long(row))).collect();
    let json: Vec<Option<String>> = (0..ROWS).map(|row| Some(format!("{{\"n\":{row},\"t\":\"{}\",\"list\":[\"{}\",{row}]}}", long(row), long(row)))).collect();
    let columns = vec![("n".to_string(), ints((0..ROWS).collect())), ("t".into(), MemoryColumn::text(&texts)), ("j".into(), MemoryColumn::text_as(Type::Json, &json))];
    let mut engine = make_engine(Options { spill: SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), from: 0, ..Default::default() }, record: true, ..options() });
    engine.add("t", MemoryTable::new(columns.clone()));
    // There's a second table on disk, which is found by another key.
    engine.add("u", MemoryTable::new(columns));
    let sum: usize = (0..ROWS).sum();
    // By their digits, the one with only nines comes last.
    let all = format!("{ROWS}|{sum}|{}|{}", long(0), long(9999));
    for ending in ["json", "parquet"] {
        let path = folder.0.join(format!("t.{ending}"));
        engine.query(&format!("COPY t TO '{}'", path.display())).unwrap();
        let of_file = format!("count(*), sum(f.n), min(f.t), max(f.t) FROM '{}' AS f JOIN t", path.display());
        let of_json = format!("count(*), sum((f.j->>'n')::BIGINT), min(f.j->>'t'), max(f.j->'list'->>0) FROM '{}' AS f JOIN t", path.display());
        for key in ["n", "t", "(j->>'n')::BIGINT", "j->>'t'", "j->'t'", "j->'list'", "j->'list'->>0", "upper(t)"] {
            let [key, other] = ["f", "t"].map(|table| ["n", "t", "j"].into_iter().find_map(|column| {
                let at = if key.starts_with("upper") { 6 } else { key.find("j->").unwrap_or(0) };
                key[at..].starts_with(column).then(|| format!("{}{table}.{}", &key[..at], &key[at..]))
            }).unwrap());
            for what in [&of_file, &of_json] {
                for more in ["", " JOIN u ON u.n = f.n", " JOIN u ON u.j->>'t' = f.j->>'t'"] {
                    let sql = format!("SELECT {what} ON {key} = {other}{more}");
                    let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
                    assert_eq!(sorted(&result), [all.clone()], "{sql}");
                    assert!(result.record.iter().any(|note| note.text.contains("rows wait for the rest of")), "{sql}");
                }
            }
        }
    }
}

/// A table on disk whose rows are marked by two larger ones, one after the other, and then read again. Its texts and what's calculated from them have to be right after that.
#[test]
fn rows_that_are_marked_twice() {
    const ROWS: usize = 6000;
    let folder = Directory::new("marked-twice");
    let ints = |rows: usize, value: &dyn Fn(usize) -> usize| MemoryColumn::int64(&(0..rows).map(|row| value(row) as i64).collect::<Vec<_>>());
    let text = |row: usize| format!("a text that is long enough for number {row:05}");
    let texts: Vec<Option<String>> = (0..ROWS).map(|row| Some(text(row))).collect();
    let json: Vec<Option<String>> = (0..ROWS).map(|row| Some(format!("{{\"k\":{row},\"t\":\"{}\"}}", text(row)))).collect();
    let mut tables = vec![
        ("l", vec![("k".to_string(), ints(ROWS, &|row| row)), ("t".into(), MemoryColumn::text(&texts)), ("j".into(), MemoryColumn::text_as(Type::Json, &json))]),
        // Every second row has a match in one, and every third one in the other.
        ("even", vec![("k".to_string(), ints(10 * ROWS, &|row| row % ROWS / 2 * 2))]), ("third", vec![("k".to_string(), ints(10 * ROWS, &|row| row % ROWS / 3 * 3))]),
    ];
    let mut engine = make_engine(Options { spill: SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), from: 0, ..Default::default() }, record: true, ..options() });
    tables.drain(..).for_each(|(name, columns)| engine.add(name, MemoryTable::new(columns)));
    for ending in ["json", "parquet"] {
        engine.query(&format!("COPY l TO '{}'", folder.0.join(format!("l.{ending}")).display())).unwrap();
    }
    let files = ["json", "parquet"].map(|ending| format!("'{}'", folder.0.join(format!("l.{ending}")).display()));
    for from in files.iter().map(String::as_str).chain(["l"]) {
        for (condition, is_left) in [
            ("EXISTS (SELECT * FROM even WHERE even.k = x.k) AND NOT EXISTS (SELECT * FROM third WHERE third.k = x.k)", &(|row: usize| row.is_multiple_of(2) && !row.is_multiple_of(3)) as &dyn Fn(usize) -> bool),
            ("(x.j->>'k')::BIGINT IN (SELECT k FROM even) AND x.k IN (SELECT k FROM third)", &|row| row.is_multiple_of(6)),
            ("x.k % 5 = 0 OR EXISTS (SELECT * FROM even WHERE even.k = x.k) AND x.k NOT IN (SELECT k FROM third)", &|row| row.is_multiple_of(5) || row.is_multiple_of(2) && !row.is_multiple_of(3)),
        ] {
            let sql = format!("SELECT count(*), sum(k), min(t), max(j->>'t') FROM {from} AS x WHERE {condition}");
            let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let left: Vec<usize> = (0..ROWS).filter(|row| is_left(*row)).collect();
            assert_eq!(sorted(&result), [format!("{}|{}|{}|{}", left.len(), left.iter().sum::<usize>(), text(left[0]), text(left[left.len() - 1]))], "{sql}");
            assert!(result.record.iter().any(|note| note.text.contains("rows wait for the rest of")), "{sql}");
        }
    }
}

/// If rows of a stored table come at the end because they had no match, each of its parts is complete at some time. After that, other tables are still needed for the next part.
#[test]
fn parts_of_two_tables_that_are_needed_again() {
    let ints = |rows: usize, value: &dyn Fn(usize) -> usize| MemoryColumn::int64(&(0..rows).map(|row| value(row) as i64).collect::<Vec<_>>());
    // Every third row of `left` has a match, and each one has two of them.
    let left = vec![("k".to_string(), ints(3000, &|row| row))];
    let right = vec![("k".to_string(), ints(20_000, &|row| if row < 2000 { row / 2 * 3 } else { 10_000 + row })), ("m".into(), ints(20_000, &|row| row % 5000))];
    let other = vec![("m".to_string(), ints(5000, &|row| row))];
    for largest_round in [usize::MAX, 20_000] {
        let spill = SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), from: 0, ..Default::default() };
        let joins = JoinOptions { largest_round, ..Default::default() };
        let mut engine = make_engine(Options { spill, joins, record: true, ..options() });
        for (name, columns) in [("l", &left), ("r", &right), ("o", &other)] {
            engine.add(name, MemoryTable::new(columns.clone()));
        }
        let result = engine.query("SELECT count(*), count(r.k), count(o.m), sum(l.k) FROM l LEFT JOIN (r JOIN o ON o.m = r.m) ON l.k = r.k").unwrap();
        assert_eq!(numbers(&result), [4000, 2000, 2000, (0..3000).sum::<i64>() + (0..1000).map(|row| 3 * row).sum::<i64>()]);
        assert!(result.record.iter().any(|note| note.text.contains("l in ") && note.text.contains("o in ")), "both tables are on disk");
    }
}

/// Rows that aren't in memory for long are carried along by those that match them, together with what they have found themselves. If a row has no match, that's also about what's been carried.
#[test]
fn no_match_in_tables_that_were_carried() {
    const ROWS: usize = 40_000;
    let ints = |rows: usize, value: &dyn Fn(usize) -> usize| MemoryColumn::int64(&(0..rows).map(|row| value(row) as i64).collect::<Vec<_>>());
    let texts: Vec<Option<String>> = (0..ROWS).map(|row| Some(format!("{row} {}", "with a long comment ".repeat(20)))).collect();
    // Every third row of `all_rows` has a match.
    let tables = [
        ("all_rows", vec![("k".to_string(), ints(3 * ROWS, &|row| row))]),
        ("matched", vec![("k".into(), ints(ROWS, &|row| 3 * row)), ("l".into(), ints(ROWS, &|row| row * 7919 % ROWS))]),
        ("long", vec![("l".into(), ints(ROWS, &|row| row)), ("m".into(), ints(ROWS, &|row| row % 5)), ("t".into(), MemoryColumn::text(&texts))]),
        ("few", vec![("m".into(), ints(5, &|row| row)), ("v".into(), ints(5, &|row| row + 100))]),
    ];
    // Only the table with the long texts doesn't fit.
    let spill = SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), ..Default::default() };
    let mut engine = make_engine(Options { query_memory: 16 << 20, spill, record: true, ..options() });
    tables.into_iter().for_each(|(name, columns)| engine.add(name, MemoryTable::new(columns)));
    let result = engine.query("SELECT count(*), count(v), sum(v), count(t) FROM all_rows LEFT JOIN (matched JOIN long ON long.l = matched.l JOIN few ON few.m = long.m) ON matched.k = all_rows.k").unwrap();
    assert_eq!(numbers(&result), [3 * ROWS as i64, ROWS as i64, 102 * ROWS as i64, ROWS as i64], "{}", note_of(&result));
    assert!(result.record.iter().any(|note| note.text.contains("which are loaded: long in ")), "it's on disk: {}", note_of(&result));
}

/// A row that carries several rows from the disk is stored once for each of them. If it's from a subquery that's used as a value, that mustn't look as if there were several values.
#[test]
fn values_with_several_rows_on_disk() {
    let ints = |rows: usize, value: &dyn Fn(usize) -> usize| MemoryColumn::int64(&(0..rows).map(|row| value(row) as i64).collect::<Vec<_>>());
    for on_disk in [None, Some(1), Some(2), Some(3)] {
        let spill = SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), from: 0, ..Default::default() };
        let mut engine = make_engine(Options { spill, joins: JoinOptions { on_disk, ..Default::default() }, record: true, ..options() });
        engine.add("t", MemoryTable::new(vec![("id".into(), ints(30_000, &|row| row))]));
        engine.add("v", MemoryTable::new(vec![("id".into(), ints(20_000, &|row| row)), ("k".into(), ints(20_000, &|row| row * 7 % 5000))]));
        // Each key has three rows.
        engine.add("m", MemoryTable::new(vec![("k".into(), ints(6000, &|row| row / 3))]));
        let query = |sql: &str| engine.query(sql);
        let result = query("SELECT count(*), count(m.k), sum(m.k) FROM t LEFT JOIN m ON m.k = (SELECT v.k FROM v WHERE v.id = t.id)").unwrap();
        // Of the 20,000 rows with a value, 8,000 have one below 2,000.
        assert_eq!(numbers(&result), [30_000 + 2 * 8000, 3 * 8000, 3 * 4 * (0..2000).sum::<i64>()], "{on_disk:?}: {}", note_of(&result));
        let error = query("SELECT count(*), count(m.k) FROM t LEFT JOIN m ON m.k = (SELECT v.k FROM v WHERE v.k = t.id)").unwrap_err();
        assert!(error.to_string().contains("more than one row"), "{on_disk:?}: {error}");
    }
}

/// Functions of texts need buffers, which each thread has again for each part of the tables on disk. They are gone after that, so they must not count again and again.
#[test]
fn functions_with_many_parts() {
    const ROWS: usize = 60_000;
    let ints = |rows: usize, value: &dyn Fn(usize) -> usize| MemoryColumn::int64(&(0..rows).map(|row| value(row) as i64).collect::<Vec<_>>());
    let texts = |rows: usize| MemoryColumn::text(&(0..rows).map(|row| Some(format!("{} {row}", "some words ".repeat(20)))).collect::<Vec<Option<String>>>());
    let tables = [
        ("t", vec![("a".to_string(), ints(ROWS, &|row| row * 7 % 10_000)), ("b".into(), ints(ROWS, &|row| row * 11 % 10_000)), ("s".into(), texts(ROWS))]),
        ("a", vec![("a".into(), ints(10_000, &|row| row)), ("s".into(), texts(10_000))]),
        ("b", vec![("b".into(), ints(10_000, &|row| row)), ("s".into(), texts(10_000))]),
    ];
    let sql = "SELECT t.s, regexp_replace(a.s, '[^a-z ]', '', 'g'), replace(t.s, ' ', '  '), upper(substring(b.s, 1, 10)), concat('A: ', a.s, ', B: ', b.s, ', T: ', t.s)
        FROM t JOIN a ON a.a = t.a JOIN b ON b.b = t.b ORDER BY length(concat(t.s, a.s, b.s)) DESC, t.s LIMIT 100";
    let query = |options: Options| {
        let mut engine = make_engine(Options { record: true, ..options });
        tables.iter().for_each(|(name, columns)| engine.add(*name, MemoryTable::new(columns.clone())));
        engine.query(sql).unwrap()
    };
    let spill = SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), from: 0, least: 64 << 10, block: 4 << 10..=16 << 10, ..Default::default() };
    // It needs 48 MB. When all buffers counted, it was 89.
    let result = query(Options { query_memory: 65 << 20, spill, joins: JoinOptions { largest_round: 200_000, ..Default::default() }, ..options() });
    assert_eq!(sorted(&result), sorted(&query(options())));
    let of_parts = result.record.iter().find_map(|note| note.text.split_once("which are loaded: ").filter(|(_, tables)| tables.contains(" and "))).expect("both tables are on disk").1;
    let parts: Vec<usize> = of_parts.split(' ').filter_map(|word| word.parse().ok()).collect();
    assert!(parts.iter().product::<usize>() > 100, "{of_parts}");
}

/// Joins with tables on disk are cancelled whenever something is written or read. Then there's no result, or the right one if that was at the very end, but never a part of it.
#[test]
fn joins_that_are_cancelled() {
    let ints = |rows: usize, value: &dyn Fn(usize) -> usize| MemoryColumn::int64(&(0..rows).map(|row| value(row) as i64).collect::<Vec<_>>());
    let small = vec![("k".to_string(), ints(3000, &|row| row))];
    let [even, third] = [2, 3].map(|step| vec![("k".to_string(), ints(20_000, &|row| row % 3000 / step * step)), ("v".into(), ints(20_000, &|row| row % 10))]);
    for sql in [
        "SELECT count(*), sum(k) FROM small WHERE EXISTS (SELECT * FROM even WHERE even.k = small.k)",
        "SELECT count(*), sum(k) FROM small WHERE EXISTS (SELECT * FROM even WHERE even.k = small.k) AND NOT EXISTS (SELECT * FROM third WHERE third.k = small.k)",
        "SELECT count(*), sum(small.k), count(even.v) FROM small LEFT JOIN (even JOIN third ON third.k = even.k) ON even.k = small.k",
        "SELECT count(*), sum(even.v) FROM even JOIN small ON small.k = even.k JOIN third ON third.k = small.k AND third.v = even.v",
    ] {
        let run = |at: usize| {
            let cancel = Cancel::new();
            let fake = Arc::new(Fake { cancels: Some((at, cancel.clone())), ..Default::default() });
            let spill = SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), from: 0, ..Default::default() };
            let mut engine = make_engine(Options { spill, joins: JoinOptions { largest_round: 20_000, ..Default::default() }, ..options() });
            for (name, columns) in [("small", &small), ("even", &even), ("third", &third)] {
                engine.add(name, MemoryTable::new(columns.clone()));
            }
            let result = engine.query_with(sql, &cancel);
            fake.is_closed_soon(sql);
            (result, fake.calls.load(Relaxed))
        };
        let (expected, calls) = run(usize::MAX);
        let expected = sorted(&expected.unwrap());
        assert!(calls > 10, "{sql}: only {calls} calls");
        let mut cancelled = 0;
        for at in (1..=calls).step_by((calls / 60).max(1)) {
            match run(at).0 {
                Err(Error::Cancelled) => cancelled += 1,
                result => assert_eq!(sorted(&result.unwrap()), expected, "{sql}, cancelled at call {at} of {calls}"),
            }
        }
        assert!(cancelled > 10, "{sql}: it was only cancelled {cancelled} times");
    }
}

/// Joins of tables with uneven keys, some of which are on disk, with any limits and options. They have to return the same as with enough memory.
#[test]
fn uneven_joins() {
    // How many queries there were with each limit, how many had enough memory, put a table on disk, and split a partition again.
    let mut all: BTreeMap<usize, [usize; 4]> = BTreeMap::new();
    let (mut asked, mut slow, mut large, mut stopped, mut same_as_plain) = (0, vec![], 0, 0, 0);
    for seed in random::seeds("JOINS_SEED", "JOINS_TABLES", 15) {
        let mut random = Random(seed);
        // The last one has all keys, and is usually the largest. `k` is about the same in all of them, `l` only fits the second one, and `m` the third.
        let (count, mut sizes) = (2 + random.below(4), vec![]);
        let tables: Vec<Vec<(String, MemoryColumn)>> = (0..count).map(|table| {
            let rows = if table == count - 1 { *random.pick(&[1000, 30_000, 150_000]) } else { *random.pick(&[0, 100, 5000, 40_000, 100_000]) };
            sizes.push(rows);
            let different = *random.pick(&[1000, 50_000, 1 << 40]);
            // Now and then, some keys have many rows, but not so many that there are far too many pairs.
            let share = *random.pick(&[0, 0, 30]);
            let mut key = |scale: usize| {
                let number = if random.below(100) < share { random.below(40) * scale } else { random.below(different) };
                (random.below(50) > 0).then_some(number as i64 % 300_000)
            };
            let keys: [Vec<Option<i64>>; 3] = [1, 7, 11].map(|scale| (0..rows).map(|_| key(scale)).collect());
            let keys_of_json = keys[0].clone();
            let texts: Vec<Option<String>> = keys[0].iter().map(|key| key.map(|key| if key % 3 == 0 { format!("{key}") } else { format!("a rather long key with the number {key}") })).collect();
            let long: Vec<Option<String>> = (0..rows).map(|row| (row % 7 != 0).then(|| "x".repeat(row % 40) + &row.to_string())).collect();
            let [k, l, m] = keys.map(|keys| MemoryColumn::nullable(Type::Int64, &keys));
            // The same values once more as JSON, for keys that are calculated.
            let of_json = |row: usize| {
                let number = keys_of_json[row].map_or("null".into(), |key| key.to_string());
                let [text, long] = [&texts, &long].map(|texts| texts[row].as_ref().map_or("null".into(), |text| format!("\"{text}\"")));
                Some(format!("{{\"k\":{number},\"t\":{text},\"list\":[{long},{row}]}}"))
            };
            let json: Vec<Option<String>> = (0..rows).map(of_json).collect();
            vec![
                ("id".to_string(), MemoryColumn::int64(&(0..rows as i64).collect::<Vec<_>>())), ("k".into(), k), ("l".into(), l), ("m".into(), m),
                ("t".into(), MemoryColumn::text(&texts)), ("s".into(), MemoryColumn::text(&long)), ("j".into(), MemoryColumn::text_as(Type::Json, &json)),
            ]
        }).collect();
        let add = |engine: &mut Engine| tables.iter().enumerate().for_each(|(number, columns)| engine.add(&format!("t{number}"), MemoryTable::new(columns.clone())));
        // Most queries need far less. With more, all tests at once could need too much.
        let mut enough = make_engine(Options { query_memory: 2 << 30, record: true, ..options() });
        add(&mut enough);
        // Two plans can be wrong in the same way, or the one in memory can be. This one does everything as it's written.
        let everything = Optimization::ALL.into_iter().collect();
        let mut plain = make_engine(Options { query_memory: 2 << 30, optimizer: OptimizerOptions { without: everything, ..Default::default() }, ..options() });
        add(&mut plain);
        // Some of them are read from a file, where texts are soon gone after they were read.
        let folder = Directory::new(&format!("uneven-joins-{seed}"));
        let sources: Vec<String> = sizes.iter().enumerate().map(|(table, rows)| {
            // A JSON file without any rows has no columns.
            let ending = random.pick(&[None, Some("parquet"), Some("json")]).filter(|_| *rows > 0);
            let Some(ending) = ending else { return format!("t{table}") };
            let path = folder.0.join(format!("t{table}.{ending}"));
            enough.query(&format!("COPY t{table} TO '{}'", path.display())).unwrap();
            format!("'{}'", path.display())
        }).collect();
        // For trying a query by hand.
        if let Ok(to) = std::env::var("JOINS_KEEP") {
            (0..count).for_each(|table| drop(enough.query(&format!("COPY t{table} TO '{to}/t{table}.parquet'")).unwrap()));
        }
        for query in 0..8 {
            // Each table is joined to one of those before it, by one or two of the keys.
            let last = count - 1;
            // Some are subqueries that return one row for each key.
            let of_table: Vec<String> = sources.iter().map(|source| match random.below(12) {
                0 => format!("(SELECT DISTINCT ON (k) * FROM {source} ORDER BY k, id)"),
                1 => format!("(SELECT * FROM {source} QUALIFY row_number() OVER (PARTITION BY l ORDER BY id) = 1)"),
                2 => format!("(SELECT k, max(id) AS id, max(l) AS l, max(m) AS m, max(t) AS t, max(s) AS s, arg_min(j, id) AS j FROM {source} GROUP BY k)"),
                _ => source.clone(),
            }).collect();
            let from_table = |table: usize, name: &str| format!("{} AS {name}", of_table[table]);
            let key = |random: &mut Random| *random.pick(&["X.k", "X.k", "X.l", "X.m", "X.t", "(X.j->>'k')::BIGINT", "X.j->>'t'", "X.j->'t'", "X.j->'list'", "upper(X.t)"]);
            let on = |key: &str, tables: [usize; 2]| tables.map(|table| key.replace('X', &format!("t{table}"))).join(" = ");
            let mut from = from_table(last, &format!("t{last}"));
            // Now and then, the right side of an outer join is a join itself.
            let mut joined = 0;
            if count > 2 && random.below(3) == 0 {
                joined = 2;
                let (kind, of) = (*random.pick(&["JOIN", "LEFT JOIN"]), random.below(2));
                let [both, inner, outer] = [(); 3].map(|()| key(&mut random));
                let [a, b] = [0, 1].map(|table| from_table(table, &format!("t{table}")));
                // With more than two, one that's on disk can have found rows of another one that isn't.
                let mut more = String::new();
                while joined < last && random.below(3) > 0 {
                    let (kind, other) = (*random.pick(&["JOIN", "LEFT JOIN"]), random.below(joined));
                    more += &format!(" {kind} {} ON {}", from_table(joined, &format!("t{joined}")), on(key(&mut random), [joined, other]));
                    joined += 1;
                }
                from += &format!(" LEFT JOIN ({a} {kind} {b} ON {} AND {}{more}) ON {} AND {}", on(both, [0, 1]), on(inner, [0, 1]), on(both, [of, last]), on(outer, [of, last]));
            }
            for table in joined..last {
                let other = if table > 0 && random.below(3) == 0 { random.below(table) } else { last };
                let more = match random.below(8) {
                    0 => format!(" AND t{table}.m = t{other}.m"),
                    1 => format!(" AND t{table}.id % 7 < t{other}.id % 5"),
                    _ => String::new(),
                };
                let kind = *random.pick(&["JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "FULL JOIN"]);
                let own = from_table(table, &format!("t{table}"));
                if random.below(8) == 0 && kind != "FULL JOIN" {
                    // The key is from a subquery that's used as a value, which mustn't have several rows.
                    from += &format!(" {kind} {own} ON t{table}.k = (SELECT v.k FROM {} WHERE v.id = t{other}.id)", from_table(random.below(count), "v"));
                    continue;
                }
                from += &format!(" {kind} {own} ON {}{more}", on(key(&mut random), [table, other]));
            }
            let mut filter = match random.below(4) {
                0 => format!(" WHERE t{}.id % 3 = 1", random.below(count)),
                1 => format!(" WHERE t0.id < t{last}.id"),
                _ => " WHERE true".to_string(),
            };
            if random.below(3) == 0 {
                let (table, key) = (from_table(random.below(count), "e"), key(&mut random));
                let [own, other] = ["e", "OTHER"].map(|name| key.replace('X', name));
                let more = *random.pick(&["", " AND e.id > OTHER.id", " AND e.j->>'t' <> OTHER.s"]);
                filter += &match random.below(4) {
                    0 => format!(" AND EXISTS (SELECT * FROM {table} WHERE {own} = {other}{more})"),
                    1 => format!(" AND NOT EXISTS (SELECT * FROM {table} WHERE {own} = {other}{more})"),
                    2 => format!(" AND {other} IN (SELECT {own} FROM {table} WHERE id % 2 = 0)"),
                    _ => format!(" AND (OTHER.id % 5 = 0 OR EXISTS (SELECT * FROM {table} WHERE {own} = {other}{more}))"),
                }.replace("OTHER", &format!("t{}", random.below(count)));
            }
            let (a, b) = (random.below(count), random.below(count));
            // The last ones have results that another part of the statement reads, once or twice.
            let (what, end) = match random.below(11) {
                0 => ("SELECT count(*)".to_string(), String::new()),
                1 => (format!("SELECT count(*), sum(t{a}.id), min(t{b}.s), max(t{a}.t), sum(t{b}.id % 1000 * (t{a}.id % 1000))"), String::new()),
                2 => (format!("SELECT t{a}.k % 50, count(*), sum(t{b}.id), max(t{b}.s)"), " GROUP BY 1".into()),
                3 => (format!("SELECT t{a}.t, count(*), max(t{b}.id)"), " GROUP BY 1".into()),
                4 => (format!("SELECT count(*), sum((t{a}.j->>'k')::BIGINT), min(t{b}.j->>'t'), max(t{a}.j->'list'), count(t{b}.j->'list'->>0)"), String::new()),
                5 => (format!("SELECT (t{a}.j->>'k')::BIGINT % 50, count(*), max(t{b}.j->>'t'), min(lower(t{a}.s))"), " GROUP BY 1".into()),
                6 => (format!("SELECT count(*), sum(x), max(y) FROM (SELECT t{a}.id AS x, t{b}.s AS y"), ")".into()),
                7 => {
                    let of_groups = " GROUP BY 1) SELECT count(*), sum(g.n), max(h.y), min(h.z), sum(h.x) FROM g LEFT JOIN g AS h ON h.x = g.x + 1";
                    (format!("WITH g AS (SELECT t{a}.id AS x, count(*) AS n, max(t{b}.s) AS y, min(t{a}.j->>'t') AS z"), of_groups.into())
                }
                8 => {
                    let of_groups = ") GROUP BY 1) SELECT count(*), sum(n), max(y) FROM g WHERE n < (SELECT avg(n) + 1 FROM g)";
                    (format!("WITH g AS (SELECT x % 5000 AS x, count(*) AS n, max(y) AS y FROM (SELECT DISTINCT t{a}.id AS x, t{b}.s AS y"), of_groups.into())
                }
                9 => {
                    // Only the best row of each group is read again, by its place in the result.
                    let of_rows = ") SELECT count(*), sum(b.x), max(b.y), sum(b.z), (SELECT count(*) FROM g) FROM (SELECT DISTINCT ON (x) * FROM g ORDER BY x, z) AS b";
                    (format!("WITH g AS (SELECT t{a}.k AS x, t{b}.s AS y, t{b}.id AS z"), of_rows.into())
                }
                _ => {
                    let operator = *random.pick(&["UNION ALL", "UNION", "INTERSECT", "EXCEPT"]);
                    (format!("SELECT count(*), sum(x), max(y) FROM (SELECT t{a}.id AS x, t{b}.s AS y"), format!(" {operator} SELECT id, s FROM {} WHERE id % 3 > 0)", sources[random.below(count)]))
                }
            };
            let sql = format!("{what} FROM {from}{filter}{end}");
            // To find a query that crashes, or needs far too much.
            if std::env::var_os("JOINS_PRINT").is_some() {
                println!("seed {seed}: {sql}");
            }
            let start = Instant::now();
            let Some(result) = crate::joins::query_in_time("in memory", &enough, &sql) else {
                large += 1;
                continue;
            };
            let result = match result {
                Err(Error::QueryMemory(_)) => continue,
                result => result.unwrap_or_else(|error| panic!("seed {seed}: {sql}: {error}")),
            };
            stopped += result.record.iter().any(|note| note.text.contains("far too many pairs")) as usize;
            let expected = sorted(&result);
            // Two tables with the same uneven keys can have far too many pairs. With others on disk, that would take a minute.
            if start.elapsed() > Duration::from_secs(2) {
                large += 1;
                continue;
            }
            // Without its optimizations, a query can take far longer, or too much memory.
            let of_plain = || crate::joins::query_in_time("without optimizations", &plain, &sql).and_then(Result::ok).map(|result| sorted(&result));
            if (seed as usize * 8 + query).is_multiple_of(5) && let Some(rows) = of_plain() {
                assert!(rows == expected, "seed {seed}: {sql}: in memory, there are {} rows, and {} without any optimizations: {:?} and {:?}", expected.len(), rows.len(), expected.first(), rows.first());
                same_as_plain += 1;
            }

            let block = *random.pick(&[1, 4 << 10, 64 << 10]);
            let from = *random.pick(&[0, 30, 75]);
            let spill = SpillOptions {
                to: Some(Arc::new(Shared(Arc::default()))),
                from,
                least: *random.pick(&[1, 64 << 10, 4 << 20]),
                block: block..=block * *random.pick(&[1, 8]),
                zstd: *random.pick(&[UseZstd::IfBusy, UseZstd::IfBusy, UseZstd::Always, UseZstd::Never]),
                limit: None,
            };
            let is_random = random.below(2) == 0;
            let rule = if is_random { crate::orders::random_rule(random.next()) } else { JoinOptions::default().rule };
            let joins = JoinOptions { rule, largest_round: *random.pick(&[usize::MAX, usize::MAX, 300_000, 20_000]), on_disk: (random.below(2) == 0).then(|| random.next()), hash_mask: *random.pick(&[u64::MAX, u64::MAX, 0xfff0_0000_0000_0fff, 0xc000_0000_0000_001f]), ..Default::default() };
            let results = *random.pick(&[ResultOptions { chunk: 64, gathered: 0, ..Default::default() }, ResultOptions { chunk: 1 << 10, gathered: 100, ..Default::default() }, ResultOptions::default()]);
            let (threads, megabytes) = (1 + random.below(4), *random.pick(&[4, 10, 30, 1000]));
            if std::env::var_os("JOINS_PRINT").is_some() {
                println!("{} rows, {threads} threads, {megabytes} MB", expected.len());
            }
            let what = format!("{threads} threads, {megabytes} MB, rounds of {}, hashes with {:x}, from {}, at least {}, blocks of {:?}, zstd {:?}, tables {:?}, {results:?}", joins.largest_round, joins.hash_mask, spill.from, spill.least, spill.block, spill.zstd, joins.on_disk);
            let mut engine = make_engine(Options { threads, query_memory: megabytes << 20, joins: joins.clone(), spill, results, record: true, ..options() });
            add(&mut engine);
            let engine: InTime = engine.into();
            let of_size = all.entry(megabytes).or_default();
            of_size[0] += 1;
            asked += 1;
            // A random order can have far more pairs on the way.
            let result = if is_random { crate::joins::query_in_time("random order", &engine, &sql) } else { Some(engine.query(&sql)) };
            let Some(result) = result else {
                slow.push(format!("seed {seed}: {sql}, {what}"));
                continue;
            };
            let result = match result {
                Err(error) if error.to_string().contains("rows after joining") => continue,
                Err(Error::QueryMemory(_) | Error::MustFit { .. }) => {
                    // Going to disk never needs more than staying in memory. With tiny limits, there may be too little for the blocks.
                    if megabytes >= 1000 {
                        let mut in_memory = make_engine(Options { threads, query_memory: megabytes << 20, joins, ..options() });
                        add(&mut in_memory);
                        assert!(matches!(in_memory.query(&sql), Err(Error::QueryMemory(_))), "seed {seed}: {sql}, {what}: it only needs too much memory with tables on disk");
                    }
                    continue;
                }
                result => result.unwrap_or_else(|error| panic!("seed {seed}: {sql}, {what}: {error}")),
            };
            of_size[1] += 1;
            of_size[2] += result.record.iter().any(|note| note.text.contains("rows wait for the rest of")) as usize;
            of_size[3] += result.record.iter().any(|note| note.text.contains("was too large")) as usize;
            let ours = sorted(&result);
            let differs = ours.iter().zip(&expected).position(|(ours, expected)| ours != expected).unwrap_or(ours.len().min(expected.len()));
            let which = || match of_plain() {
                None => "it takes too long without optimizations",
                Some(rows) if rows == expected => "without optimizations, it's the same as in memory",
                Some(rows) if rows == ours => "without optimizations, it's also this, so the one in memory is wrong",
                Some(_) => "without optimizations, it's something else",
            };
            assert!(ours == expected, "seed {seed}: {sql}, {what}: {} rows instead of {}, and row {differs} is {:?} instead of {:?}. {}{}", ours.len(), expected.len(), ours.get(differs), expected.get(differs), which(), note_of(&result));
        }
    }
    println!("limit in MB, queries, had enough, waited for a table on disk, split a partition again: {all:?}. {} of {asked} took too long, and {large} more already did in memory. {stopped} started again because of far too many pairs. {same_as_plain} were compared without optimizations", slow.len());
    // If there are more, something may hang, or got far slower.
    assert!(large <= 1 + asked / 10, "{large} more than {asked} took too long in memory");
    assert!(slow.len() <= 1 + asked / 20, "{} of {asked} took too long:\n{}", slow.len(), slow.join("\n"));
}

/// A few rows with very long texts are sorted by something else, or by these texts. To choose ranges for them on disk, a sample of the rows is copied, which must not have the same texts many times.
#[test]
fn few_rows_with_very_long_texts() {
    let texts: Vec<Option<String>> = (0..6).map(|row| Some(format!("{}{}", row * 5 % 6, "a long text ".repeat(200_000)))).collect();
    let spill = SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), from: 0, ..Default::default() };
    let mut engine = make_engine(Options { query_memory: 100 << 20, spill, ..options() });
    engine.add("t", MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&[3, 1, 2, 6, 5, 4])), ("t".into(), MemoryColumn::text(&texts))]));
    for (sql, expected) in [("SELECT k, t FROM t ORDER BY k", [1, 2, 3, 4, 5, 6]), ("SELECT k, t FROM t ORDER BY t", [3, 4, 5, 6, 2, 1])] {
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        let keys: Vec<String> = result.rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string()).collect();
        assert_eq!(keys, expected.map(|key: i64| key.to_string()), "{sql}");
    }
}

/// Each order carries the long text of its customer once customers are on disk, so all orders together have three to six times the limit. That has to work every time, and not only if threads happen to
/// have the right parts at the right moment.
#[test]
fn rows_that_carry_long_texts() {
    const CUSTOMERS: usize = 40_000;
    const ORDERS: usize = 200_000;
    let ints = |values: &mut dyn Iterator<Item = usize>| MemoryColumn::int64(&values.map(|value| value as i64).collect::<Vec<_>>());
    let text = |customer: usize| format!("customer {customer:05} {}", "with a long comment ".repeat(20));
    let texts: Vec<Option<String>> = (0..CUSTOMERS).map(|customer| Some(text(customer))).collect();
    let customers = vec![("k".to_string(), ints(&mut (0..CUSTOMERS))), ("t".into(), MemoryColumn::text(&texts))];
    let orders = vec![("k".to_string(), ints(&mut (0..ORDERS))), ("c".into(), ints(&mut (0..ORDERS).map(|order| order * 7919 % CUSTOMERS)))];
    let items = vec![("o".to_string(), ints(&mut (0..3 * ORDERS).map(|item| item * 7919 % ORDERS)))];
    let engine = |megabytes: usize| {
        let spill = SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), ..Default::default() };
        let mut engine = make_engine(Options { query_memory: megabytes << 20, spill, record: true, ..options() });
        for (name, columns) in [("customers", &customers), ("orders", &orders), ("items", &items)] {
            engine.add(name, MemoryTable::new(columns.clone()));
        }
        engine
    };
    let sql = "SELECT count(*), min(t), max(t), sum(o) FROM items JOIN orders ON orders.k = o JOIN customers ON customers.k = c";
    let expected = [format!("{}|{}|{}|{}", 3 * ORDERS, text(0), text(CUSTOMERS - 1), 3 * (0..ORDERS).sum::<usize>())];
    for megabytes in [16, 24, 32].repeat(4) {
        let result = query_in_time(&engine(megabytes), sql, 60).unwrap_or_else(|error| panic!("with {megabytes} MB: {error}"));
        assert_eq!(sorted(&result), expected, "with {megabytes} MB");
        assert_eq!(result.record.iter().filter(|note| note.text.contains("rows wait for the rest of")).count(), 2, "both tables are on disk");
    }
}

/// All rows as text, in any order.
fn sorted(result: &runtime::QueryResult) -> Vec<String> {
    let mut rows: Vec<String> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join("|")).collect();
    rows.sort();
    rows
}
