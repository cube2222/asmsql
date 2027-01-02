//! CSV and JSON files that are compressed with gzip and zstd, from the usual tools and from ours. What's in the files is up to the tests in `lines.rs`, `csv.rs` and `json.rs`, which compress
//! some of theirs.

use crate::{common::*, conveniences::check_errors_of, lines};
use runtime::Options;
use ::lines::LineOptions;
use std::{fmt::Write, fs, path::Path, process::Command, sync::mpsc::{RecvTimeoutError, channel}, time::Duration};

/// Rows with a number, some text, sometimes with a line break, and a float.
fn rows_of(format: &str, rows: std::ops::Range<usize>) -> String {
    let mut all = if format == "csv" { "id,s,x\n".to_string() } else { String::new() };
    for id in rows {
        let (text, x) = (["a", "some text", "another one, with a comma", "two\nlines"][id * 7 % 4], (id * 7919 % 10_000) as f64 / 100.0);
        if format == "csv" { writeln!(all, "{id},\"{text}\",{x}") } else { writeln!(all, "{{\"id\": {id}, \"s\": \"{}\", \"x\": {x}}}", text.replace('\n', "\\n")) }.unwrap();
    }
    all
}

/// Compresses a file with one of the tools, in several ways.
fn compress(path: &Path, tool: &str) -> String {
    let path = path.display();
    let (ending, command) = match tool {
        "gzip" => ("gz", format!("gzip -kf {path}")),
        // Several streams after each other.
        "gzips" => ("gz", format!("split -n 3 {path} {path}.part && cat {path}.part* > /dev/null && for part in {path}.part*; do gzip -c $part; done > {path}.gz && rm {path}.part*")),
        "zstd" => ("zst", format!("zstd -qf {path}")),
        "zstd -19" => ("zst", format!("zstd -qf -19 --check {path}")),
        "pzstd" => ("zst", format!("pzstd -qf -p 3 {path} -o {path}.zst")),
        _ => unreachable!("missing closing quote"),
    };
    assert!(Command::new("sh").args(["-c", &command]).status().unwrap().success(), "{command}");
    format!("{path}.{ending}")
}

const TOOLS: [&str; 5] = ["gzip", "gzips", "zstd", "zstd -19", "pzstd"];

#[test]
fn files_of_other_tools() {
    let directory = Directory::new("compressed-files");
    for (number, tool) in TOOLS.into_iter().enumerate() {
        for (format, rows) in [("csv", 200_000), ("json", 100_000), ("csv", 3), ("json", 0)] {
            let path = directory.0.join(format!("{number}-{rows}.{format}"));
            fs::write(&path, rows_of(format, 0..rows)).unwrap();
            let compressed = compress(&path, tool);
            let usual = [(1, 1 << 20), (4, 1 << 20), (3, 50_000 + number * 1000), (2, 1 << 30)].map(|(threads, piece)| (threads, piece, None));
            // Otherwise, whether threads share a frame depends on what was faster.
            let shared = [(4, 1 << 20), (8, 60_000), (2, 200_000)].map(|(threads, piece)| (threads, piece, Some(true)));
            for (threads, piece, shares_frames) in usual.into_iter().chain(shared.into_iter().filter(|_| tool.starts_with("zstd"))) {
                let engine = with_lines(Options { threads, ..options() }, LineOptions { piece, shares_frames, ..Default::default() });
                let same = |sql: &str| {
                    let [ours, theirs] = [&compressed, &path.display().to_string()].map(|file| engine.query(&sql.replace("t.file", &format!("'{file}'"))).map(|result| cells(&result)));
                    match (ours, theirs) {
                        (Ok(ours), Ok(theirs)) => assert!(ours == theirs, "{sql} over {compressed}, with {tool}, {threads} threads, pieces of {piece} bytes, and {shares_frames:?}"),
                        (ours, theirs) => assert_eq!(ours.map_err(|error| error.to_string().replace(&compressed, "")), theirs.map_err(|error| error.to_string().replace(&path.display().to_string(), ""))),
                    }
                };
                if rows == 0 {
                    same("SELECT count(*) FROM t.file");
                    continue;
                }
                same("SELECT * FROM t.file");
                same("SELECT count(*), sum(id), min(s), max(x) FROM t.file WHERE x < 50");
                same("SELECT s, count(*), sum(id) FROM t.file GROUP BY s ORDER BY s");
                same("SELECT * FROM t.file LIMIT 5");
                same("SELECT * FROM t.file LIMIT 7 OFFSET 1000");
                same("SELECT id FROM t.file WHERE x > 99 LIMIT 700");
                same("SELECT * FROM t.file ORDER BY x DESC, id LIMIT 10");
                same("SELECT id // (x::INT - 99) FROM t.file");
            }
        }
    }
}

/// Many files are decompressed at the same time, and some of them aren't what their name says.
#[test]
fn many_files() {
    let directory = Directory::new("many-compressed-files");
    let mut bytes = 0;
    for number in 0..150 {
        let rows = rows_of("csv", number * 1000..(number + 1) * 1000 + if number == 100 { 0 } else { number % 3 });
        let compressed = match number % 5 {
            0 => rows.clone().into_bytes(),
            1 => lines::compressed(rows.as_bytes(), true, 1),
            2 => lines::compressed(rows.as_bytes(), true, 4),
            3 => lines::compressed(rows.as_bytes(), false, 1),
            _ => lines::compressed(rows.as_bytes(), false, 3),
        };
        bytes += rows.len();
        fs::write(directory.0.join(format!("{number:03}.csv.gz")), compressed).unwrap();
        fs::write(directory.0.join(format!("{number:03}.csv")), rows).unwrap();
    }
    assert!(bytes > 1_000_000);
    for threads in [1, 4] {
        let engine = make_engine(Options { threads, ..options() });
        for sql in ["SELECT count(*), sum(id), sum(length(s)) FROM t", "SELECT id, s, x FROM t", "SELECT id FROM t LIMIT 1500 OFFSET 20000", "SELECT split_part(split_part(filename, '/', -1), '.', 1) AS f, count(*) FROM t GROUP BY f ORDER BY f"] {
            let run = |pattern: &str| cells(&engine.query(&sql.replace("FROM t", &format!("FROM '{}/{pattern}'", directory.0.display()))).unwrap());
            assert!(run("*.csv.gz") == run("*.csv"), "{sql}");
        }
    }
}

/// What `COPY` writes, and what DuckDB says about it.
#[test]
fn written_and_read_again() {
    let directory = Directory::new("compressed-and-back");
    let engine = engine();
    let folder = directory.0.display();
    let rows = format!("{folder}/rows.csv");
    fs::write(&rows, rows_of("csv", 0..50_000)).unwrap();
    for ending in ["csv.gz", "csv.zst", "json.gz", "ndjson.zst", "tsv.gz"] {
        let format = if ending.starts_with("tsv") { "(FORMAT csv, DELIMITER '\t')" } else { "" };
        engine.query(&format!("COPY (SELECT * FROM '{rows}') TO '{folder}/x.{ending}' {format}")).unwrap();
        let sql = |file: &str| format!("SELECT count(*), sum(id), count(DISTINCT s), max(x) FROM '{file}'");
        let expected = expected("", &[sql(&rows)]).remove(0);
        check(ending, engine.query(&sql(&format!("{folder}/x.{ending}"))), &expected);
    }
    // Two of them at once, with a folder for each value.
    engine.query(&format!("COPY (SELECT *, id % 3 AS part FROM '{rows}') TO '{folder}/parts' (FORMAT json, COMPRESSION zstd, PARTITION_BY (part))")).unwrap();
    let sql = |table: &str| format!("SELECT part, count(*), sum(id) FROM {table} GROUP BY part");
    let same = expected("", &[sql(&format!("(SELECT *, id % 3 AS part FROM '{rows}')"))]).remove(0);
    check("parts", engine.query(&sql(&format!("'{folder}/parts/*/*.json.zst'"))), &same);
}

/// Errors say where they are in what comes out of the file.
#[test]
fn errors() {
    let directory = Directory::new("compressed-errors");
    let folder = directory.0.display().to_string();
    let good = rows_of("csv", 0..100_000);
    let write = |name: &str, bytes: &[u8]| fs::write(directory.0.join(name), bytes).unwrap();
    let bad = format!("{good}100000,\"a\",no number\n{}", &good[7..]);
    for (name, is_gzip, streams) in [("bad.csv.gz", true, 1), ("files.csv.gz", true, 40), ("bad.csv.zst", false, 1), ("frames.csv.zst", false, 40)] {
        write(name, &lines::compressed(bad.as_bytes(), is_gzip, streams));
    }
    // A quarter of the texts have two lines.
    let place = format!("line 125002 (byte {})", bad.find("no number").unwrap());
    let whole = lines::compressed(good.as_bytes(), true, 1);
    write("short.csv.gz", &whole[..whole.len() * 2 / 3]);
    let mut changed = whole.clone();
    let end = changed.len();
    changed[end - 6] ^= 1;
    write("checksum.csv.gz", &changed);
    let whole = lines::compressed(good.as_bytes(), false, 1);
    write("short.csv.zst", &whole[..whole.len() * 2 / 3]);
    write("good.csv", good.as_bytes());
    let checked = compress(&directory.0.join("good.csv"), "zstd -19");
    let mut changed = fs::read(checked).unwrap();
    *changed.last_mut().unwrap() ^= 1;
    write("checksum.csv.zst", &changed);
    write("text.csv.gz", good.as_bytes());
    let small = |threads, shares_frames| with_lines(Options { threads, ..options() }, LineOptions { piece: 30_000, shares_frames, ..Default::default() });
    for engine in [engine(), small(2, None), small(3, Some(true)), small(8, Some(true))] {
        for name in ["bad.csv.gz", "files.csv.gz", "bad.csv.zst", "frames.csv.zst"] {
            check_errors_of(&engine, &[(&format!("SELECT sum(x) FROM '{folder}/{name}'"), &format!("{name}, {place}"))]);
        }
        check_errors_of(&engine, &[
            (&format!("SELECT sum(x) FROM '{folder}/short.csv.gz'"), "short.csv.gz: the compressed file ends too early"),
            (&format!("SELECT sum(x) FROM '{folder}/short.csv.zst'"), "short.csv.zst: the compressed file ends too early"),
            (&format!("SELECT sum(x) FROM '{folder}/checksum.csv.gz'"), "checksum.csv.gz: the checksum of the data in gzip is wrong"),
            (&format!("SELECT sum(x) FROM '{folder}/checksum.csv.zst'"), "checksum.csv.zst: the checksum of the data in zstd is wrong"),
            (&format!("SELECT sum(x) FROM '{folder}/none.csv.gz'"), "there is no file"),
        ]);
        // Only the end is broken.
        for name in ["short.csv.gz", "short.csv.zst", "bad.csv.gz", "bad.csv.zst"] {
            let result = engine.query(&format!("SELECT id FROM '{folder}/{name}' LIMIT 3")).unwrap();
            assert_eq!(result.rows.len(), 3);
        }
        assert_eq!(rows(&engine.query(&format!("SELECT count(*) FROM '{folder}/text.csv.gz'")).unwrap()), [[Some(100_000)]]);
    }
}

/// A few bytes that stand for very many. Nobody has to have all of them at once.
#[test]
fn far_too_many_bytes() {
    let directory = Directory::new("compressed-bombs");
    let path = |name: &str| directory.0.join(name).display().to_string();
    let run = |command: String| assert!(Command::new("sh").args(["-c", &command]).status().unwrap().success(), "{command}");
    // 300 MB of short lines, and of a single one.
    let lines = r#"(echo a; head -c 150000000 /dev/zero | tr '\0' '7' | fold -w 1)"#;
    let line = r#"(echo a; echo 1; head -c 300000000 /dev/zero | tr '\0' '7')"#;
    for (name, tool) in [("gz", "gzip -1"), ("zst", "zstd -q")] {
        run(format!("{lines} | {tool} > {}", path(&format!("lines.csv.{name}"))));
        run(format!("{line} | {tool} > {}", path(&format!("line.csv.{name}"))));
    }
    for name in ["gz", "zst"] {
        for (threads, shares_frames) in [(1, None), (4, None), (4, Some(true))] {
            let engine = with_lines(Options { threads, query_memory: 150 << 20, ..options() }, LineOptions { shares_frames, ..Default::default() });
            let result = engine.query(&format!("SELECT count(*), sum(a) FROM '{}'", path(&format!("lines.csv.{name}")))).unwrap();
            assert_eq!(rows(&result), [[Some(150_000_000), Some(1_050_000_000)]]);
            check_errors_of(&engine, &[(&format!("SELECT count(*), sum(a) FROM '{}'", path(&format!("line.csv.{name}"))), "exceeded the memory limit of 150 MB")]);
        }
    }
}

/// A query can have enough rows in the middle of a piece, while another thread still decompresses the next ones. In CSV, whoever gets these waits for the end of that piece, which never comes.
#[test]
fn a_limit_within_a_piece() {
    // The sample, which has at least 256 KB, says that a byte of the file is about one and a half of the rows. But later, it's more than a hundred. So a piece has many chunks.
    let mut random = Random(6);
    let noise = |random: &mut Random| (0..60).map(|_| char::from(b'a' + random.below(26) as u8)).collect::<String>();
    let mut rows = String::from("id,s\n");
    for id in 0..200_000 {
        writeln!(rows, "{id},{}", if id < 5000 { noise(&mut random) } else { "x".repeat(60) }).unwrap();
    }
    let (sender, done) = channel();
    std::thread::spawn(move || {
        for (is_gzip, step) in [(true, 263), (false, 1009)] {
            let file = lines::compressed(rows.as_bytes(), is_gzip, 1);
            let mut engine = with_lines(Options { threads: 3, ..options() }, LineOptions { sample: 50, piece: 20_000, remote_piece: 20_000, shares_frames: Some(true) });
            engine.add("t", lines::open_as_they_are(&engine, LineFormat::Csv { delimiter: Some(b',') }, vec![file], false).unwrap());
            // With fewer rows, there's only one piece at a time.
            for limit in (100_000..190_000).step_by(step) {
                assert_eq!(engine.query(&format!("SELECT md5(s || id) FROM t LIMIT {limit}")).unwrap().rows.len(), limit);
                sender.send((is_gzip, limit)).unwrap();
            }
        }
    });
    // Each query has its own time, because all of them together can take minutes on a busy machine.
    let mut last = (true, 0);
    loop {
        match done.recv_timeout(Duration::from_secs(100)) {
            Ok(limit) => last = limit,
            Err(RecvTimeoutError::Timeout) => panic!("the query after the one with {last:?} never ends"),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(!last.0 && last.1 > 188_000, "the query after the one with {last:?} failed");
}
