//! A storage like a remote database could be: it's slow, and each part of it can only be read once for each query.

use crate::{common::*, parquet_writer::{Contents, write}};
use runtime::{AddedFilters, BoxFuture, End, Engine, JoinOptions, Options, Storage};
use std::{
    io,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

/// Its first bytes are read when it's opened, which doesn't count.
pub struct OnceFile {
    bytes: Vec<u8>,
    is_remote: bool,
    read: Mutex<Vec<Range<u64>>>,
    pub requests: AtomicUsize,
}

impl OnceFile {
    /// Forgets what was read, for the next query.
    pub fn start(&self) {
        self.read.lock().unwrap().clear();
        self.requests.store(0, SeqCst);
    }

    /// How many bytes were read since then.
    fn bytes_read(&self) -> u64 {
        self.read.lock().unwrap().iter().map(|range| range.end - range.start).sum()
    }
}

struct Shared(Arc<OnceFile>);

impl Storage for Shared {
    fn name(&self) -> String {
        "once".into()
    }

    fn is_remote(&self) -> bool {
        self.0.is_remote
    }

    fn is_repeatable(&self) -> bool {
        false
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let bytes = &self.0.bytes;
        let end = End { size: bytes.len() as u64, bytes: bytes[bytes.len().saturating_sub(len)..].to_vec().into() };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let file = self.0.clone();
        Box::pin(async move {
            file.requests.fetch_add(ranges.len(), SeqCst);
            if file.is_remote {
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
            let mut buffers = vec![];
            for (range, mut buffer) in ranges {
                let mut read = file.read.lock().unwrap();
                if let Some(before) = read.iter().find(|before| before.start < range.end && range.start < before.end) {
                    return Err(io::Error::other(format!("{before:?} was read already, and now {range:?}")));
                }
                buffer[..(range.end - range.start) as usize].copy_from_slice(&file.bytes[range.start as usize..range.end as usize]);
                read.push(range);
                buffers.push(buffer);
            }
            Ok(buffers)
        })
    }
}

/// Adds a table with these rows, in a file like that.
pub fn add_once(engine: &mut Engine, name: &str, columns: &[TestColumn], is_remote: bool, random: &mut Random) -> Arc<OnceFile> {
    let bytes = write(columns, 0..columns[0].values.len(), Contents::Same, random).bytes;
    let file = Arc::new(OnceFile { bytes, is_remote, read: Default::default(), requests: Default::default() });
    let table = engine.open_storage("parquet", &[], vec![Arc::new(Shared(file.clone()))]).unwrap();
    engine.add(name, table);
    file.start();
    file
}

/// Everything that one of these queries reads is only read once, and only the columns that it uses. Also if a filter is left out while the query runs.
#[test]
fn tables_are_only_read_once() {
    for added_filters in [AddedFilters::Adaptive, AddedFilters::NeverKept] {
        only_read_once(JoinOptions { added_filters, ..Default::default() });
    }
}

fn only_read_once(joins: JoinOptions) {
    let numbers = |factor: i64| (0..5000).map(|i| Some(i * factor % 5003)).collect();
    let columns = [("k", 7), ("x", 11), ("y", 13)].map(|(name, factor)| TestColumn::new(name, runtime::Type::Int64, numbers(factor), false));
    let mut engine = make_engine(Options { threads: 3, joins, ..Default::default() });
    let files = ["t", "u"].map(|name| add_once(&mut engine, name, &columns, true, &mut Random(5)));
    let read = |sql: &str| {
        files.iter().for_each(|file| file.start());
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        (rows(&result)[0][0].unwrap(), [&files[0], &files[1]].map(|file| file.bytes_read()))
    };
    // How large each column is.
    let size = |table: usize, column: char| read(&format!("SELECT sum({column}) FROM {}", ["t", "u"][table])).1[table];
    let same = |sql: &str, columns: [&str; 2]| {
        let (_, bytes) = read(sql);
        assert_eq!(bytes, [0, 1].map(|table| columns[table].chars().map(|column| size(table, column)).sum::<u64>()), "{sql}");
    };
    // That's true for all rows, but statistics don't say so. Otherwise, row groups with a single row could be skipped, whatever they are filtered by.
    let any = |column: &str| format!("{column} // 7 * 7 <= {column}");
    same(&format!("SELECT sum(k) FROM t WHERE {}", any("x")), ["kx", ""]);
    same("SELECT count(*) FROM t WHERE x > (SELECT avg(x) FROM t)", ["x", ""]);
    same("SELECT count(*) FROM t JOIN u ON t.k = u.x", ["k", "x"]);
    same(&format!("SELECT count(*) FROM t AS a JOIN t AS b ON a.k = b.x WHERE {}", any("a.y")), ["kxy", ""]);
    same(&format!("SELECT count(*) FROM (SELECT k FROM t UNION ALL SELECT k FROM t WHERE {} UNION ALL SELECT x FROM u)", any("x")), ["kx", "x"]);
    same("SELECT count(*) FROM t, u", ["", ""]);
    same("SELECT sum(s) FROM (SELECT k, count(*) FROM t WHERE k % 10 = 3 GROUP BY k) AS a LEFT JOIN (SELECT k, sum(x) AS s FROM u GROUP BY k) AS b ON a.k = b.k", ["k", "kx"]);
    // The subquery first runs for all of its keys, and fails. Then it runs again for those that are needed.
    let (count, _) = read("SELECT count(*) FROM t WHERE x > 0 AND k > (SELECT sum(5 // u.k) FROM u WHERE u.k = t.y)");
    assert!(count > 0);
}
