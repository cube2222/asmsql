//! Queries that need more memory than they may take, and put the rest on disk. Whether they return the right results in all kinds of cases is a part of the tests about groups and
//! subqueries, and of the end-to-end suite. This is about limits, and about disks with problems.

use crate::common::*;
use runtime::{Cancel, Disk, Engine, Error, Folder, GroupOptions, MemoryColumn, MemoryTable, MergeEarly, Options, Place, SpillOptions, Strategy, Type, UseZstd, Value};
use std::{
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
    /// The most that were open at the same time, and what was written to all of them.
    most_open: AtomicUsize,
    written: Arc<AtomicUsize>,
    /// How many bytes were still there when the last one was closed.
    left: Arc<AtomicUsize>,
}

struct FakeDisk {
    problem: Problem,
    blocks: Mutex<HashMap<u64, Vec<u8>>>,
    written: Arc<AtomicUsize>,
    left: Arc<AtomicUsize>,
}

struct Shared(Arc<Fake>);

impl Place for Shared {
    fn name(&self) -> String {
        "a fake".into()
    }

    fn open(&self) -> io::Result<Arc<dyn Disk>> {
        let disk = Arc::new(FakeDisk { problem: self.0.problem, blocks: Mutex::default(), written: self.0.written.clone(), left: self.0.left.clone() });
        let mut all = self.0.all.lock().unwrap();
        all.push(Arc::downgrade(&disk));
        self.0.most_open.fetch_max(all.iter().filter(|disk| disk.strong_count() > 0).count(), Relaxed);
        Ok(disk)
    }
}

impl Disk for FakeDisk {
    fn write(&self, at: u64, parts: &[&[u8]]) -> io::Result<()> {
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
        self.blocks.lock().unwrap().remove(&range.start).expect("nothing is given back twice");
    }
}

impl Drop for FakeDisk {
    fn drop(&mut self) {
        self.left.store(self.blocks.lock().unwrap().values().map(Vec::len).sum(), Relaxed);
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
    let mut engine = Engine::new(Options { query_memory: megabytes << 20, spill, record: true, ..options() });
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
            assert_eq!(fake.left.load(Relaxed), 0, "{sql}: everything that was read has to be gone");
            assert!(fake.all.lock().unwrap().iter().all(|disk| disk.strong_count() == 0));
            assert!(fake.most_open.load(Relaxed) <= 1);
        }
        assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 0);
    }
    // If a thread merges its partitions early enough, the smallest ones sometimes fit.
    assert!(on_disk >= 6 && failed <= 2, "of 12, {on_disk} went to disk, and {failed} failed");
}

/// Once a `LIMIT` has enough, threads leave their parts alone. Others that wait for these have to stop as well.
#[test]
fn enough_groups() {
    let engine = engine_with(40, SpillOptions { to: Some(Arc::new(Shared(Arc::default()))), least: 1 << 20, ..Default::default() }, &table());
    for limit in [1, 100, 10_000].into_iter().cycle().take(30) {
        let result = engine.query(&format!("SELECT t, n + 1 FROM (SELECT t, count(*) AS n FROM t GROUP BY t) WHERE n > 2 LIMIT {limit}")).unwrap();
        assert_eq!(result.rows.len(), limit);
    }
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
        let fake = Arc::new(Fake { problem, ..Default::default() });
        let engine = engine_with(32, SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, &table);
        let error = engine.query("SELECT count(*) FROM (SELECT t, count(*) FROM t GROUP BY t)").err().unwrap();
        assert_eq!(error.to_string(), message);
        // Nobody waits for the last writes, but they don't take long.
        let start = Instant::now();
        while fake.all.lock().unwrap().iter().any(|disk| disk.strong_count() > 0) {
            assert!(start.elapsed() < Duration::from_secs(5), "{problem:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    // A slow one takes longer, but it works, and it can be cancelled.
    let slow = |milliseconds: u64| {
        let fake = Arc::new(Fake { problem: Problem::Slow(Duration::from_millis(milliseconds)), ..Default::default() });
        engine_with(32, SpillOptions { to: Some(Arc::new(Shared(fake))), ..Default::default() }, &table)
    };
    let sql = "SELECT count(*), sum(n) FROM (SELECT t, count(*) AS n FROM t GROUP BY t)";
    assert_eq!(numbers(&slow(2).query(sql).unwrap()), [KEYS as i64, ROWS as i64]);
    let (engine, cancel, start) = (slow(3000), Cancel::new(), Instant::now());
    std::thread::scope(|scope| {
        let query = scope.spawn(|| engine.query_with(sql, &cancel));
        std::thread::sleep(Duration::from_millis(800));
        cancel.cancel();
        assert!(matches!(query.join().unwrap(), Err(Error::Cancelled)));
    });
    assert!(start.elapsed() < Duration::from_millis(2500), "{:?}", start.elapsed());
}

/// If there isn't even enough memory for the smallest steps, that's an error, and it doesn't take forever.
#[test]
fn far_too_little_memory() {
    let table = table();
    for bytes in [1 << 10, 200 << 10, 2 << 20] {
        let fake = Arc::new(Fake::default());
        let mut engine: InTime = Engine::new(Options { query_memory: bytes, spill: SpillOptions { to: Some(Arc::new(Shared(fake.clone()))), ..Default::default() }, ..options() }).into();
        engine.add("t", MemoryTable::new(table.to_vec()));
        let start = Instant::now();
        let result = engine.query("SELECT count(*), sum(n) FROM (SELECT t, k, v, count(*) AS n FROM t GROUP BY t, k, v)");
        assert!(matches!(result, Err(Error::QueryMemory(_))), "{bytes}: {:?}", result.map(|result| numbers(&result)));
        assert!(start.elapsed() < Duration::from_secs(20) && fake.written.load(Relaxed) < 1 << 30);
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
            };
            let (threads, megabytes) = (1 + random.below(4), *random.pick(&[4, 10, 30, 100, 1000]));
            let what = format!("{threads} threads, {megabytes} MB, {groups:?}, from {}, at least {}, blocks of {:?}, zstd {:?}", spill.from, spill.least, spill.block, spill.zstd);
            let mut engine: InTime = Engine::new(Options { threads, query_memory: megabytes << 20, groups, spill, record: true, ..options() }).into();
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
