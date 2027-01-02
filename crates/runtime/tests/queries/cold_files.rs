//! Files that aren't in memory yet. What they bring in time depends on the disk, so these tests look at which bytes are read.

use crate::common::*;
use parquet::{ParquetOptions, PartOptions, SkipOptions};
use runtime::{BoxFuture, End, Engine, FileBytes, Options, Storage};
use std::{
    io,
    ops::Range,
    sync::{Arc, Mutex},
    time::Duration,
};

/// A local file. Only what was read before is in memory.
#[derive(Clone)]
struct ColdFile {
    bytes: Arc<Vec<u8>>,
    read: Arc<Mutex<Vec<Range<usize>>>>,
    is_remote: bool,
}

impl ColdFile {
    fn new(bytes: Vec<u8>) -> Self {
        ColdFile { bytes: Arc::new(bytes), read: Arc::default(), is_remote: false }
    }

    /// What was read since the last call. After that, nothing is in memory anymore.
    fn take(&self) -> Vec<Range<usize>> {
        std::mem::take(&mut self.read.lock().unwrap())
    }
}

/// The bytes in some ranges, each of them once.
fn total(ranges: &[Range<usize>]) -> usize {
    let (mut ranges, mut end, mut total) = (ranges.to_vec(), 0, 0);
    ranges.sort_by_key(|range| range.start);
    for range in ranges {
        total += range.end.max(end) - range.start.max(end);
        end = end.max(range.end);
    }
    total
}

impl Storage for ColdFile {
    fn name(&self) -> String {
        "cold.parquet".into()
    }

    fn is_remote(&self) -> bool {
        self.is_remote
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let (size, bytes) = (self.bytes.len(), self.bytes.clone());
        let end = End { size: size as u64, bytes: FileBytes::Shared(bytes, size - len.min(size)..size) };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let file = self.clone();
        Box::pin(async move {
            // Then others can go first.
            tokio::time::sleep(Duration::from_micros(100)).await;
            for (range, buffer) in &mut ranges {
                let range = range.start as usize..range.end as usize;
                buffer[..range.len()].copy_from_slice(&file.bytes[range.clone()]);
                file.read.lock().unwrap().push(range);
            }
            Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect())
        })
    }

    fn cached(&self, range: Range<u64>, _: usize) -> Option<FileBytes> {
        let range = range.start as usize..range.end as usize;
        let mut wanted = range.start;
        let mut read = self.read.lock().unwrap().clone();
        read.sort_by_key(|range| range.start);
        read.into_iter().filter(|read| read.end > range.start).for_each(|read| if read.start <= wanted { wanted = wanted.max(read.end) });
        (wanted >= range.end).then(|| {
            // Something else can come after it.
            let padded = Arc::new([&self.bytes[range.clone()], &[7; 200]].concat());
            FileBytes::Shared(padded, 0..range.len())
        })
    }
}

/// As [`Options::late_from`]: columns are always read later, or never.
const ALWAYS: u64 = 0;
const NEVER: u64 = u64::MAX / 8;

fn engine_with(file: &ColdFile, late_from: u64, skip: SkipOptions) -> Engine {
    let parts = PartOptions { rows: 1024, ..Default::default() };
    let mut engine = with_parquet(Options { threads: 3, late_from, record: true, ..options() }, ParquetOptions { skip, parts });
    let table = engine.open_storage("parquet", &[], vec![Arc::new(file.clone())]).unwrap();
    engine.add("t", table);
    file.take();
    engine
}

/// 200,000 rows, whose times start again every 10,000 rows, as in the logs of many users. Texts and other columns make up most of the file.
const ROWS: &str = "SELECT ((i % 10000) * 100 + hash(i) % 1000)::BIGINT * 200000 + i AS time, CASE WHEN hash(i, 3) % 50 = 0 THEN 'x google ' ELSE 'y ' END || md5(i::VARCHAR) AS url,
    md5((i + 1)::VARCHAR) || md5((i + 2)::VARCHAR) AS a, hash(i, 1)::DOUBLE AS b, if(i % 3 = 0, NULL, i) AS c FROM range(200000) r(i)";

/// A file without an index, with row groups of 40,000 rows, and a new page after 1,024 rows if they have at least as many bytes. A dictionary can be a large part of a column.
fn without_index(rows: &str, page: usize, has_dictionaries: bool) -> Vec<u8> {
    let directory = Directory::new(&format!("cold-files-{:?}", std::thread::current().id()));
    let [one, other] = ["one.parquet", "other.parquet"].map(|name| directory.0.join(name));
    duckdb(&format!("COPY ({rows}) TO '{}' (FORMAT parquet);", one.display()));
    let script = format!("import sys, pyarrow.parquet as p; p.write_table(p.read_table(sys.argv[1]), sys.argv[2], row_group_size=40000, data_page_size={page}, use_dictionary={})", if has_dictionaries { "True" } else { "False" });
    let mut command = std::process::Command::new("uv");
    command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python", "-c", &script]).args([&one, &other]);
    assert!(command.status().unwrap().success());
    std::fs::read(other).unwrap()
}

/// The same with an index, as we write it, and pages of 20,000 rows.
fn with_index(rows: &str) -> Vec<u8> {
    let directory = Directory::new(&format!("cold-files-{:?}", std::thread::current().id()));
    let path = directory.0.join("x.parquet");
    make_engine(options()).query(&format!("COPY ({rows}) TO '{}' (ROW_GROUP_SIZE 100000)", path.display())).unwrap();
    std::fs::read(path).unwrap()
}

/// What decides about the order is read first, and then everything that the filter needs, but only the pages where a row can still be good enough. All other columns are only read for the result.
#[test]
fn first_rows_need_few_bytes() {
    let file = ColdFile::new(without_index(ROWS, 10_000, false));
    let always = SkipOptions { always: true, ..Default::default() };
    let usual = [(NEVER, SkipOptions { keys: false, ..always }), (ALWAYS, SkipOptions { keys: false, ..always }), (NEVER, always), (ALWAYS, always)];
    for (rest, most) in [
        // In percent: with everything, and with only one of both.
        ("WHERE url LIKE '%google%' ORDER BY time LIMIT 10", [45, 62, 60]),
        ("WHERE url LIKE '%google%' ORDER BY time DESC LIMIT 10 OFFSET 5", [45, 62, 60]),
        ("WHERE c > 1000 AND url LIKE '%google%' ORDER BY time, url LIMIT 1", [45, 62, 60]),
        // The bounds of the key are enough.
        ("ORDER BY time LIMIT 10", [32, 32, 60]),
        // Nothing can be left out, apart from the other columns.
        ("WHERE url LIKE '%nothing has this%' ORDER BY time LIMIT 10", [48, 48, 100]),
    ] {
        let sql = format!("SELECT * FROM t {rest}");
        let expected = &expected(&format!("CREATE VIEW t AS {ROWS};\n"), std::slice::from_ref(&sql))[0];
        let read = usual.map(|(late_from, skip)| {
            let engine = engine_with(&file, late_from, skip);
            check(&sql, engine.query(&sql), expected);
            total(&file.take()) * 100 / file.bytes.len()
        });
        let [all, late, key, both] = read;
        assert!(all > 95 && both <= most[0] && late <= most[1] && key <= most[2], "{sql}: {read:?}% of the file");
    }
}

/// Every read takes a while there, so nothing waits for the key. But columns can still come later.
#[test]
fn first_rows_of_remote_files() {
    let file = ColdFile { is_remote: true, ..ColdFile::new(without_index(ROWS, 10_000, false)) };
    let sql = "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY time LIMIT 2";
    let expected = &expected(&format!("CREATE VIEW t AS {ROWS};\n"), &[sql.into()])[0];
    let reads = [NEVER, ALWAYS].map(|late_from| {
        let engine = engine_with(&file, late_from, SkipOptions::default());
        check(sql, engine.query(sql), expected);
        let reads = file.take();
        (reads.len(), total(&reads) * 100 / file.bytes.len())
    });
    // Five row groups with five columns each. Then it's only two columns, and three others in at most two row groups.
    assert!(reads[0] == (25, 99) && reads[1].0 <= 10 + 2 * 5 && reads[1].1 < 70, "{reads:?}");
}

/// Reading the key first takes longer than what it saves if it's most of what a query reads.
#[test]
fn large_keys_are_not_read_first() {
    let file = ColdFile::new(without_index(ROWS, 10_000, false));
    for (columns, is_first) in [("url", true), ("c", false)] {
        let engine = engine_with(&file, NEVER, SkipOptions::default());
        let result = engine.query(&format!("SELECT {columns} FROM t WHERE {columns} IS NOT NULL ORDER BY time LIMIT 10")).unwrap();
        assert_eq!(skipped(&result).iter().any(|(.., by)| *by == "sort key"), is_first, "{columns}: {}", record_of(&result));
    }
}

/// The first rows give a bound that leaves out those after them, and then there are better ones. These still have to be found again by their places.
#[test]
fn rows_after_others_that_were_left_out() {
    let rows = "SELECT CASE i // 2048 WHEN 0 THEN 10000 WHEN 1 THEN 90000 ELSE 0 END + i AS time, md5(i::VARCHAR) AS url, i FROM range(8192) r(i)";
    let sql = "SELECT i, time, url FROM t WHERE url LIKE '%a%' ORDER BY time LIMIT 5";
    let expected = &expected(&format!("CREATE VIEW t AS {rows};\n"), &[sql.into()])[0];
    for bytes in [without_index(rows, 1000, false), with_index(rows)] {
        let file = ColdFile::new(bytes);
        let skip = SkipOptions { always: true, ..Default::default() };
        let mut engine = with_parquet(Options { threads: 1, late_from: ALWAYS, ..options() }, ParquetOptions { skip, ..Default::default() });
        let table = engine.open_storage("parquet", &[], vec![Arc::new(file.clone())]).unwrap();
        engine.add("t", table);
        file.take();
        check(sql, engine.query(sql), expected);
    }
}

/// Columns that are only read later need to find the right rows again, also if pages were left out.
#[test]
fn random_queries() {
    let columns = columns(20_000, 5);
    let directory = Directory::new("cold-files-random");
    let setup = create_table(&columns, &directory.0);
    let path = directory.0.join("t.parquet");
    duckdb(&format!("{setup}COPY t TO '{}' (FORMAT parquet);", path.display()));
    let rows = format!("FROM '{}'", path.display());
    let mut queries = row_queries(&columns, "t", 150, 3);
    queries.extend(first_rows(&columns, "t", 150, 4));
    let expected = expected_in_order(&setup, &queries);
    let always = SkipOptions { always: true, ..Default::default() };
    for (name, bytes) in [("without an index", without_index(&rows, 1000, true)), ("with an index", with_index(&rows))] {
        let file = ColdFile::new(bytes);
        for (late_from, skip) in [(ALWAYS, always), (NEVER, always), (ALWAYS, SkipOptions::default())] {
            let engine = engine_with(&file, late_from, skip);
            for (query, expected) in queries.iter().zip(&expected) {
                check_rows(&format!("{name}, {late_from}, {skip:?}"), query, engine.query(&query.sql), expected);
                file.take();
            }
        }
    }
}
