//! What JSON and CSV files have in common: the same tables in both formats, compared with DuckDB, and split into pieces of
//! any size. `json.rs` and `csv.rs` write the files, and have the tests that are only about one of the two.

use crate::{common::*, csv, json};
use runtime::{BoxFuture, End, Engine, Error, Filtering, LineFormat, LineOptions, LineTable, Options, Storage, Type, Zone};
use std::{
    io,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

/// A file in memory. What comes after a range is whatever was in the buffer before.
struct File {
    name: String,
    bytes: Vec<u8>,
    /// Whether reads take a while, and finish out of order.
    is_slow: bool,
    /// How many bytes were read so far.
    read: Arc<AtomicUsize>,
}

impl Storage for File {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn is_remote(&self) -> bool {
        self.is_slow
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let size = self.bytes.len();
        let end = End { size: size as u64, bytes: self.bytes[size.saturating_sub(len)..].to_vec().into() };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let delay = ranges.first().filter(|_| self.is_slow).map_or(0, |(range, _)| Random(range.start).below(3000));
        for (range, buffer) in &mut ranges {
            self.read.fetch_add((range.end - range.start) as usize, Relaxed);
            let bytes = &self.bytes[range.start as usize..range.end as usize];
            buffer[..bytes.len()].copy_from_slice(bytes);
            // A closing quote or bracket for a value that doesn't have one, or more digits.
            let after = buffer[bytes.len()..].iter_mut().enumerate();
            after.for_each(|(i, byte)| *byte = b"\"0,}1\n"[(i / 3 + range.end as usize) % 6]);
        }
        Box::pin(async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_micros(delay as u64)).await;
            }
            Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect())
        })
    }
}

/// The tests don't need all of it.
#[allow(dead_code)]
#[path = "../../src/compress"]
mod compress {
    mod bits;
    pub mod deflate;
    mod fse;
    mod lengths;
    mod literals;
    pub mod zstd;
}

/// The same file with gzip or zstd, in one or several streams or frames.
pub fn compressed(file: &[u8], is_gzip: bool, streams: usize) -> Vec<u8> {
    use compress::{deflate::{self, Checksum}, zstd};
    let mut all = vec![];
    for part in file.chunks(file.len().div_ceil(streams).max(1)).chain(file.is_empty().then_some(file)) {
        if !is_gzip {
            zstd::compress(part, &mut all);
            continue;
        }
        all.extend(deflate::START);
        deflate::compress(part, &mut all);
        let Checksum { value, size } = Checksum::of(part);
        all.extend(deflate::end(value, size));
    }
    all
}

/// Compresses some of the files, so that all tests are also about these. It's always the same ones, unless `COMPRESSED` says `none`, `gzip`, `zstd` or `frames` for all of them.
fn sometimes_compressed(files: &[impl AsRef<[u8]>]) -> Vec<Vec<u8>> {
    let mut random = Random(files.iter().map(|file| file.as_ref().iter().fold(7u64, |all, byte| all.wrapping_mul(31).wrapping_add(*byte as u64))).fold(0, u64::wrapping_add));
    let how = std::env::var("COMPRESSED").unwrap_or_else(|_| random.pick(&["none", "none", "none", "gzip", "zstd", "frames"]).to_string());
    let of = |file: &[u8]| match &how[..] {
        "gzip" => compressed(file, true, 1 + file.len() % 3),
        "zstd" => compressed(file, false, 1),
        "frames" => compressed(file, false, 1 + file.len() / 1000),
        _ => file.to_vec(),
    };
    files.iter().map(|file| of(file.as_ref())).collect()
}

/// An engine that uses pieces of this size.
pub fn engine_with(piece: usize, filtering: Filtering) -> Engine {
    Engine::new(Options { threads: 3, filtering, lines: LineOptions { sample: usize::MAX, piece, remote_piece: piece }, ..options() })
}

pub fn open(engine: &Engine, format: LineFormat, files: &[impl AsRef<[u8]>], is_slow: bool) -> runtime::Result<LineTable> {
    open_as_they_are(engine, format, sometimes_compressed(files), is_slow)
}

/// The same without compressing any of them, for tests that depend on how many rows are expected.
pub fn open_as_they_are(engine: &Engine, format: LineFormat, files: Vec<Vec<u8>>, is_slow: bool) -> runtime::Result<LineTable> {
    let file = |(i, bytes): (usize, _)| -> Arc<dyn Storage> { Arc::new(File { name: format!("file {i:03}"), bytes, is_slow, read: Arc::default() }) };
    engine.open_lines(format, files.into_iter().enumerate().map(file).collect())
}

/// Runs a query over a table `t` with a single file.
pub fn query(piece: usize, format: LineFormat, file: impl AsRef<[u8]>, sql: &str) -> runtime::Result<Vec<Row>> {
    let mut engine = engine_with(piece, Filtering::Adaptive);
    let table = open(&engine, format, &[file], false)?;
    engine.add("t", table);
    engine.query(sql).map(|result| cells(&result))
}

/// The values as text, or `None` for null.
pub fn texts(rows: Vec<Row>) -> Vec<Vec<Option<String>>> {
    let text = |cell: Cell| if let Cell::Number(number) = cell { number.to_string() } else { let Cell::Text(text) = cell else { unreachable!() }; text };
    rows.into_iter().map(|row| row.into_iter().map(|cell| cell.map(text)).collect()).collect()
}

/// Rows with integers. Unlike `rows`, this doesn't sort them.
fn in_order(result: &runtime::QueryResult) -> Vec<Vec<Option<i128>>> {
    let number = |cell: Option<Cell>| cell.map(|cell| cell.number() as i128);
    cells(result).into_iter().map(|row| row.into_iter().map(number).collect()).collect()
}

/// The message of the error that a query has to fail with, because of what's in the file.
pub fn error_of<T: std::fmt::Debug>(result: runtime::Result<T>) -> String {
    match result {
        Err(Error::File(message)) => message,
        other => panic!("this should be an error about the file: {other:?}"),
    }
}

/// Columns of all types that these files can have. Their types have to be clear, so each one has at least one value.
fn some_columns(rows: usize, seed: u64) -> Vec<TestColumn> {
    let mut columns = columns(rows, seed);
    let mut random = Random(seed + 1);
    columns.retain(|column| column.ty != Type::Float32);
    let column = |name: &str, ty: Type, value: &mut dyn FnMut() -> i64| {
        let values = (0..rows).map(|row| (row % 7 != 3).then(&mut *value)).collect();
        TestColumn::new(name, ty, values, true)
    };
    let (first, last) = limits(Type::Date);
    columns.push(column("dates", Type::Date, &mut || first + random.below((last - first) as usize) as i64));
    columns.push(column("recent_dates", Type::Date, &mut || random.below(20_000) as i64));
    let (first, last) = limits(Type::Timestamp);
    columns.push(column("times", Type::Timestamp, &mut || first + random.below((last - first) as usize) as i64));
    columns.push(column("whole_seconds", Type::Timestamp, &mut || 1_700_000_000_000_000 + random.below(100) as i64 * 1_000_000));
    let (first, last) = limits(Type::TimestampNs);
    columns.push(column("nanoseconds", Type::TimestampNs, &mut || (first as i128 + (random.next() as i128 % (last as i128 - first as i128))) as i64));
    columns.push(column("moments", Type::TimestampTz(Zone::utc()), &mut || 1_700_000_000_000_000 + (random.next() >> 20) as i64));
    columns.push(column("exact_moments", Type::TimestampTzNs(Zone::utc()), &mut || 1_700_000_000_000_000_001 + random.below(1000) as i64 * 1_000_000));
    columns.push(column("times_of_day", Type::Time, &mut || random.below(compiler::DAY as usize) as i64));
    // As many digits as it takes, so usually 16 or 17.
    columns.push(column("long_floats", Type::Float64, &mut || ((random.next() >> 11) as f64 / (1u64 << 53) as f64 * 1000.0).to_bits() as i64));
    columns.push(column("prices", Type::Float64, &mut || (random.below(1_000_000) as f64 / 100.0).to_bits() as i64));
    // Empty strings are null in CSV. Some of the others have several lines.
    for column in columns.iter_mut().filter(|column| column.ty == Type::Text) {
        column.texts.iter_mut().filter(|text| text.len() % 3 == 1).for_each(|text| *text = text.replace([' ', 'x'], "\n"));
        for value in &mut column.values {
            *value = value.filter(|number| !column.texts[*number as usize].is_empty());
        }
        column.nullable = true;
    }
    columns.retain(|column| column.values.iter().any(|value| value.is_some()));
    columns
}

fn compare(rows: usize, per_column: usize, pieces: &[usize]) {
    let random = &mut Random(rows as u64);
    let mut columns = some_columns(rows, rows as u64);
    let mut queries = [queries(&columns, "t", per_column, 1), grouping_queries(&columns, "t", 1, 2)].concat();
    columns.push(TestColumn::new("booleans", Type::Boolean, (0..rows).map(|row| (row % 7 != 3).then(|| random.below(2) as i64)).collect(), true));
    // Several things that need the same text, before and after filtering.
    for column in columns.iter().filter(|column| column.ty == Type::Text) {
        let (x, text) = (&column.name, random.pick(&column.texts).replace('\'', "''"));
        let start: String = text.chars().take(2).filter(|char| !['%', '_', '\\'].contains(char)).collect();
        queries.extend([
            format!("SELECT {x}, length({x}), small32_never FROM t WHERE {x} LIKE '%{start}%' AND length({x}) > 2 AND small32_never < 50"),
            format!("SELECT max({x}), min(length({x})), count(small32_never), sum(prices) FROM t WHERE {x} <> '{text}' AND ({x} LIKE '%a%' OR small32_never > 0)"),
            format!("SELECT length({x}) AS n, {x} < '{text}' AS b, count(*), max({x}) FROM t WHERE small32_never > -50 AND {x} IS NOT NULL GROUP BY n, b"),
            // New strings, functions of these, and few rows that are left.
            format!("SELECT regexp_replace({x}, '[abc]+', '<\\0>', 'g') AS r, count(*) FROM t WHERE length({x}) > 20 GROUP BY r"),
            format!("SELECT substring({x}, 2, 15), length(regexp_replace({x}, '(a|b)', '\\1\\1', 'g')), {x} FROM t WHERE {x} LIKE '%{start}%' AND substring({x}, 1, 1) <> 'a'"),
            format!("SELECT CASE WHEN small32_never > 0 THEN {x} ELSE substring({x}, 3, 40) END AS c, regexp_matches({x}, 'x.*b') FROM t WHERE length(regexp_replace({x}, 'b', 'ccc', 'g')) > 30"),
            format!("SELECT upper({x}), lower({x} || small32_never), {x} || '-' || {x} FROM t WHERE upper({x}) LIKE '%B%'"),
            format!("SELECT max(regexp_replace({x}, '[^a-c]', '', 'g')), min(substring({x}, 4)), count(*) FROM t WHERE small32_never = 7 OR {x} = '{text}'"),
        ]);
        queries.extend([
        ]);
    }
    queries.push("SELECT booleans, count(*) FROM t GROUP BY booleans".into());
    queries.push("SELECT count(*), max(dates) FROM t WHERE NOT booleans".into());
    let directory = Directory::new(&format!("lines-test-{rows}"));
    let setup = create_table(&columns, &directory.0);
    let expected = expected(&setup, &queries);
    // Sorted rows and those with a limit, whose strings are kept after their batch is done.
    let texts: Vec<TestColumn> = columns.extract_if(.., |column| column.ty == Type::Text || column.name.starts_with("small")).collect();
    let sorted = row_queries(&texts, "t", 40 * per_column, 3);
    columns.extend(texts);
    let expected_sorted = expected_in_order(&setup, &sorted);
    let filtering = [Filtering::First, Filtering::Together, Filtering::Adaptive, Filtering::AnyOrder];
    let mut tables = vec![];
    for (i, piece) in pieces.iter().enumerate() {
        let (json, csv) = (json::write(&columns, rows, random), csv::write(&columns, rows, random));
        for (format, files) in [(LineFormat::Json, json), csv] {
            let mut engine = engine_with(*piece, filtering[(i + tables.len()) % 4]);
            let table = open(&engine, format, &files, i % 2 == 0).unwrap();
            let schema = table.schema();
            let found: Vec<_> = schema.names.into_iter().zip(&schema.facts.columns).map(|(name, column)| (name, column.ty)).collect();
            for column in &columns {
                // Those without a sign are only another type if they need it. What's stored for them is 2^63 smaller.
                let is_small = column.ty == Type::UInt64 && column.values.iter().flatten().all(|number| *number < 0);
                let ty = if column.ty == Type::Int32 || is_small { Type::Int64 } else { column.ty };
                assert!(found.contains(&(column.name.clone(), ty)), "{} should be {ty} in {format:?}: {found:?}", column.name);
            }
            assert!(schema.facts.most_rows >= rows);
            engine.add("t", table);
            tables.push((format!("{format:?} in pieces of {piece} bytes, {} files", files.len()), engine));
        }
    }
    // Several at once, as each table gets all of them. If there's a piece for every few bytes, a query takes over a thousand times as long. What's difficult about that is where the values are
    // cut, and not what happens with them, so some of the queries are enough.
    std::thread::scope(|scope| {
        for (number, (name, engine)) in tables.iter().enumerate() {
            let (queries, expected, sorted, expected_sorted) = (&queries, &expected, &sorted, &expected_sorted);
            let step = if pieces[number / 2] < 10 && rows > 1 { 10 } else { 1 };
            scope.spawn(move || {
                for (query, expected) in queries.iter().zip(expected).skip(number % step).step_by(step) {
                    check(&format!("{query} -- {name}"), engine.query(query), expected);
                }
                for (query, expected) in sorted.iter().zip(expected_sorted).skip(number % step).step_by(step) {
                    check_rows(name, query, engine.query(&query.sql), expected);
                }
            });
        }
    });
    println!("{} queries over {} tables with {rows} rows", queries.len() + sorted.len(), tables.len());
}

#[test]
fn few_rows() {
    compare(1, 1, &[1, 1 << 20]);
    compare(9, 1, &[1, 3, 100, 1 << 20]);
}

#[test]
fn small_pieces() {
    compare(200, 1, &[13, 64, 1000, 5000]);
}

#[test]
fn many_rows() {
    compare(6000, 2, &[30_000, 1 << 20]);
}

/// Whatever is in a file, all sizes of pieces give the same result, or fail.
#[test]
fn any_bytes_in_any_pieces() {
    const JSON: [&str; 29] = [
        "{", "}", "\"a\"", "\"b\"", ":", ",", "\n", "{\"a\":1}\n", "{\"a\":", "\"b\": \"x\\\"", "\\", "\"", "[", "]", " ", "1", "-2.5", "null", "true", "\"\\u00e9\"", "\\ud83d", "\r\n",
        "[\n", "{\"a\": 1},\n", "{\n\"a\": 4\n}\n", "{\"b\": \"y\", \"a\": 2}\n", "{\"b\": {\"a\": [1, \"}\"]}, \"a\": 3}\n", "\u{feff}", "é",
    ];
    const CSV: [&str; 18] = ["a", "b", ",", ",", "\n", "\n", "\"", "\"\"", "\"x\"", "\"x\ny\"", "\r\n", "1", "2.5", "a,b\n", "1,\"q \"\"r\"\"\"\n", ",\n", "\u{feff}", "2020-01-01"];
    let csv = LineFormat::Csv { delimiter: Some(b',') };
    let random = &mut Random(3);
    let mut engines = [1 << 20, 1, 2, 3, 7, 10, 25].map(|piece| (piece, engine_with(piece, [Filtering::First, Filtering::Together][piece % 2])));
    let mut valid = [0; 2];
    for round in 0..300 {
        let (format, words) = if round % 2 == 0 { (LineFormat::Json, &JSON[..]) } else { (csv, &CSV[..]) };
        // Mostly whole lines, so that not all files are invalid.
        let mut file = if round % 2 == 0 { "{\"a\":1}\n" } else { "a,b\n" }.repeat(random.below(3));
        for _ in 0..random.below(12) {
            let is_line = random.below(4) > 0;
            let lines: Vec<&&str> = words.iter().filter(|word| !is_line || word.ends_with('\n')).collect();
            file += random.pick(&lines);
        }
        let run = |piece: usize, engine: &mut Engine, sql: &str| {
            engine.add("t", open(engine, format, &[&file], piece.is_multiple_of(5))?);
            engine.query(sql).map(|result| cells(&result))
        };
        // With a limit, an error in a later line doesn't matter.
        for sql in ["SELECT * FROM t", "SELECT count(*) FROM t", "SELECT b FROM t WHERE a IS NOT NULL", "SELECT a FROM t LIMIT 3"] {
            let [(piece, engine), others @ ..] = &mut engines;
            let whole = run(*piece, engine, sql);
            valid[round % 2] += whole.is_ok() as usize;
            for (piece, engine) in others {
                match (&whole, run(*piece, engine, sql)) {
                    (Ok(whole), Ok(rows)) => assert_eq!(*whole, rows, "{sql} in pieces of {piece} bytes: {file:?}"),
                    (Err(Error::File(_)), Err(Error::File(_))) | (Err(Error::Compiler(_)), Err(Error::Compiler(_))) => {}
                    (whole, rows) => panic!("{sql} is {rows:?} in pieces of {piece} bytes, instead of {whole:?}: {file:?}"),
                }
            }
        }
    }
    println!("{valid:?} results");
    assert!(valid.iter().all(|valid| *valid > 60));
}

/// They are checked as soon as a row has its only match in each of the tables. The results of some functions have fewer bits than their type. And for files, it has to
/// be known that filters need these fields.
#[test]
fn conditions_about_texts_of_several_tables() {
    let mut random = Random(12);
    let rows = 400;
    let texts: Vec<String> = (0..60).map(|i| (0..1 + random.below([3, 12, 30][i % 3])).map(|_| *random.pick(&["a", "b", "B", "x", "é", " ", "10"])).collect()).collect();
    let mut table_of = |name: &str| {
        let int = |name: String, below: usize, random: &mut Random| TestColumn::new(name, Type::Int64, (0..rows).map(|_| Some(random.below(below) as i64)).collect(), true);
        let text = |name: String, random: &mut Random| {
            let values = (0..rows).map(|_| (random.below(8) > 0).then(|| random.below(texts.len()) as i64)).collect();
            TestColumn { texts: texts.clone(), ..TestColumn::new(name, Type::Text, values, true) }
        };
        // Each number once.
        let id = TestColumn::new(format!("{name}i"), Type::Int64, (0..rows as i64).map(|row| Some(row * 7 % rows as i64)).collect(), true);
        let columns = vec![id, int(format!("{name}k"), rows, &mut random), int(format!("{name}n"), 20, &mut random), text(format!("{name}s"), &mut random), text(format!("{name}r"), &mut random)];
        (name.to_string(), columns)
    };
    let tables = ["t", "u", "v"].map(&mut table_of);
    let conditions = [
        "length(ts) < length(us)", "length(ts) = length(us)", "length(ts) + tn > length(us)", "length(ts || us) > 25", "upper(ts) = upper(us)", "ts < us", "substring(ts, 1, 2) = substring(us, 2, 2)",
        "ts || us LIKE '%ab%'", "length(ts) < length(us) AND length(tr) >= length(ur)", "length(ts) > length(us) OR tr = us", "length(upper(ts)) <> length(replace(us, 'a', 'bb'))",
    ];
    let mut queries = vec![];
    for condition in conditions {
        queries.push(format!("SELECT count(*), sum(tn), sum(un) FROM t JOIN u ON tk = ui WHERE {condition}"));
        queries.push(format!("SELECT tk, count(*), max(ur) FROM t JOIN u ON tk = ui AND {condition} WHERE tn < 15 GROUP BY tk"));
        queries.push(format!("SELECT count(*), min(tr), sum(vn) FROM t JOIN u ON tk = ui JOIN v ON uk = vi WHERE {condition} AND length(ts) <= length(vs)"));
        // Several matches.
        queries.push(format!("SELECT count(*), min(tr), sum(un) FROM t JOIN u ON tn = un WHERE {condition}"));
    }
    let directory = Directory::new("lines-several-tables");
    let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let expected = expected(&setup, &queries);
    for filtering in [Filtering::First, Filtering::Together, Filtering::Adaptive] {
        for kind in ["memory", "JSON", "CSV"] {
            let mut engine = engine_with(2000, filtering);
            for (name, columns) in &tables {
                let (format, files) = match kind {
                    "memory" => {
                        engine.add(name, crate::memory::table(columns));
                        continue;
                    }
                    "JSON" => (LineFormat::Json, json::write(columns, rows, &mut random)),
                    _ => csv::write(columns, rows, &mut random),
                };
                let table = open(&engine, format, &files, false).unwrap();
                engine.add(name, table);
            }
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query} -- {kind}, {filtering:?}"), engine.query(query), expected);
            }
        }
    }
}

/// The same objects as one large array.
fn in_array(lines: &str) -> String {
    format!("[{}]", lines.trim_end().replace('\n', ",\n"))
}

/// Rows come in the order of the file. If a line can't be read, that only matters if it's needed.
#[test]
fn first_rows() {
    let numbers = |from: usize, line: &dyn Fn(usize) -> String| (from..from + 5000).map(line).collect::<String>();
    let json = |from| numbers(from, &|i| format!("{{\"x\": \"{}\", \"i\": {i}}}\n", "x".repeat(i % 50)));
    let csv = |from| format!("x,i\n{}", numbers(from, &|i| format!("\"{}\n\",{i}\n", "x".repeat(i % 50))));
    for (format, files) in [(LineFormat::Json, [json(0), json(5000)]), (LineFormat::Json, [in_array(&json(0)), in_array(&json(5000))]), (LineFormat::Csv { delimiter: Some(b',') }, [csv(0), csv(5000)])] {
        for is_slow in [false, true] {
            let mut engine = Engine::new(Options { threads: 3, lines: LineOptions { sample: 100, ..Default::default() }, ..options() });
            engine.add("t", open(&engine, format, &files, is_slow).unwrap());
            for limit in [1, 10, 1000, 5001, 7000] {
                let rows = in_order(&engine.query(&format!("SELECT i FROM t LIMIT {limit}")).unwrap());
                assert_eq!(rows, (0..limit).map(|i| vec![Some(i)]).collect::<Vec<_>>(), "{format:?}");
            }
            for (sql, expected) in [
                ("SELECT i FROM t", 0..10_000),
                ("SELECT i FROM t WHERE i >= 4990 AND x <> 'a' LIMIT 20", 4990..5010),
                ("SELECT i FROM t WHERE i > 100 LIMIT 3000 OFFSET 3000", 3101..6101),
                ("SELECT i FROM t WHERE i > 9000", 9001..10_000),
            ] {
                assert_eq!(in_order(&engine.query(sql).unwrap()), expected.map(|i| vec![Some(i)]).collect::<Vec<_>>(), "{sql} from {format:?}");
            }
        }
    }
}

/// Files stay in the order of the list, also if their last line has no line break.
#[test]
fn many_files() {
    const FILES: usize = 300;
    let line = |i: usize| format!("{{\"i\": {i}}}");
    let files: Vec<String> = (0..FILES).map(|file| (file * 3..file * 3 + 3).map(line).collect::<Vec<_>>().join("\n") + if file % 3 == 0 { "\n" } else { "" }).collect();
    for piece in [5, 1000] {
        let mut engine = engine_with(piece, Filtering::Adaptive);
        engine.add("t", open(&engine, LineFormat::Json, &files, true).unwrap());
        for _ in 0..10 {
            let expected: Vec<_> = (0..FILES as i128 * 3).map(|i| vec![Some(i)]).collect();
            assert_eq!(in_order(&engine.query("SELECT i FROM t").unwrap()), expected, "in pieces of {piece} bytes");
        }
    }
}

/// Also if lines are longer than a piece, so that some have no line that ends in them.
#[test]
fn a_limit_stops_reading() {
    for (format, is_json, is_array) in [(LineFormat::Json, true, false), (LineFormat::Json, true, true), (LineFormat::Csv { delimiter: Some(b',') }, false, false)] {
        let line = |i: usize| if is_json { format!("{{\"i\": {i}, \"x\": \"{}\"}}\n", "x".repeat(1000)) } else { format!("{i},{}\n", "x".repeat(1000)) };
        let bytes = if is_json { "" } else { "i,x\n" }.to_string() + &(0..20_000).map(line).collect::<String>();
        let bytes = if is_array { in_array(&bytes) } else { bytes }.into_bytes();
        for piece in [300, 100_000] {
            let (size, read) = (bytes.len(), Arc::new(AtomicUsize::new(0)));
            let mut engine = Engine::new(Options { threads: 3, lines: LineOptions { sample: 10, piece, remote_piece: piece }, ..Default::default() });
            let file = File { name: "file".into(), bytes: bytes.clone(), is_slow: false, read: read.clone() };
            engine.add("t", engine.open_lines(format, vec![Arc::new(file)]).unwrap());
            for (sql, first, count) in [("LIMIT 10", 0, 10), ("LIMIT 100 OFFSET 300", 300, 100), ("WHERE i >= 400 LIMIT 5", 400, 5)] {
                read.store(0, Relaxed);
                let result = engine.query(&format!("SELECT i FROM t {sql}")).unwrap();
                assert_eq!(in_order(&result), (first..first + count).map(|i| vec![Some(i)]).collect::<Vec<_>>());
                assert!(read.load(Relaxed) < size / 4, "{sql} reads {} of {size} bytes, in pieces of {piece}", read.load(Relaxed));
            }
        }
    }
}

#[test]
fn errors_after_a_limit() {
    const BAD: usize = 7000;
    let csv = LineFormat::Csv { delimiter: Some(b',') };
    // A value that doesn't fit, and a line where it can't be found.
    for (format, is_array, bad, message) in [
        (LineFormat::Json, false, "{\"n\": 7000, \"i\": \"x\"}", "`\"x\"`"),
        (LineFormat::Json, false, "{\"n\": 7000, \"i\" 5}", "colon"),
        (LineFormat::Json, true, "{\"n\": 7000, \"i\": \"x\"}", "`\"x\"`"),
        (LineFormat::Json, true, "{\"n\": 7000, \"i\" 5}", "colon"),
        (LineFormat::Json, true, "null", "there should be an object here"),
        (csv, false, "7000,x", "`x`"),
        (csv, false, "\"7000,5", "quote"),
    ] {
        let line = |i: usize| match format {
            _ if i == BAD => format!("{bad}\n"),
            LineFormat::Json => format!("{{\"n\": {i}, \"i\": {i}}}\n"),
            _ => format!("{i},{i}\n"),
        };
        let file = if format == csv { "n,i\n" } else { "" }.to_string() + &(0..10_000).map(line).collect::<String>();
        let file = if is_array { in_array(&file) } else { file };
        for (piece, filtering) in [(100, Filtering::First), (5000, Filtering::Together), (1 << 20, Filtering::Adaptive)] {
            let mut engine = Engine::new(Options { threads: 3, filtering, lines: LineOptions { sample: 100, piece, ..Default::default() }, ..options() });
            engine.add("t", open(&engine, format, &[&file], false).unwrap());
            for (sql, first) in [("SELECT i FROM t", 0), ("SELECT i FROM t WHERE n >= 10", 10), ("SELECT i FROM t WHERE i >= 10", 10)] {
                for limit in [1, 2048, BAD - 10, BAD - first] {
                    let rows = in_order(&engine.query(&format!("{sql} LIMIT {limit}")).unwrap());
                    assert_eq!(rows, (first..first + limit).map(|i| vec![Some(i as i128)]).collect::<Vec<_>>(), "{sql} LIMIT {limit} from {format:?}");
                }
                for end in [format!("LIMIT {}", BAD - first + 1), "LIMIT 10000".into(), String::new(), "ORDER BY i LIMIT 5".into()] {
                    let error = error_of(engine.query(&format!("{sql} {end}")));
                    assert!(error.contains(message), "{sql} {end}: {error}");
                }
            }
        }
    }
}

/// If many lines are broken, it's always the first one in the file that's reported, whichever thread is the fastest.
#[test]
fn the_first_error_counts() {
    const FIRST: usize = 4000;
    let csv = LineFormat::Csv { delimiter: Some(b',') };
    for (format, is_array) in [(LineFormat::Json, false), (LineFormat::Json, true), (csv, false)] {
        let line = |i: usize| match format {
            LineFormat::Json if i >= FIRST && i % 3 == 1 => format!("{{\"n\": {i}, \"i\": \"x\"}}\n"),
            LineFormat::Json => format!("{{\"n\": {i}, \"i\": {i}}}\n"),
            _ => format!("{i},{}\n", if i >= FIRST && i % 3 == 1 { "x".into() } else { i.to_string() }),
        };
        let file = if format == csv { "n,i\n" } else { "" }.to_string() + &(0..12_000).map(line).collect::<String>();
        let file = if is_array { in_array(&file) } else { file }.into_bytes();
        // The header is a line as well.
        let expected = format!("line {} ", FIRST + if format == csv { 2 } else { 1 });
        for file in [file.clone(), compressed(&file, true, 1), compressed(&file, false, 1), compressed(&file, false, 50)] {
            for piece in [100, 3000] {
                let mut engine = Engine::new(Options { threads: 8, lines: LineOptions { sample: 100, piece, ..Default::default() }, ..options() });
                engine.add("t", open_as_they_are(&engine, format, vec![file.clone()], false).unwrap());
                for sql in ["SELECT sum(i) FROM t", "SELECT n % 10 AS k, sum(i) FROM t GROUP BY k", "SELECT i FROM t ORDER BY i"].iter().cycle().take(12) {
                    let error = error_of(engine.query(sql));
                    assert!(error.contains(&expected), "{sql} in pieces of {piece} bytes should fail in {expected}: {error}");
                }
            }
        }
    }
}

/// In the first rows, a column has one type. After that, everything else is an error, or null.
#[test]
fn values_that_come_later() {
    let small = LineOptions { sample: 5, ..Default::default() };
    let run = |format, first: &str, later: &str| {
        let line = |value: &str| if format == LineFormat::Json { format!("{{\"i\": 1, \"x\": {value}}}\n") } else { format!("1,{value}\n") };
        let start = if format == LineFormat::Json { "" } else { "i,x\n" };
        let file = [start, &line(first).repeat(10), &line(later), &line(first)].concat();
        let mut engine = Engine::new(Options { threads: 2, lines: small.clone(), ..options() });
        engine.add("t", open(&engine, format, &[file], false).unwrap());
        // Fields that aren't needed don't matter.
        assert_eq!(rows(&engine.query("SELECT count(*), sum(i) FROM t").unwrap()), [[Some(12), Some(12)]]);
        engine.query("SELECT x FROM t").map(|result| texts(cells(&result)).swap_remove(10).swap_remove(0))
    };
    let (json, csv) = (LineFormat::Json, LineFormat::Csv { delimiter: Some(b',') });
    for (format, first, later, expected) in [
        // Rounded to the closest one, and to the even one in the middle.
        (json, "5", "1.7", Some("2")), (json, "5", "2.5", Some("2")), (json, "5", "-3.5", Some("-4")), (json, "5", "1e3", Some("1000")), (json, "5", "null", None),
        (csv, "5", "1.7", Some("2")), (csv, "5", "2.5", Some("2")), (csv, "5", "\"7\"", Some("7")), (csv, "5", " 7", Some("7")), (csv, "5", "", None), (csv, "5", "\"\"", None),
        (json, "1.5", "12", Some("12.0")), (csv, "1.5", "nan", Some("nan")), (json, "1.5", "1.5E2", Some("150.0")), (csv, "1.5", "\"-2.25\"", Some("-2.25")),
        (json, "\"2020-01-31\"", "\"2020-2-1\"", Some("2020-02-01")), (csv, "2020-01-31", "\"2020-02-01\"", Some("2020-02-01")), (csv, "2020-01-31", "10000-02-29", Some("10000-02-29")), (csv, "2020-01-31 10:20", "0044-03-15 (BC) 10:20:30", Some("0044-03-15 (BC) 10:20:30")), (csv, "true", "FALSE", Some("false")),
        (json, "\"2020-01-31 10:20:30\"", "\"2020-02-01\"", Some("2020-02-01 00:00:00")), (json, "\"2020-01-31T10:20:30Z\"", "\"2020-01-31 10:20:30\\u002e25\"", Some("2020-01-31 10:20:30.25+00")),
        (json, "\"10:20:30\"", "\"9:05\"", Some("09:05:00")), (csv, "10:20:30", "23:59:59.1234567", Some("23:59:59.123456")), (csv, "10:20:30", "24:00:00", Some("24:00:00")), (csv, "10:20:30", "\"00:00:00.5\"", Some("00:00:00.5")),
        // Text that looks like something else.
        (csv, "x", "5", Some("5")), (json, "\"x\"", "\"5\"", Some("5")),
        // A mix keeps the values as they are, and so do objects and lists. Everything fits there.
        (json, "[1]", "\"a\\\"b\"", Some("\"a\\\"b\"")), (json, "{\"a\": [ 1 ]}", "true", Some("true")), (json, "null", "\"x\"", Some("\"x\"")), (json, "null", "1.50", Some("1.50")),
    ] {
        assert_eq!(run(format, first, later).unwrap(), expected.map(String::from), "{later} after {first} in {format:?}");
    }
    for (format, first, later) in [
        (json, "5", "\"7\""), (json, "5", "true"), (json, "5", "[1]"), (json, "5", "99999999999999999999"), (json, "1.5", "\"1.5\""), (json, "true", "1"), (json, "true", "\"true\""),
        (json, "\"x\"", "5"), (json, "\"x\"", "{}"), (json, "\"2020-01-31\"", "\"2020-02-30\""), (json, "\"2020-01-31\"", "20200131"), (json, "\"2020-01-31\"", "\"\""),
        (json, "\"2020-01-31 10:20:30\"", "\"2020-01-31 25:20:30\""), (json, "\"2020-01-31 10:20:30\"", "\"x\""), (json, "\"2020-01-31 10:20:30\"", "5"),
        (json, "\"2020-01-31 10:20:30\"", "\"2020-01-31T10:20:30Z\""), (json, "\"2020-01-31 10:20:30\"", "\"2020-01-31 10:20:30+02:00\""), (csv, "2020-01-31 10:20:30", "2020-01-31 10:20:30.5Z"), (csv, "2020-01-31 10:20:30", "2020-01-31 10:20:30-05"),
        (json, "\"10:20:30\"", "\"2020-01-31 10:20:30\""), (json, "\"10:20:30\"", "5"), (csv, "10:20:30", "24:00:01"), (csv, "10:20:30", "10:20:30Z"), (csv, "10:20:30", "10:20:60"), (csv, "10:20:30", "75:10"), (csv, "2020-01-31", "10:20:30"),
        (csv, "5", "x"), (csv, "5", "99999999999999999999"), (csv, "1.5", "1.5.5"), (csv, "true", "1"), (csv, "2020-01-31", "2020-02-30"), (csv, "2020-01-31", "1"),
    ] {
        let message = error_of(run(format, first, later));
        // Only what isn't a string at all is shown as it is in the file.
        let shown = if format == json && first.starts_with('"') { later.trim_matches('"') } else { later };
        assert!(message.contains("column `x` only has") && message.contains(&format!("`{shown}`")) && message.contains("file 000"), "{later} after {first}: {message}");
    }
}

/// Files that aren't there, are empty, or have no rows.
#[test]
fn empty_files() {
    for format in [LineFormat::Json, LineFormat::Csv { delimiter: Some(b',') }] {
        // An empty line can be a row in CSV.
        let files = ["", "\n", "\n\n", "\r\n", "\u{feff}"];
        for file in &files[..if format == LineFormat::Json { 5 } else { 1 }] {
            assert_eq!(texts(query(10, format, file, "SELECT count(*) FROM t").unwrap()), [[Some("0".to_string())]], "{file:?} as {format:?}");
        }
        let engine = engine_with(10, Filtering::Adaptive);
        assert!(matches!(open(&engine, format, &[""; 0], false), Err(Error::NoFiles)));
    }
}

/// How many rows there are is estimated from the sample. If that's wrong, only the way to the result can be another one.
#[test]
fn wrong_estimates() {
    const ROWS: usize = 40_000;
    let random = &mut Random(9);
    let values: Vec<i64> = (0..ROWS).map(|_| random.next() as i64 >> 20).collect();
    // The first lines are either much shorter than the others, or much longer.
    for (first, count, others) in [(0, 15_000, 300), (3000, 500, 0)] {
        let text = |row: usize| "x".repeat(if row < count { first } else { others });
        let json: String = values.iter().enumerate().map(|(row, value)| format!("{{\"v\": {value}, \"row\": {row}, \"s\": \"{}\"}}\n", text(row))).collect();
        let csv: String = values.iter().enumerate().map(|(row, value)| format!("{value},{row},{}\n", text(row))).collect();
        for (format, file) in [(LineFormat::Json, json), (LineFormat::Csv { delimiter: Some(b',') }, format!("v,row,s\n{csv}"))] {
            let engine = |sample: usize| {
                let mut engine = Engine::new(Options { threads: 3, lines: LineOptions { sample, piece: 100_000, ..Default::default() }, ..options() });
                let table = open(&engine, format, &[&file], false).unwrap();
                let facts = table.schema().facts;
                assert!(facts.most_rows >= ROWS && facts.estimated_rows.0 <= facts.most_rows);
                engine.add("t", table);
                (engine, facts.estimated_rows.0)
            };
            let (wrong, estimate) = engine(400);
            // Estimates for compressed files are better, because more of them has to be decompressed at once.
            let is_compressed = sometimes_compressed(&[&file])[0] != file.as_bytes();
            assert!(is_compressed || if first == 0 { estimate > 4 * ROWS } else { estimate < ROWS / 5 }, "{estimate}");
            let (right, estimate) = engine(usize::MAX);
            assert!((ROWS..ROWS + 2).contains(&estimate), "{estimate}");

            let mut sorted = values.clone();
            sorted.sort();
            for limit in [1, 100, 5000, 15_000, ROWS - 1, ROWS + 10] {
                let query = format!("SELECT v FROM t ORDER BY v LIMIT {limit}");
                let expected: Vec<Vec<Option<i128>>> = sorted.iter().take(limit).map(|value| vec![Some(*value as i128)]).collect();
                for engine in [&wrong, &right] {
                    assert_eq!(rows(&engine.query(&query).unwrap()), expected, "{query}");
                    // Any rows, but each of them only once.
                    let mut some = rows(&engine.query(&format!("SELECT row FROM t LIMIT {limit}")).unwrap());
                    some.dedup();
                    assert_eq!(some.len(), limit.min(ROWS), "{limit} rows of {format:?}");
                }
            }
            let sums = "SELECT row % 10 AS k, count(*), sum(v), max(s) FROM t GROUP BY k ORDER BY k LIMIT 7";
            assert_eq!(cells(&wrong.query(sums).unwrap()), cells(&right.query(sums).unwrap()));
        }
    }
}
