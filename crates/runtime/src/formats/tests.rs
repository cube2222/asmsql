//! Queries over the [tiny format](super::tiny), and over one that also has pieces.

/// An engine with CSV and JSON.
pub fn with_lines(options: Options) -> Engine {
    Engine::new(options).with_format(CsvFormat::default()).with_format(JsonFormat::default())
}

use super::tiny::Tiny;
use crate::{Cancel, Engine, Filtering, MemoryColumn, MemoryTable, Options};
use extension::{
    BATCH, BoxFuture, ColumnBatch, Facts, Fetch, FileFormat, GivenOption, Hints, Memory, Names, NeededFiles, NewTable, OpenFile, Opener, Part, PassOn, Piece, Pieces, Preparing, ROWS_PER_STEP, ReadBatch, ReadWith, Reader, Reading, Result, Schema,
    Statistics, Storage, Table, Taken, Thread, Type, Values, WrongOption,
};
use futures_util::{FutureExt, StreamExt, stream};
use lines::{CsvFormat, JsonFormat};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs,
    future::ready,
    path::PathBuf,
    ptr::null,
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}},
    time::{Duration, Instant},
};
use tokio::time::sleep;

fn engine(threads: usize) -> Engine {
    with_lines(Options { threads, ..Options::default() }).with_format(Tiny)
}

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("tiny-{name}-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    folder
}

pub(crate) fn rows_of(engine: &Engine, sql: &str) -> Vec<Vec<Option<String>>> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect()
}

/// Queries that use everything that the engine adds to a format, and that could leave out some of the work: each of them has to return the same as for CSV files with the same rows.
#[test]
fn everything_else_comes_from_the_engine() {
    let folder = folder("test");
    // More than one batch in some files, and none in one.
    for (file, count) in [5000, 1, 0, 2048, 700].into_iter().enumerate() {
        let folder = folder.join(format!("part={}", file / 2));
        fs::create_dir_all(&folder).unwrap();
        let (mut csv, mut tiny) = ("a,b,c\n".to_string(), b"a b c\n".to_vec());
        for i in 0..count {
            let row = [file as i64 * 10_000 + i, i * 7919 % 1000 - 500, i % 13];
            writeln!(csv, "{},{},{}", row[0], row[1], row[2]).unwrap();
            row.iter().for_each(|number| tiny.extend(number.to_le_bytes()));
        }
        fs::write(folder.join(format!("{file}.csv")), csv).unwrap();
        fs::write(folder.join(format!("{file}.tiny")), tiny).unwrap();
    }
    let queries = [
        "SELECT count(*) FROM t",
        "SELECT * FROM t ORDER BY a",
        "SELECT sum(b), min(a), max(c), count(DISTINCT b) FROM t WHERE b > 100",
        "SELECT c, count(*), sum(a) FROM t WHERE b BETWEEN -5 AND 300 OR c = 3 GROUP BY c ORDER BY c",
        "SELECT a, b FROM t WHERE a = 30000 OR a IN (10000, 4999, 47)",
        "SELECT a FROM t WHERE b = 77777",
        "SELECT a, b FROM t ORDER BY b DESC, a LIMIT 10",
        "SELECT count(*) FROM (SELECT a FROM t LIMIT 3000)",
        "SELECT count(*) FROM (SELECT a FROM t WHERE c = 1 LIMIT 5 OFFSET 2)",
        "SELECT part, count(*), max(a) FROM t GROUP BY part ORDER BY part",
        "SELECT sum(a) FROM t WHERE part = 1",
        "SELECT split_part(split_part(filename, '/', -1), '.', 1) AS file, count(*) FROM t WHERE part < 2 GROUP BY file ORDER BY file",
        "SELECT count(*), sum(x.b * y.c) FROM t AS x JOIN t AS y ON x.a = y.a + 1 WHERE y.b < 0",
        "SELECT x.a, y.a FROM t AS x LEFT JOIN t AS y ON x.a = 2 * y.b WHERE x.a < 50 ORDER BY x.a, y.a",
        "SELECT count(*), min(x.a) FROM t AS x WHERE NOT EXISTS (SELECT * FROM t AS y WHERE y.a = x.b)",
        "SELECT a, row_number() OVER (PARTITION BY c ORDER BY a) FROM t WHERE b > 480 ORDER BY a",
        "SELECT x.a, x.b FROM t AS x WHERE x.b = (SELECT max(y.b) FROM t AS y WHERE y.c = x.c) ORDER BY x.a",
        "SELECT a // 1000 AS k, avg(b) FROM t GROUP BY k HAVING count(*) > 10 ORDER BY k",
        "SELECT count(*) FROM (SELECT DISTINCT random() FROM t)",
    ];
    for threads in [1, 4] {
        let engine = engine(threads);
        for query in queries {
            let [tiny, csv] = ["tiny", "csv"].map(|ending| {
                let table = format!(" '{}/*/*.{ending}'", folder.display());
                rows_of(&engine, &query.replace("FROM t", &format!("FROM{table}")).replace("JOIN t", &format!("JOIN{table}")))
            });
            assert_eq!(tiny, csv, "{query}");
        }
    }
    fs::remove_dir_all(folder).unwrap();
}

/// Without an order, a `LIMIT` returns the first rows of a single file. Of several files, it can be any rows.
#[test]
fn limits() {
    let folder = folder("limit");
    for file in 0..100 {
        let numbers = (0..3000).flat_map(|i: i64| (file * 10_000 + i).to_le_bytes());
        fs::write(folder.join(format!("{file:02}.tiny")), b"a\n".iter().copied().chain(numbers).collect::<Vec<_>>()).unwrap();
    }
    for threads in [1, 4] {
        let engine = engine(threads);
        let one = |sql: &str| rows_of(&engine, &format!("SELECT a FROM '{}/07.tiny' {sql}", folder.display())).concat().into_iter().flatten().collect::<Vec<_>>();
        assert_eq!(one("LIMIT 3"), ["70000", "70001", "70002"]);
        assert_eq!(one("LIMIT 2 OFFSET 2500"), ["72500", "72501"]);
        assert_eq!(one("WHERE a % 1000 = 5 LIMIT 5"), ["70005", "71005", "72005"]);
        assert_eq!(one("LIMIT 0"), [""; 0]);
        let all = |sql: &str| rows_of(&engine, &format!("SELECT count(*), count(DISTINCT a), count(*) FILTER (WHERE a % 10000 < 3000) FROM (SELECT a FROM '{}/*.tiny' {sql})", folder.display()));
        assert_eq!(all("LIMIT 5000"), [["5000"; 3].map(|count| Some(count.into()))]);
        assert_eq!(all("WHERE a % 1000 = 5 LIMIT 250"), [["250"; 3].map(|count| Some(count.into()))]);
        assert_eq!(all("LIMIT 1000000"), [["300000"; 3].map(|count| Some(count.into()))]);
    }
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn broken_files() {
    let folder = folder("broken");
    let row = [1_i64, 2].map(i64::to_le_bytes).concat();
    let files = [
        ("empty", vec![], "there's no line with the names of the columns"),
        ("no_names", [7; 5000].to_vec(), "there's no line with the names of the columns"),
        ("no_text", b"a \xff\n".to_vec(), "the names of the columns aren't text"),
        ("half_a_row", [b"a b\n", &row[..], &row[..8]].concat(), "it ends within a row"),
        ("half_a_number", [b"a b\n", &row[..13]].concat(), "it ends within a row"),
    ];
    let engine = engine(2);
    let error = |path: String| engine.query(&format!("SELECT * FROM '{path}'")).map(|_| ()).unwrap_err().to_string();
    for (name, bytes, expected) in files {
        let path = format!("{}/{name}.tiny", folder.display());
        fs::write(&path, bytes).unwrap();
        assert_eq!(error(path.clone()), format!("{path}: {expected}"));
        fs::remove_file(path).unwrap();
    }
    for (name, names) in [("1", "a b\n"), ("2", "b a\n")] {
        fs::write(folder.join(format!("{name}.tiny")), [names.as_bytes(), &row].concat()).unwrap();
    }
    assert_eq!(error(format!("{}/*.tiny", folder.display())), format!("{0}/2.tiny has other columns than {0}/1.tiny", folder.display()));
    fs::remove_dir_all(folder).unwrap();
}

/// It says that all files are its own, also those of the other formats. But the ending of a file counts more than what it starts with.
struct Greedy(&'static Names);

impl FileFormat for Greedy {
    fn names(&self) -> &'static Names {
        self.0
    }

    fn recognizes(&self, _: &[u8]) -> bool {
        true
    }

    fn check(&self, _: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        Ok(())
    }

    fn opener(&self, table: &NewTable) -> Arc<dyn Opener> {
        Tiny.opener(table)
    }
}

#[test]
fn which_format_a_file_gets() {
    const NAMES: Names = Names { name: "greedy", endings: &["greedy"], can_be_compressed: false, functions: &["read_greedy"], options: &[] };
    let folder = folder("names");
    let write = |name: &str, bytes: &[u8]| {
        fs::write(folder.join(name), bytes).unwrap();
        format!("SELECT * FROM '{}'", folder.join(name).display())
    };
    let tiny = [b"a\n", &5_i64.to_le_bytes()[..]].concat();
    let new = || with_lines(Options::default()).with_format(parquet::ParquetFormat::default());
    let five = [[Some("5".to_string())]];
    let (csv, by_ending) = (write("x.csv", b"b\n7\n"), write("x.greedy", &tiny));
    write("x.other", &tiny);
    let engine = new().with_format(Greedy(&NAMES));
    assert_eq!(rows_of(&engine, &csv), [[Some("7".to_string())]]);
    assert_eq!(rows_of(&engine, &by_ending), five);
    assert_eq!(rows_of(&engine, &format!("SELECT * FROM read_greedy('{}')", folder.join("x.other").display())), five);
    // Pipes and files from the web can come without an ending.
    assert_eq!((engine.recognize(b"PAR1"), new().recognize(b"PAR1"), new().recognize(b"a,b\n")), (Some("greedy"), Some("parquet"), Some("csv")));
    // Nobody should get an answer from a file whose format isn't there.
    assert_eq!(with_lines(Options::default()).recognize(b"PAR1\x15\x04\x15\x00"), None);
    // The last one with a name counts, also if it's one of ours.
    let names = Box::leak(Box::new(Names { name: "csv", endings: &["csv"], functions: &["read_csv"], ..NAMES }));
    assert_eq!(rows_of(&new().with_format(Greedy(names)), &write("y.csv", &tiny)), five);
    assert_eq!(rows_of(&new(), &csv), [[Some("7".to_string())]]);
    fs::remove_dir_all(folder).unwrap();
}

/// The same files, but each of them is a piece. The smallest and largest numbers of a column are only known once the engine has asked for them.
#[derive(Default)]
struct WithPieces {
    /// Which columns it has asked for.
    prepared: Arc<Mutex<BTreeSet<usize>>>,
    /// Which pieces were read, each time.
    read: Arc<Mutex<Vec<Vec<usize>>>>,
    /// How many bytes it says that it needs for what's known then.
    needs: usize,
    /// How many tables there were of only some files.
    tables: Arc<AtomicUsize>,
}

struct TableWithPieces {
    of: Arc<dyn Table>,
    files: Vec<OpenFile>,
    pieces: Vec<Piece>,
    known: OnceLock<BTreeMap<usize, Vec<[i64; 2]>>>,
    format: Arc<WithPieces>,
}

impl WithPieces {
    fn table_of(&self, files: Vec<OpenFile>) -> Result<Arc<dyn Table>> {
        // Two columns.
        let pieces = files.iter().enumerate().map(|(file, open)| Piece { rows: (open.size as usize - "a b\n".len()) / 16, file }).collect();
        let of = Arc::new(Tiny).table(files.clone(), None).now_or_never().expect("it doesn't wait for anything")?;
        Ok(Arc::new(TableWithPieces { of, files, pieces, known: OnceLock::new(), format: Arc::new(self.again()) }))
    }

    fn again(&self) -> WithPieces {
        WithPieces { prepared: self.prepared.clone(), read: self.read.clone(), needs: self.needs, tables: self.tables.clone() }
    }
}

impl FileFormat for WithPieces {
    fn names(&self) -> &'static Names {
        Tiny.names()
    }

    fn recognizes(&self, start: &[u8]) -> bool {
        Tiny.recognizes(start)
    }

    fn check(&self, options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        Tiny.check(options)
    }

    fn opener(&self, _: &NewTable) -> Arc<dyn Opener> {
        Arc::new(self.again())
    }
}

impl Opener for WithPieces {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<Result<OpenFile>> {
        Arc::new(Tiny).open(file)
    }

    fn knows_columns(&self) -> bool {
        true
    }

    fn table(self: Arc<Self>, files: Vec<OpenFile>, _: Option<Arc<dyn Table>>) -> BoxFuture<Result<Arc<dyn Table>>> {
        Box::pin(ready(self.table_of(files)))
    }

    fn more(&self, files: Vec<OpenFile>, _: &dyn Table, _: &BTreeSet<usize>) -> Result<Option<Arc<dyn Table>>> {
        self.tables.fetch_add(1, Relaxed);
        self.table_of(files).map(Some)
    }
}

impl Table for TableWithPieces {
    fn schema(&self) -> Schema {
        self.of.schema()
    }

    fn pieces(&self) -> Option<&dyn Pieces> {
        Some(self)
    }

    fn held(&self) -> usize {
        self.known.get().map_or(0, |_| self.format.needs)
    }

    fn prepare<'s>(self: Arc<Self>, hints: &'s Hints, memory: &'s dyn Memory) -> Preparing<'s> {
        let of_conditions = hints.conditions.iter().map(|condition| condition.column).chain(hints.key_conditions.iter().map(|condition| condition.column));
        let columns: BTreeSet<usize> = of_conditions.chain(hints.best.iter().flat_map(|best| &best.keys).map(|key| key.column)).collect();
        self.format.prepared.lock().unwrap().extend(&columns);
        let ends = |file: &OpenFile, column: usize| {
            let bytes = fs::read(file.file.name()).unwrap();
            let numbers = bytes["a b\n".len()..].chunks_exact(8).skip(column).step_by(2).map(|bytes| i64::from_le_bytes(bytes.try_into().unwrap()));
            [numbers.clone().min().unwrap(), numbers.max().unwrap()]
        };
        if self.known.get().is_none() {
            match Taken::new(self.format.needs, memory) {
                Ok(taken) => taken.keep(),
                Err(error) => return Box::pin(ready(Err(error))),
            }
        }
        self.known.get_or_init(|| columns.iter().map(|column| (*column, self.files.iter().map(|file| ends(file, *column)).collect())).collect());
        Box::pin(ready(Ok(())))
    }

    fn read<'s>(self: Arc<Self>, needed: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        self.format.read.lock().unwrap().push(needed.pieces.clone());
        let Reading { parts, reader, .. } = self.of.clone().read(NeededFiles { files: vec![true; self.files.len()], pieces: vec![], best: None, is_remote: false }, with);
        // Each file is a part there.
        let count = Some(needed.pieces.len());
        let parts = parts.filter(move |part| ready(part.as_ref().is_ok_and(|(part, _)| needed.pieces.contains(&part.file)))).boxed();
        Reading { numbers: Some(self.files.len()), ..Reading::new(count, parts, Same(reader), &with) }
    }
}

struct Same<'s>(Box<dyn Reader + 's>);

impl Reader for Same<'_> {
    fn run(&self, part: Part, thread: Thread, to: &mut dyn PassOn) -> Result<()> {
        self.0.run(part, thread, to)
    }
}

impl Pieces for TableWithPieces {
    fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    fn statistics(&self, piece: usize, column: usize) -> Statistics<'_> {
        let ends = self.known.get().and_then(|known| known.get(&column)).map(|ends| ends[piece]);
        Statistics { min: ends.map(|[min, _]| min), max: ends.map(|[_, max]| max), nulls: Some(0), are_exact: true, ..Statistics::default() }
    }
}

/// Before each scan, a table is asked to read what it can say about the columns that matter: those with conditions, the keys of a join once the other table is known, and what rows are sorted by.
#[test]
fn statistics_that_have_to_be_read() {
    let folder = folder("prepare");
    for file in 0..10 {
        let rows = (0..1000).flat_map(|i: i64| [file * 1000 + i, i % 7]).flat_map(i64::to_le_bytes);
        fs::write(folder.join(format!("{file}.tiny")), b"a b\n".iter().copied().chain(rows).collect::<Vec<_>>()).unwrap();
    }
    let table = format!("'{}/*.tiny'", folder.display());
    let cases: [(&str, &str, &[usize], &[usize]); 6] = [
        ("SELECT count(*) FROM t WHERE a BETWEEN 2500 AND 3499", "1000", &[0], &[2, 3]),
        ("SELECT sum(b) FROM t WHERE a = 5003", "3", &[0], &[5]),
        ("SELECT count(*) FROM t WHERE b = 9 AND a > 0", "0", &[0, 1], &[]),
        ("SELECT count(b) FROM t WHERE a + b < 0", "0", &[], &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]),
        ("SELECT sum(b) FROM t JOIN (SELECT 7001 + i AS k FROM generate_series(1, 3) AS s(i)) AS u ON t.a = u.k", "9", &[0], &[7]),
        ("SELECT max(a) FROM (SELECT a FROM t ORDER BY a DESC LIMIT 5)", "9999", &[0], &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]),
    ];
    for (sql, expected, prepared, read) in cases {
        let format = WithPieces::default();
        let engine = with_lines(Options { threads: 2, ..Options::default() }).with_format(format.again());
        assert_eq!(rows_of(&engine, &sql.replace("FROM t", &format!("FROM {table} AS t"))), [[Some(expected.to_string())]], "{sql}");
        assert_eq!(*format.prepared.lock().unwrap(), prepared.iter().copied().collect(), "{sql}");
        assert_eq!(format.read.lock().unwrap().last().map_or(&[][..], |read| read), read, "{sql}");
    }
    fs::remove_dir_all(folder).unwrap();
}

/// What a table reads before a scan counts as memory of the query, but only once if several statements use the same table.
#[test]
fn memory_of_what_was_prepared() {
    let folder = folder("prepared");
    let path = folder.join("x.tiny").display().to_string();
    fs::write(&path, [b"a b\n", &[1_i64, 2].map(i64::to_le_bytes).concat()[..]].concat()).unwrap();
    let query = format!("SELECT b FROM '{path}' WHERE a > 0");
    let run = |needs: usize| {
        let engine = with_lines(Options { query_memory: 64 << 20, ..Options::default() }).with_format(WithPieces { needs, ..WithPieces::default() });
        let mut count = 0;
        engine.run_all(&format!("{query}; {query}; {query}"), &Cancel::new(), |result| count += result.rows.len()).map(|()| count).map_err(|error| error.to_string())
    };
    assert_eq!(run(40 << 20), Ok(3));
    assert_eq!(run(100 << 20), Err("the query needs more than the limit of 64 MB of memory".into()));
    // If the query ends early, the files are several tables, one after the other. Each of them is gone before the next one needs memory.
    // The first one has far more rows than all others, so each time, it asks for too few files.
    for file in 0..200 {
        let rows = [1_i64, 2].map(i64::to_le_bytes).concat().repeat(if file == 0 { 100 } else { 1 });
        fs::write(folder.join(format!("y{file}.tiny")), [b"a b\n", &rows[..]].concat()).unwrap();
    }
    let several = |needs: usize| {
        let format = WithPieces { needs, ..WithPieces::default() };
        let engine = with_lines(Options { query_memory: 64 << 20, ..Options::default() }).with_format(format.again());
        let rows = rows_of(&engine, &format!("SELECT b FROM '{}/y*.tiny' WHERE a > 0 LIMIT 190", folder.display()));
        (rows.len(), format.tables.load(Relaxed))
    };
    let (rows, tables) = several(20 << 20);
    assert_eq!(rows, 190);
    assert!(tables * 20 > 64, "{tables} tables would have fit into the limit");
    fs::remove_dir_all(folder).unwrap();
}

/// Says something wrong about how many rows the tables of another format have.
struct Wrong<F>(F, isize);

/// Also about the pieces, if it has any.
struct WrongTable(Arc<dyn Table>, Vec<Piece>, isize);

impl<F: FileFormat> FileFormat for Wrong<F> {
    fn names(&self) -> &'static Names {
        self.0.names()
    }

    fn recognizes(&self, start: &[u8]) -> bool {
        self.0.recognizes(start)
    }

    fn check(&self, options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        self.0.check(options)
    }

    fn opener(&self, table: &NewTable) -> Arc<dyn Opener> {
        Arc::new(Wrong(self.0.opener(table), self.1))
    }
}

impl Opener for Wrong<Arc<dyn Opener>> {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<Result<OpenFile>> {
        self.0.clone().open(file)
    }

    fn knows_columns(&self) -> bool {
        self.0.knows_columns()
    }

    fn table(self: Arc<Self>, files: Vec<OpenFile>, _: Option<Arc<dyn Table>>) -> BoxFuture<Result<Arc<dyn Table>>> {
        Box::pin(async move {
            let table = self.0.clone().table(files, None).await?;
            let mut pieces = table.pieces().map_or(vec![], |known| known.pieces().to_vec());
            pieces.iter_mut().for_each(|piece| piece.rows = piece.rows.saturating_add_signed(self.1));
            Ok(Arc::new(WrongTable(table, pieces, self.1)) as _)
        })
    }
}

impl Table for WrongTable {
    fn schema(&self) -> Schema {
        let schema = self.0.schema();
        Schema { facts: Facts { most_rows: 5_usize.saturating_add_signed(self.2), ..schema.facts }, ..schema }
    }

    fn read<'s>(self: Arc<Self>, needed: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        self.0.clone().read(needed, with)
    }

    fn pieces(&self) -> Option<&dyn Pieces> {
        if self.1.is_empty() { None } else { Some(self) }
    }
}

impl Pieces for WrongTable {
    fn pieces(&self) -> &[Piece] {
        &self.1
    }

    fn statistics(&self, _: usize, _: usize) -> Statistics<'_> {
        Statistics::default()
    }
}

/// Generated code relies on how many rows there are at most, so it's an error if a table has more of them than it says.
#[test]
fn more_rows_than_a_table_says() {
    let folder = folder("rows");
    let path = folder.join("five.tiny").display().to_string();
    let rows = (0..5_i64).flat_map(|i| [i, 10 * i]).flat_map(i64::to_le_bytes);
    fs::write(&path, b"a b\n".iter().copied().chain(rows).collect::<Vec<_>>()).unwrap();
    for (sql, expected) in [("SELECT sum(a) FROM t", "10"), ("SELECT count(b) FROM t WHERE a > 0", "4"), ("SELECT max(x.a + y.b) FROM t AS x JOIN t AS y ON x.a = y.a", "44")] {
        let sql = sql.replace("FROM t", &format!("FROM '{path}'")).replace("JOIN t", &format!("JOIN '{path}'"));
        for difference in [1, 0, -1, -5] {
            for engine in [with_lines(Options::default()).with_format(Wrong(Tiny, difference)), with_lines(Options::default()).with_format(Wrong(WithPieces::default(), difference))] {
                let result = engine.query(&sql).map(|result| result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<String>>()).collect::<Vec<_>>());
                // If it says that there are none, nobody reads it.
                match result {
                    Ok(rows) if difference >= 0 => assert_eq!(rows, [[expected]], "{sql}"),
                    Ok(_) => assert_eq!(difference, -5, "{sql}"),
                    Err(error) => assert_eq!(error.to_string(), format!("{path}: the table has more rows than the {} that it can have, going by what's known about it", 5 + difference), "{sql}"),
                }
            }
        }
    }
    fs::remove_dir_all(folder).unwrap();
}

/// A table that has no files to read: its parts bring their numbers along, as if they had come from a server. They come in any order, nobody knows how many there will be, and one of them can fail.
#[derive(Default)]
pub(crate) struct FromServer {
    pub parts: usize,
    /// How long each part takes until it's there.
    pub takes: Duration,
    /// If one of the parts fails, the number of that.
    pub fails: Option<usize>,
    /// How many bytes the parts have that aren't dropped yet, and at most at the same time.
    pub held: Arc<[AtomicUsize; 2]>,
}

struct Numbers(Vec<i64>, Arc<[AtomicUsize; 2]>);

impl Drop for Numbers {
    fn drop(&mut self) {
        self.1[0].fetch_sub(8 * self.0.len(), Relaxed);
    }
}

/// How many numbers each part has.
pub(crate) const NUMBERS: usize = 4096;

/// How many bytes can be there ahead of what's processed.
const AHEAD: usize = 1 << 20;

impl Table for FromServer {
    fn schema(&self) -> Schema {
        Schema::unknown([("a".to_string(), Type::Int64)])
    }

    fn read<'s>(self: Arc<Self>, _: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let table = self.clone();
        let part = move |number: usize| {
            let table = table.clone();
            async move {
                if !table.takes.is_zero() {
                    sleep(table.takes).await;
                }
                if table.fails == Some(number) {
                    return Err(extension::Error::Unreadable("the server is gone".into()));
                }
                let bytes = 8 * NUMBERS;
                let held = table.held[0].fetch_add(bytes, Relaxed) + bytes;
                table.held[1].fetch_max(held, Relaxed);
                // They're numbered as they come, whatever is in there. With a prime number, each of them comes once.
                let first = (number * 7919 % table.parts * NUMBERS) as i64;
                Ok((Part::new(number, 0, Numbers((first..first + NUMBERS as i64).collect(), table.held.clone())), Fetch::brought(bytes)))
            }
        };
        let parts = stream::iter(0..self.parts).then(part).boxed();
        Reading { ahead: [AHEAD; 2], numbers: None, ..Reading::new(None, parts, FromServerReader, &with) }
    }
}

struct FromServerReader;

impl Reader for FromServerReader {
    fn run(&self, part: Part, _: Thread, to: &mut dyn PassOn) -> Result<()> {
        let Numbers(numbers, _) = part.own.downcast_ref().expect("it's from here");
        to.start_morsel(part.number);
        for (i, some) in numbers.chunks(BATCH).enumerate() {
            let rows = i * BATCH..i * BATCH + some.len();
            unsafe { to.batch(&mut OneColumn(some, rows.start), rows)? };
        }
        to.end_morsel();
        Ok(())
    }
}

struct OneColumn<'a>(&'a [i64], usize);

impl ReadBatch for OneColumn<'_> {
    fn read(&mut self, _: usize, rows: Option<&[u32]>) -> Result<Option<Values>> {
        Ok(rows.is_none().then_some(Values::Rows(ColumnBatch { values: self.0.as_ptr().cast(), valid: null() })))
    }

    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>) {
        match rows {
            None => places.extend((0..self.0.len()).map(|row| (self.1 + row) as i64)),
            Some(rows) => places.extend(rows.iter().map(|row| (self.1 + *row as usize) as i64)),
        }
    }
}

/// The rows of a query over such a table, or its error. Also checks that there are never too many parts at the same time, and that none is left afterwards.
fn from_server(sql: &str, threads: usize, table: FromServer, cancel: &Cancel) -> std::result::Result<Vec<Vec<Option<String>>>, String> {
    let held = table.held.clone();
    let mut engine = with_lines(Options { threads, ..Options::default() });
    engine.add_from("t", Arc::new(table));
    let result = engine.query_with(sql, cancel).map(|result| result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect());
    let [left, most] = [0, 1].map(|number| held[number].load(Relaxed));
    // One more can be there that waits for room.
    assert!(most <= AHEAD + 8 * NUMBERS, "{sql}: {most} bytes were there at the same time");
    assert_eq!(left, 0, "{sql}: all parts are gone after the query");
    result.map_err(|error| error.to_string())
}

#[test]
fn parts_that_bring_their_data_along() {
    const PARTS: usize = 500;
    let count = (PARTS * NUMBERS) as i64;
    let one = |number: i64| Ok(vec![vec![Some(number.to_string())]]);
    for threads in [1, 4] {
        let run = |sql: &str, fails: Option<usize>| from_server(sql, threads, FromServer { parts: PARTS, fails, ..FromServer::default() }, &Cancel::new());
        assert_eq!(run("SELECT sum(a) FROM t", None), one(count * (count - 1) / 2));
        assert_eq!(run("SELECT count(*) FROM t WHERE a % 10 = 3", None), one((count + 6) / 10));
        assert_eq!(run("SELECT count(DISTINCT a) FROM (SELECT a FROM t LIMIT 10000)", None), one(10000));
        assert_eq!(run("SELECT max(x.a) FROM t AS x JOIN t AS y ON x.a = 2 * y.a", None), one(count - 2));
        assert_eq!(run("SELECT a FROM t ORDER BY a DESC LIMIT 1", None), one(count - 1));
        assert_eq!(run("SELECT count(DISTINCT n) FROM (SELECT row_number() OVER (ORDER BY a) AS n FROM t WHERE a < 9000)", None), one(9000));
        for fails in [0, 300, PARTS - 1] {
            assert_eq!(run("SELECT sum(a) FROM t", Some(fails)), Err("the server is gone".into()));
        }
        // The first rows are there before anything fails.
        assert_eq!(run("SELECT count(*) FROM (SELECT a FROM t LIMIT 5)", Some(400)), one(5));
        // That's a column of files.
        assert!(run("SELECT filename FROM t", None).is_err());
    }
}

/// Two columns, `a` with the numbers of the rows, and `b` with the same numbers in another order. It counts how many of them were read in all rows of the same batch, and remembers the most.
struct TwoColumns {
    parts: usize,
    whole: Arc<AtomicUsize>,
}

impl Table for TwoColumns {
    fn schema(&self) -> Schema {
        Schema::unknown(["a", "b"].map(|name| (name.to_string(), Type::Int64)))
    }

    fn read<'s>(self: Arc<Self>, _: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let parts = stream::iter(0..self.parts).map(|number| Ok((Part::new(number, 0, ()), Fetch::brought(0)))).boxed();
        Reading { numbers: None, ..Reading::new(None, parts, TwoColumnsReader(self), &with) }
    }
}

struct TwoColumnsReader(Arc<TwoColumns>);

impl Reader for TwoColumnsReader {
    fn run(&self, part: Part, thread: Thread, to: &mut dyn PassOn) -> Result<()> {
        let rows = (part.number * BATCH) as i64..((part.number + 1) * BATCH) as i64;
        // With a prime number, each of them comes once.
        let value = |column: usize, row: i64| if column == 0 { row } else { row * 7919 % (self.0.parts * BATCH) as i64 };
        let columns = thread.columns.iter().map(|wanted| rows.clone().map(|row| value(wanted.number, row)).collect()).collect();
        let mut batch = TwoColumnsBatch { columns, picked: vec![], whole: 0 };
        to.start_morsel(part.number);
        unsafe { to.batch(&mut batch, 0..BATCH)? };
        to.end_morsel();
        self.0.whole.fetch_max(batch.whole, Relaxed);
        Ok(())
    }
}

struct TwoColumnsBatch {
    /// Those that the query needs.
    columns: Vec<Vec<i64>>,
    picked: Vec<Vec<i64>>,
    /// How many were read in all rows.
    whole: usize,
}

impl ReadBatch for TwoColumnsBatch {
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<Values>> {
        self.whole += rows.is_none() as usize;
        let rows: Vec<u32> = rows.map_or((0..BATCH as u32).collect(), |rows| rows.to_vec());
        self.picked.push(rows.iter().map(|row| self.columns[column][*row as usize]).chain([0; ROWS_PER_STEP]).collect());
        Ok(Some(Values::Rows(ColumnBatch { values: self.picked[self.picked.len() - 1].as_ptr().cast(), valid: null() })))
    }

    fn places(&mut self, _: Option<&[u32]>, _: &mut Vec<i64>) {
        unreachable!("no query here needs them")
    }
}

/// Only the column of the first filter is read in all rows, and others in those that are left. That also goes for one that another filter needs, and then something after that, such as the key of an
/// `ORDER BY` with a `LIMIT`, or of a join.
#[test]
fn columns_are_read_in_the_rows_that_are_left() {
    let queries = [
        "SELECT sum(b) FROM t WHERE a::VARCHAR LIKE '%77'",
        "SELECT b FROM t WHERE a::VARCHAR LIKE '%77' ORDER BY b LIMIT 10",
        "SELECT a, b FROM t WHERE a::VARCHAR LIKE '%77' ORDER BY b DESC LIMIT 10",
        "SELECT sum(t.b + few.k) FROM t JOIN few ON t.b = few.k WHERE t.a::VARCHAR LIKE '%77'",
        "SELECT sum(b), count(*) FROM t WHERE a::VARCHAR LIKE '%7' AND b::VARCHAR LIKE '%3'",
    ];
    for sql in queries {
        let run = |filtering: Filtering| {
            let whole = Arc::<AtomicUsize>::default();
            let mut engine = with_lines(Options { threads: 1, filtering, ..Options::default() });
            engine.add_from("t", Arc::new(TwoColumns { parts: 100, whole: whole.clone() }));
            engine.add("few", MemoryTable::new(vec![("k".into(), MemoryColumn::typed(Type::Int64, &(0..1000).map(|i| i * 101).collect::<Vec<_>>()))]));
            (rows_of(&engine, sql), whole.load(Relaxed))
        };
        let (expected, _) = run(Filtering::Together);
        for filtering in [Filtering::First, Filtering::AnyOrder] {
            assert_eq!(run(filtering), (expected.clone(), 1), "{sql}");
        }
    }
}

/// One that wants to know so many keys of a join, and writes down how many it got.
struct Curious {
    of: Arc<FromServer>,
    most: usize,
    got: Arc<Mutex<Vec<Option<usize>>>>,
}

impl Table for Curious {
    fn schema(&self) -> Schema {
        self.of.schema()
    }

    fn read<'s>(self: Arc<Self>, needed: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        self.got.lock().unwrap().push(with.wanted.hints.key_conditions.first().map(|condition| condition.numbers.len()));
        self.of.clone().read(needed, with)
    }

    fn most_keys(&self) -> usize {
        self.most
    }
}

#[test]
fn as_many_keys_as_a_table_wants() {
    const USUAL: usize = extension::FEW_KEYS;
    for (most, keys, expected) in [(USUAL, USUAL, Some(USUAL)), (USUAL, USUAL + 1, None), (50_000, USUAL + 1, Some(USUAL + 1)), (50_000, 50_000, Some(50_000)), (50_000, 50_001, None), (5, 10, None)] {
        let mut engine = with_lines(Options { threads: 2, ..Options::default() });
        let got = Arc::<Mutex<Vec<Option<usize>>>>::default();
        engine.add_from("t", Arc::new(Curious { of: Arc::new(FromServer { parts: 50, ..FromServer::default() }), most, got: got.clone() }));
        let sql = format!("SELECT count(*), count(DISTINCT t.a) FROM t JOIN (SELECT 2 * i AS k FROM generate_series(1, {keys}) AS s(i)) AS u ON t.a = u.k");
        let result = engine.query(&sql).unwrap();
        let row: Vec<String> = result.rows.iter().next().unwrap().map(|value| value.unwrap().to_string()).collect();
        assert_eq!(row, [keys.to_string(), keys.to_string()]);
        assert_eq!(*got.lock().unwrap(), [expected], "{keys} keys, and it wants {most}");
    }
}

/// A `LIMIT` doesn't wait for parts that nobody needs, and neither does somebody who cancels the query, or an error.
#[test]
fn slow_parts() {
    let slow = |parts: usize, millis: u64, fails: Option<usize>| FromServer { parts, takes: Duration::from_millis(millis), fails, ..FromServer::default() };
    for threads in [1, 4] {
        let sum = (20 * NUMBERS * (20 * NUMBERS - 1) / 2).to_string();
        assert_eq!(from_server("SELECT sum(a) FROM t", threads, slow(20, 5, None), &Cancel::new()), Ok(vec![vec![Some(sum)]]));
        let started = Instant::now();
        // All of them would take over a minute.
        assert_eq!(from_server("SELECT count(*) FROM (SELECT a FROM t LIMIT 5)", threads, slow(1000, 100, None), &Cancel::new()), Ok(vec![vec![Some("5".into())]]));
        assert_eq!(from_server("SELECT sum(a) FROM t", threads, slow(1000, 100, Some(2)), &Cancel::new()), Err("the server is gone".into()));
        let cancel = Cancel::new();
        let cancelled = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(250));
                cancel.cancel();
            });
            from_server("SELECT sum(a) FROM t", threads, slow(1000, 100, None), &cancel)
        });
        assert_eq!(cancelled, Err("the query was cancelled".into()));
        assert!(started.elapsed() < Duration::from_secs(30), "it has waited for all of them");
    }
}
