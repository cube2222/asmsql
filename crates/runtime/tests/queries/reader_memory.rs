//! What reading files takes counts towards the memory limit of a query.

use crate::{
    common::*,
    handmade::{Chunk, Page, ZSTD, chunk, data_page, delta, dictionary, file, levels, list_page, numbers, repeated, texts, zstd},
    parquet_writer::{BYTE_ARRAY, DELTA_BYTE_ARRAY, INT64, PLAIN, RLE_DICTIONARY},
};
use extension::Share;
use runtime::{Error, Options, QueryResult};

/// How many threads could read, each time that these weren't all.
fn threads_of(result: &QueryResult) -> Vec<Share> {
    details(result).filter_map(|detail| if let Detail::FewerThreads { threads, .. } = detail { Some(*threads) } else { None }).collect()
}

/// The same page, but with this many zeros in it. In zstd, 128 KB of them take 4 bytes.
fn with_zeros(page: Page, len: usize) -> Page {
    const MOST: usize = 128 << 10;
    let blocks: Vec<_> = (0..len.div_ceil(MOST)).map(|block| (1, MOST.min(len - block * MOST), vec![0])).collect();
    page.compressed(zstd(&blocks)).claiming(len as i64)
}

/// The same page in zstd, without compressing anything.
fn stored(page: Page) -> Page {
    let data = zstd(&[(0, page.data.len(), page.data.clone())]);
    page.compressed(data)
}

/// A single row with a list of this many values, which are all the same one of the dictionary.
fn list_of(physical: i64, value: Vec<u8>, count: usize) -> (Chunk, usize) {
    let repetition = [levels(0, 1), levels(1, count as u64 - 1)].concat();
    let page = list_page(count as i64, RLE_DICTIONARY, [repetition, levels(3, count as u64)], repeated(0, count as u64, 1));
    (Chunk { in_lists: true, ..chunk(physical, vec![dictionary(1, value), page]) }, 1)
}

/// Each of these files has less than 100 KB, and needs more than 64 MB in another place.
#[test]
fn small_files_that_need_much() {
    const LIMIT: usize = 64 << 20;
    let in_zstd = |physical: i64, page: Page| Chunk { codec: ZSTD, ..chunk(physical, vec![page]) };
    let (many, longest) = (10_000_000, 50_000);
    let shared: Vec<i64> = (0..2000).map(|row| if row == 0 { 0 } else { longest }).collect();
    let rest: Vec<i64> = shared.iter().map(|shared| longest - shared).collect();
    let cases: [(&str, (Chunk, usize), &str); 5] = [
        ("a page", (in_zstd(INT64, with_zeros(data_page(many, PLAIN, vec![]), many as usize * 8)), many as usize), "SELECT count(*) FROM t WHERE a = 0"),
        ("a dictionary with empty texts", {
            // They take 4 bytes each in the file, and 16 in memory.
            let pages = vec![with_zeros(dictionary(many / 2, vec![]), many as usize * 2), stored(data_page(1000, RLE_DICTIONARY, repeated(0, 1000, 8)))];
            (Chunk { codec: ZSTD, ..chunk(BYTE_ARRAY, pages) }, 1000)
        }, "SELECT count(*) FROM t WHERE a = ''"),
        ("texts that all start like the first one", {
            let data = [delta(&shared), delta(&rest), vec![b'x'; longest as usize]].concat();
            (chunk(BYTE_ARRAY, vec![data_page(2000, DELTA_BYTE_ARRAY, data)]), 2000)
        }, "SELECT count(*) FROM t WHERE length(a) = 50000"),
        ("a list of numbers", list_of(INT64, numbers([5]), many as usize), "SELECT a FROM t"),
        ("a list of empty texts", list_of(BYTE_ARRAY, texts([(0, &b""[..])]), many as usize), "SELECT a FROM t"),
    ];
    let directory = Directory::new("reader-memory");
    let path = directory.0.join("t.parquet");
    for (name, (chunk, rows), sql) in cases {
        let bytes = file(vec![(rows as i64, vec![chunk])]);
        assert!(bytes.len() < 100_000, "{name}: {} bytes", bytes.len());
        std::fs::write(&path, bytes).unwrap();
        let run = |query_memory: usize| {
            let mut engine = make_engine(Options { threads: 2, query_memory, ..Default::default() });
            engine.add("t", engine.open(&[&path]).unwrap());
            engine.query(sql)
        };
        let result = run(LIMIT);
        assert!(matches!(result, Err(Error::QueryMemory(LIMIT))), "{name}: {:?}", result.map(|result| result.rows.len()));
        // Nothing else is wrong with them.
        let result = run(2 << 30).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(result.rows.len(), 1, "{name}");
        if sql.contains("count") {
            assert_eq!(crate::common::rows(&result), [[Some(rows as i128)]], "{name}");
        }
    }
}

/// A query only counts what it needs itself, and not what the one before has left in the engine.
#[test]
fn buffers_of_other_queries() {
    let len = 40 << 20;
    let large = with_zeros(data_page(len / 8, PLAIN, vec![]), len as usize);
    let small = data_page(1000, PLAIN, numbers(0..1000));
    let directory = Directory::new("reader-memory-left");
    let mut engine = make_engine(Options { threads: 1, query_memory: 100 << 20, ..Default::default() });
    for (name, rows, chunk) in [("large", len / 8, Chunk { codec: ZSTD, ..chunk(INT64, vec![large]) }), ("small", 1000, chunk(INT64, vec![small]))] {
        let path = directory.0.join(format!("{name}.parquet"));
        std::fs::write(&path, file(vec![(rows, vec![chunk])])).unwrap();
        engine.add(name, engine.open(&[&path]).unwrap());
    }
    for _ in 0..5 {
        assert_eq!(rows(&engine.query("SELECT count(*) FROM large WHERE a = 0").unwrap()), [[Some(len as i128 / 8)]]);
        // The page takes 80 MB, together with the memory for decompressing it. So there wouldn't be room for these groups and what's left of it.
        let sql = "SELECT count(*) FROM (SELECT a, b, count(*) FROM small, (SELECT a AS b FROM small) AS other GROUP BY a, b) AS q";
        assert_eq!(rows(&engine.query(sql).unwrap()), [[Some(1_000_000)]]);
    }
}

/// With all 105 columns of ClickBench, four threads need more than this limit.
#[test]
fn many_columns_with_a_small_limit() {
    let file = |number: usize| format!("{}/../../local/data/hits/hits_{}.parquet", env!("CARGO_MANIFEST_DIR"), number * 10);
    let files: Vec<String> = (0..4).map(file).collect();
    let run = |megabytes: usize, columns: Option<&str>| {
        let mut engine = make_engine(Options { threads: 4, query_memory: megabytes << 20, record: true, ..Default::default() });
        let table = engine.open(&files.iter().map(|file| &file[..]).collect::<Vec<_>>()).unwrap();
        let of_all = table.schema().names.iter().map(|name| format!("min(\"{name}\"), count(\"{name}\")")).collect::<Vec<_>>().join(", ");
        engine.add("t", table);
        let result = engine.query(&format!("SELECT {} FROM t", columns.unwrap_or(&of_all))).unwrap();
        (texts_of(&result), threads_of(&result))
    };
    let (expected, threads) = run(4000, None);
    assert_eq!(threads, []);
    let (found, threads) = run(400, None);
    assert!(found == expected);
    assert_eq!(threads, [Share::new(1, 4)]);
    // That's enough for a few columns with all threads.
    let (_, threads) = run(400, Some("max(\"UserID\"), max(\"URL\")"));
    assert_eq!(threads, []);
}

fn texts_of(result: &runtime::QueryResult) -> Vec<String> {
    result.rows.iter().flat_map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>()).collect()
}

/// A line in a JSON or CSV file can be as long as the file. Then it's copied, because it's in several pieces.
#[test]
fn long_lines() {
    const LIMIT: usize = 64 << 20;
    let directory = Directory::new("reader-memory-lines");
    // One of them has something to unescape, so there's another copy.
    let long = "x".repeat(35 << 20);
    let files = [
        ("t.json", format!("{{\"a\": 1, \"s\": \"short\"}}\n{{\"a\": 2, \"s\": \"\\n{long}\"}}\n{{\"a\": 3, \"s\": \"\"}}\n")),
        ("t.csv", format!("a,s\n1,short\n2,\"\"\"{long}\"\n3,\"\"\n")),
        // The names of its columns are the only line that's this long.
        ("names.csv", format!("a,{long}{long},s\n1,2,b\n4,5,c\n")),
    ];
    for (name, content) in files {
        let path = directory.0.join(name);
        std::fs::write(&path, content).unwrap();
        let run = |query_memory: usize| {
            let engine = make_engine(Options { threads: 2, query_memory, ..Default::default() });
            let sql = format!("SELECT sum(a), count(*) FROM '{}' WHERE s <> 'y'", path.display());
            (0..3).map(|_| engine.query(&sql).map(|result| rows(&result))).collect::<Result<Vec<_>, _>>()
        };
        let result = run(LIMIT);
        assert!(matches!(result, Err(Error::QueryMemory(LIMIT))), "{name}: {result:?}");
        let expected = if name == "names.csv" { [Some(5), Some(2)] } else { [Some(3), Some(2)] };
        let expected = if name == "t.json" { [Some(6), Some(3)] } else { expected };
        assert_eq!(run(1 << 30).unwrap(), vec![vec![expected.to_vec()]; 3], "{name}");
    }
}

/// With many fields, fewer threads read if there isn't room for the buffers of all.
#[test]
fn many_fields_with_a_small_limit() {
    let directory = Directory::new("reader-memory-fields");
    let names: Vec<String> = (0..150).map(|number| format!("c{number}")).collect();
    let row = |row: usize| (0..names.len()).map(|column| (row * column % 1000).to_string()).collect::<Vec<_>>().join(",");
    let path = directory.0.join("t.csv");
    std::fs::write(&path, [names.join(",")].into_iter().chain((0..20_000).map(row)).collect::<Vec<_>>().join("\n")).unwrap();
    let sql = format!("SELECT {} FROM", names.iter().map(|name| format!("sum({name})")).collect::<Vec<_>>().join(", "));
    let run = |megabytes: usize, sql: &str| {
        let engine = make_engine(Options { threads: 4, query_memory: megabytes << 20, record: true, ..Default::default() });
        let result = engine.query(&format!("{sql} '{}'", path.display())).unwrap();
        (rows(&result), threads_of(&result).len())
    };
    let (expected, times) = run(1000, &sql);
    assert_eq!(times, 0);
    assert_eq!(run(50, &sql), (expected, 1));
    // That's enough for a few fields with all threads.
    assert_eq!(run(50, "SELECT sum(c3), sum(c8) FROM").1, 0);
}
