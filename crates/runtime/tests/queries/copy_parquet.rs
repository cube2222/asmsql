//! Parquet files from `COPY ... TO`, read again by us, by DuckDB and by PyArrow.

use crate::{common::*, conveniences::check_errors_of, memory::table, random_columns::{random_lists, random_small_column}};
use runtime::{CopyOptions, Engine, MemoryColumn, MemoryTable, Options, Type};
use parquet::{ParquetOptions, SkipOptions};
use std::{fs, path::{Path, PathBuf}, process::Command};

fn copy(engine: &Engine, sql: &str, path: &Path, options: &str) {
    let statement = format!("COPY ({sql}) TO '{}' {options}", path.display());
    engine.query(&statement).unwrap_or_else(|error| panic!("{statement}: {error}"));
}

/// What DuckDB says about a file.
fn asked(path: &Path, sql: &str) -> String {
    duckdb(&format!(".mode csv\n.headers off\n{};\n", sql.replace("{}", &path.display().to_string()))).replace("\r\n", "\n")
}

/// Checks the rules of the format, which DuckDB doesn't mind, and lets PyArrow compare the values with what the files say about them.
pub fn check_with_pyarrow(paths: &[&Path]) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/queries/pyarrow_check.py");
    let mut command = Command::new("uv");
    command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "--with", "xxhash", "python", "-B"]).arg(script).args(paths);
    assert!(command.status().unwrap().success());
}

/// The types that the columns have for others.
#[test]
fn types() {
    let (engine, directory) = (engine(), Directory::new("copy-parquet-types"));
    let path = directory.0.join("types.parquet");
    let sql = "SELECT true AS a, 1 AS b, 1::BIGINT AS c, 1.5 AS d, 12345678.12345::DECIMAL(18, 5) AS e, 1.5::DECIMAL(38, 10) AS f, 1.5::REAL AS g, 1.5::DOUBLE AS h, 'x' AS i, '[1]'::JSON AS j, DATE '2024-01-02' AS k, TIME '10:20:30.5' AS l,
        TIMESTAMP '2024-01-02 03:04:05.6' AS m, TIMESTAMP_NS '2024-01-02 03:04:05.123456789' AS n, TIMESTAMPTZ '2024-01-02 03:04:05+00' AS o, INTERVAL '14 months 3 days 4 hours' AS p, [1, NULL] AS q, [['a'], [], NULL] AS r, NULL AS s, []::INTEGER[] AS t, 1 AS a, 18446744073709551615::UBIGINT AS u, [1::UBIGINT] AS v, {'a': 1, 'b': {'c d': ['x', NULL]}} AS w, row(1, 2.5) AS x";
    copy(&engine, sql, &path, "");
    assert_eq!(
        asked(&path, "SELECT string_agg(column_name || ' ' || column_type, ', ') FROM (DESCRIBE SELECT * FROM '{}')").trim().trim_matches('"'),
        "a BOOLEAN, b INTEGER, c BIGINT, d DECIMAL(2,1), e DECIMAL(18,5), f DECIMAL(38,10), g FLOAT, h DOUBLE, i VARCHAR, j JSON, k DATE, l TIME, m TIMESTAMP, n TIMESTAMP_NS, o TIMESTAMP WITH TIME ZONE, p INTERVAL, \
         q INTEGER[], r VARCHAR[][], s INTEGER, t INTEGER[], a_1 INTEGER, u UBIGINT, v UBIGINT[], w STRUCT(a INTEGER, b STRUCT(\"\"c d\"\" VARCHAR[])), x STRUCT(element1 INTEGER, element2 DECIMAL(2,1))",
    );
    assert_eq!(
        asked(&path, "SET TimeZone = 'UTC'; SELECT * FROM '{}'"),
        "true,1,1,1.5,12345678.12345,1.5000000000,1.5,1.5,x,[1],2024-01-02,10:20:30.5,2024-01-02 03:04:05.6,2024-01-02 03:04:05.123456789,2024-01-02 03:04:05+00,1 year 2 months 3 days 04:00:00,\"[1, NULL]\",\"[[a], [], NULL]\",NULL,[],1,18446744073709551615,[1],\"{'a': 1, 'b': {'c d': [x, NULL]}}\",\"{'element1': 1, 'element2': 2.5}\"\n",
    );
    check_with_pyarrow(&[&path]);
}

/// What decides how a column is stored.
#[test]
fn encodings() {
    let (mut engine, directory) = (make_engine(Options { copy: CopyOptions { piece: 1000, ..Default::default() }, ..options() }), Directory::new("copy-parquet-encodings"));
    let rows = 50_000;
    engine.add("t", MemoryTable::new(vec![("i".into(), MemoryColumn::int64(&(0..rows).collect::<Vec<_>>()))]));
    let path = directory.0.join("file.parquet");
    copy(&engine, "SELECT i, hash(i) AS noise, i % 100 AS few, i * 7919 % 1000003 AS many, 'text ' || i % 10 AS texts, md5(i::VARCHAR) AS different, i % 2 = 0 AS b, NULLIF(i // 10000, 3) AS runs, repeat('long ', 100) || i AS long, sqrt(i) AS root FROM t", &path, "(ROW_GROUP_SIZE 20000, PARQUET_VERSION v2)");
    assert_eq!(asked(&path, "SELECT num_rows, num_row_groups, created_by LIKE 'asmsql version%' FROM parquet_file_metadata('{}')"), "50000,3,true\n");
    let about = asked(&path, "SELECT path_in_schema, encodings, compression, stats_null_count FROM parquet_metadata('{}') WHERE row_group_id = 1 ORDER BY column_id");
    let expected = [
        "i,\"RLE, DELTA_BINARY_PACKED\",SNAPPY,0",
        "noise,\"RLE, PLAIN\",UNCOMPRESSED,0",
        "few,\"RLE, DELTA_BINARY_PACKED\",SNAPPY,0",
        "many,\"RLE, DELTA_BINARY_PACKED\",SNAPPY,0",
        "texts,\"PLAIN, RLE, RLE_DICTIONARY\",SNAPPY,0",
        "different,\"RLE, DELTA_LENGTH_BYTE_ARRAY\",UNCOMPRESSED,0",
        "b,\"RLE, PLAIN\",SNAPPY,0",
        "runs,\"PLAIN, RLE, RLE_DICTIONARY\",UNCOMPRESSED,10000",
        "long,\"RLE, PLAIN\",SNAPPY,0",
        "root,\"RLE, BYTE_STREAM_SPLIT\",SNAPPY,0",
    ];
    assert_eq!(about.lines().collect::<Vec<_>>(), expected);
    // Not all programs can read the new ones, so nobody gets them without asking.
    let usual = directory.0.join("usual.parquet");
    copy(&engine, "SELECT i, sqrt(i) AS root, md5(i::VARCHAR) AS different, i % 10 AS few FROM t", &usual, "");
    assert_eq!(asked(&usual, "SELECT encodings FROM parquet_metadata('{}') ORDER BY column_id"), "\"RLE, PLAIN\"\n\"RLE, PLAIN\"\n\"RLE, PLAIN\"\n\"PLAIN, RLE, RLE_DICTIONARY\"\n");
    let bounds = asked(&path, "SELECT stats_min_value, stats_max_value FROM parquet_metadata('{}') WHERE row_group_id = 1 AND path_in_schema IN ('i', 'few', 'texts', 'b', 'runs') ORDER BY column_id");
    assert_eq!(bounds, "20000,39999\n0,99\ntext 0,text 9\nfalse,true\n2,2\n");
    // Cut, but still not larger or smaller than any of them.
    assert_eq!(asked(&path, "SELECT strlen(a) <= 256, strlen(b) <= 256, a <= (SELECT min(long) FROM '{}'), b >= (SELECT max(long) FROM '{}') FROM (SELECT min(stats_min_value) AS a, max(stats_max_value) AS b FROM parquet_metadata('{}') WHERE path_in_schema = 'long')"), "true,true,true,true\n");
    // The same within structs, which can be missing as well.
    let of_structs = directory.0.join("structs.parquet");
    let sql = "SELECT CASE WHEN i % 5 > 0 THEN {'n': i, 'in': CASE WHEN i % 7 > 0 THEN {'l': [i, i + 1], 'root': NULLIF(sqrt(i), 3), 'few': 'text ' || i % 10} END} END AS s FROM t";
    copy(&engine, sql, &of_structs, "(PARQUET_VERSION v2)");
    let about = asked(&of_structs, "SELECT path_in_schema, encodings, stats_null_count FROM parquet_metadata('{}') ORDER BY column_id");
    let expected = [
        "\"s, n\",\"RLE, DELTA_BINARY_PACKED\",10000",
        "\"s, in, l, list, element\",\"RLE, DELTA_BINARY_PACKED\",15714",
        "\"s, in, root\",\"RLE, BYTE_STREAM_SPLIT\",15715",
        "\"s, in, few\",\"PLAIN, RLE, RLE_DICTIONARY\",15714",
    ];
    assert_eq!(about.lines().collect::<Vec<_>>(), expected);
    assert_eq!(cells(&engine.query(&format!("SELECT s FROM '{}'", of_structs.display())).unwrap()), cells(&engine.query(sql).unwrap()));
    check_with_pyarrow(&[&path, &usual, &of_structs]);
    // Only the texts of its own rows count for a row group, also if a thread had more of them.
    copy(&engine, "SELECT 'k' || (10000 + i // 100) AS s FROM t", &path, "(ROW_GROUP_SIZE 1500)");
    assert_eq!(asked(&path, "SELECT stats_min_value, stats_max_value, dictionary_page_offset IS NULL FROM parquet_metadata('{}') WHERE row_group_id < 2 ORDER BY row_group_id"), "k10000,k10014,false\nk10015,k10029,false\n");
    for (compression, expected) in [("none", "UNCOMPRESSED"), ("zstd", "ZSTD")] {
        copy(&engine, "SELECT i FROM t", &path, &format!("(COMPRESSION {compression})"));
        assert_eq!(asked(&path, "SELECT compression, row_group_num_rows FROM parquet_metadata('{}')"), format!("{expected},50000\n"));
    }
}

/// Readers that look for a single value can leave out row groups, if that's what a filter says.
#[test]
fn bloom_filters() {
    let (mut engine, directory) = (engine(), Directory::new("copy-parquet-filters"));
    engine.add("t", MemoryTable::new(vec![("i".into(), MemoryColumn::int64(&(0..50_000).collect::<Vec<_>>()))]));
    let path = directory.0.join("file.parquet");
    // Every row group has all of `few`, but others of `different`. For numbers that all differ, a filter would be too large for what it saves.
    copy(&engine, "SELECT i, md5(i::VARCHAR) AS id, 'text ' || hash(i) % 10 AS few, i // 10000 * 100 + hash(i) % 100 AS different, i * 7919 % 1000003 AS many, {'id': md5((-i)::VARCHAR)} AS s, [md5(i::VARCHAR)] AS l FROM t", &path, "(ROW_GROUP_SIZE 10000)");
    let about = asked(&path, "SELECT path_in_schema, bloom_filter_length FROM parquet_metadata('{}') WHERE row_group_id = 1 ORDER BY column_id");
    assert_eq!(about, "i,NULL\nid,16401\nfew,47\ndifferent,144\nmany,NULL\n\"s, id\",16401\n\"l, list, element\",NULL\n");
    // The hash of 23456, which is in the third one.
    let left_out = |column: &str, value: &str| asked(&path, &format!("SELECT string_agg(bloom_filter_excludes, ' ' ORDER BY row_group_id) FROM parquet_bloom_probe('{{}}', '{column}', {value})"));
    assert_eq!(left_out("id", "md5('23456')"), "true true false true true\n");
    assert_eq!(left_out("different", asked(&path, "SELECT different FROM '{}' WHERE i = 23456").trim()), "true true false true true\n");
    assert_eq!(left_out("few", "'text 3'"), "false false false false false\n");
    assert_eq!(asked(&path, "SELECT i FROM '{}' WHERE id = md5('23456') AND s.id = md5('-23456')"), "23456\n");
    check_with_pyarrow(&[&path]);
    // We ask them as well, and dictionaries, if there's one.
    let ruled_out = |skip: SkipOptions, condition: &str| {
        let (rows, record) = ruled_out(skip, &format!("SELECT i FROM '{}' WHERE {condition}", path.display()));
        (rows.len(), record)
    };
    let all = SkipOptions { indexes: false, ..Default::default() };
    let only_dictionaries = SkipOptions { filters: false, ..all };
    // The smallest and largest values already say where this one is.
    let of_row = asked(&path, "SELECT different FROM '{}' WHERE i = 23456");
    let different = format!("different = {} AND id = md5('23456')", of_row.trim());
    assert_eq!(ruled_out(all, "id = md5('23456')"), (1, "Bloom filters ruled out 4 of 5 row groups".into()));
    assert_eq!(ruled_out(all, "id IN ('x', md5('23456'), md5('3'))"), (2, "Bloom filters ruled out 3 of 5 row groups".into()));
    assert_eq!(ruled_out(all, "s.id = 'x' OR s.id = md5('-49999')"), (1, "Bloom filters ruled out 4 of 5 row groups".into()));
    assert_eq!(ruled_out(all, "id = 'abc' AND few = 'text 3'"), (0, "Bloom filters ruled out 5 of 5 row groups".into()));
    assert_eq!(ruled_out(all, &different), (1, "Bloom filters ruled out 0 of 1 row group, dictionaries ruled out 0 of 1 row group".into()));
    assert_eq!(ruled_out(only_dictionaries, "few IN ('text 10', 'text 1a')"), (0, "dictionaries ruled out 5 of 5 row groups".into()));
    assert_eq!(ruled_out(only_dictionaries, "id = md5('23456')"), (1, String::new()));
    // The keys of a small table count as well.
    assert_eq!(ruled_out(all, "s.id IN (SELECT md5((-x)::VARCHAR) FROM (VALUES (5), (40000)) AS v (x))"), (2, "Bloom filters ruled out 3 of 5 row groups".into()));
}

/// The rows of a query, and what it could leave out.
fn ruled_out(skip: SkipOptions, sql: &str) -> (Vec<Row>, String) {
    let result = with_parquet(Options { record: true, ..options() }, ParquetOptions { skip, ..Default::default() }).query(sql).unwrap();
    let record: Vec<String> = result.record.iter().map(|note| note.text.clone()).filter(|text| text.contains("ruled out")).collect();
    (cells(&result), record.join(", "))
}

/// Readers also leave out pages of single row groups, in all columns, if the smallest and largest values say that nobody needs them.
#[test]
fn page_indexes() {
    let (mut engine, directory) = (engine(), Directory::new("copy-parquet-indexes"));
    engine.add("t", MemoryTable::new(vec![("i".into(), MemoryColumn::int64(&(0..200_000).collect::<Vec<_>>()))]));
    let path = directory.0.join("file.parquet");
    // Pages have 20,480 rows, so there are five in each row group. The numbers of `mixed` are everywhere, and some pages of `half` only have nulls.
    let rows = "SELECT i, 'user ' || lpad((i // 7)::VARCHAR, 6, '0') AS s, hash(i) % 1000 AS mixed, CASE WHEN i // 30000 % 2 = 0 THEN i / 4 END AS half, i::DECIMAL(30, 2) * 10000000000000000 AS large, [i, i + 1] AS l, {'n': -i, 'd': DATE '2020-01-01' + (i // 100)::INTEGER} AS st FROM t";
    copy(&engine, rows, &path, "(ROW_GROUP_SIZE 100000)");
    check_with_pyarrow(&[&path]);
    for (sql, left_out) in [
        ("SELECT * FROM x WHERE i = 23456", "79,520 of 100,000 rows"),
        ("SELECT * FROM x WHERE i IN (100, 99999)", "61,440 of 100,000 rows"),
        // Of these, only the range around both is known.
        ("SELECT i, l, st.d FROM x WHERE i BETWEEN 20000 AND 20500 OR i BETWEEN 150000 AND 150010", "38,560 of 200,000 rows"),
        ("SELECT count(*), sum(i), min(s) FROM x WHERE s >= 'user 001000' AND s < 'user 002000'", "79,520 of 100,000 rows"),
        ("SELECT i, s, l FROM x WHERE half > 7000 AND half < 7010", "79,520 of 100,000 rows"),
        ("SELECT count(*), sum(mixed) FROM x WHERE large >= 1900000000000000000000", "81,920 of 100,000 rows"),
        ("SELECT count(*), max(len(l)) FROM x WHERE st.d = DATE '2020-02-01'", "79,520 of 100,000 rows"),
        // Two conditions about different columns, which leave nothing.
        ("SELECT * FROM x WHERE i < 1000 AND st.n < -50000", "100,000 of 100,000 rows"),
        ("SELECT count(*), sum(i) FROM x WHERE mixed = 5 AND i < 200000", "0 of 200,000 rows"),
        ("SELECT count(*), sum(x.i) FROM x JOIN (VALUES (3), (110000)) AS v (k) ON x.i = v.k", "159,040 of 200,000 rows"),
        // Without a filter, the pages say right away which one has the first rows.
        ("SELECT * FROM x ORDER BY i LIMIT 10", "79,520 of 100,000 rows"),
        // The last text of a page can also be the first one of the next.
        ("SELECT s, i FROM x ORDER BY s DESC, i LIMIT 10", "61,440 of 100,000 rows"),
        ("SELECT i, st.n, half FROM x ORDER BY half DESC LIMIT 5", ""),
    ] {
        let sql = |table: &str| sql.replace("FROM x", &format!("FROM {table}")).replace("x.i", "i");
        let from_file = sql(&format!("'{}'", path.display()));
        let (ours, record) = ruled_out(SkipOptions::default(), &from_file);
        let expected = cells(&engine.query(&sql(&format!("({rows}) AS x"))).unwrap());
        assert!(ours == expected && ruled_out(SkipOptions { indexes: false, ..Default::default() }, &from_file).0 == expected, "{from_file}");
        assert!(record.contains(left_out), "{from_file}: {record}");
    }
}

/// Texts that aren't valid would make a file unreadable for others, so they are bytes there.
#[test]
fn bytes_that_are_no_text() {
    let (mut engine, directory) = (engine(), Directory::new("copy-parquet-bytes"));
    let texts = [Some(&b"ok"[..]), None, Some(b"\xff\x00\xfe"), Some("ä".as_bytes())];
    let halves = [Some(&b"\xc3"[..]), Some(b"\xa4"), None, None];
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::text(&texts)), ("b".into(), MemoryColumn::text(&halves)), ("c".into(), MemoryColumn::text(&[texts[0], texts[3], None, None]))]));
    let path = directory.0.join("file.parquet");
    copy(&engine, "SELECT * FROM t", &path, "");
    assert_eq!(asked(&path, "SELECT typeof(a), typeof(b), typeof(c) FROM '{}' LIMIT 1"), "BLOB,BLOB,VARCHAR\n");
    let sql = "SELECT * FROM t";
    let again = engine.query(&format!("SELECT * FROM '{}'", path.display())).unwrap();
    assert_eq!(cells(&again), cells(&engine.query(sql).unwrap()));
    check_with_pyarrow(&[&path]);
}

/// Pages can't have more than 2 GB, so there are fewer rows in each then.
#[test]
fn long_texts() {
    let (mut engine, directory) = (engine(), Directory::new("copy-parquet-long"));
    let texts: Vec<Option<Vec<u8>>> = (0..5000).map(|row| (row % 7 > 0).then(|| format!("{row}, ").repeat(if row % 1000 == 1 { 1_000_000 } else { row % 50 }).into_bytes())).collect();
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&(0..5000).collect::<Vec<_>>())), ("s".into(), MemoryColumn::text(&texts))]));
    let path = directory.0.join("file.parquet");
    copy(&engine, "SELECT id, s, [s, 'x', s] AS l FROM t", &path, "");
    let sql = "SELECT id, length(s) AS n, md5(s) AS m, len(l) AS c, md5(l[3]) AS o FROM";
    let ours = engine.query(&format!("{sql} (SELECT id, s, [s, 'x', s] AS l FROM t)")).unwrap();
    assert!(cells(&engine.query(&format!("{sql} '{}'", path.display())).unwrap()) == cells(&ours));
    check(sql, Ok(ours), &expected("", &[format!("{sql} '{}'", path.display())])[0]);
}

#[test]
fn few_rows_and_mistakes() {
    let (mut engine, directory) = (engine(), Directory::new("copy-parquet-few"));
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&[1, 2, 3])), ("s".into(), MemoryColumn::text(&[Some("x"), None, Some("")]))]));
    let path = directory.0.join("file.parquet");
    for (sql, expected) in [
        ("SELECT * FROM t", "1,x\n2,NULL\n3,\n"),
        ("SELECT * FROM t WHERE a > 5", ""),
        ("SELECT * FROM t LIMIT 0", ""),
        ("SELECT a FROM t LIMIT 1 OFFSET 1", "2\n"),
        ("SELECT a, s FROM t ORDER BY a DESC LIMIT 2", "3,\n2,NULL\n"),
        ("SELECT count(*) FROM t", "3\n"),
        ("SELECT s IS NULL AS n, count(*) FROM t GROUP BY n ORDER BY n", "false,2\ntrue,1\n"),
    ] {
        copy(&engine, sql, &path, "");
        assert_eq!(asked(&path, "SELECT * FROM '{}'"), expected, "{sql}");
        assert_eq!(engine.query(&format!("SELECT count(*) FROM '{}'", path.display())).unwrap().rows.iter().next().unwrap().next().unwrap().unwrap().to_string(), expected.lines().count().to_string());
    }
    let folder = directory.0.display();
    let check = |sql: &str, error: &str| check_errors_of(&engine, &[(&sql.replace("{}", &folder.to_string()), error)]);
    check("COPY t TO '{}/x.parquet' (HEADER)", "the option `HEADER` for Parquet files");
    check("COPY t TO '{}/x.parquet' (COMPRESSION brotli)", "`brotli` for the option `COMPRESSION`");
    check("COPY t TO '{}/x.parquet' (ROW_GROUP_SIZE 0)", "a number of rows");
    check("COPY (SELECT 1 // (a - 3) AS x FROM t) TO '{}/file.parquet'", "divided by 0");
    check("COPY (SELECT a * INTERVAL '-1 day' AS i FROM t) TO '{}/file.parquet'", "negative intervals");
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    copy(&engine, "SELECT * FROM t WHERE a > 5", &path, "");
    check_with_pyarrow(&[&path]);
    // They have room for almost 50 days of milliseconds, and nothing smaller.
    copy(&engine, "SELECT a * INTERVAL '597 hours' AS i, INTERVAL '1500 microseconds' AS s FROM t", &path, "");
    assert_eq!(asked(&path, "SELECT * FROM '{}'"), "597:00:00,00:00:00.001\n49 days 18:00:00,00:00:00.001\n74 days 15:00:00,00:00:00.001\n");
}

/// All types, in row groups of all sizes, from tables whose rows arrive in all kinds of pieces.
#[test]
fn random_files_from_copy() {
    let directory = Directory::new("copy-parquet-random");
    let mut for_pyarrow: Vec<(PathBuf, Option<Vec<Row>>)> = vec![];
    for seed in random::seeds("COPY_SEED", "COPY_TABLES", 40) {
        let random = &mut Random(seed);
        let rows = *random.pick(&[1, 100, 5000, 30_000, 150_000]);
        let mut columns = vec![TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false)];
        columns.extend((0..1 + random.below(6)).map(|number| random_small_column(number, rows, random)));
        let (bits, few) = (random.below(64), random.below(3) == 0);
        let mut unsigned = |row: usize| if few { row as i64 / 100 } else { random.next() as i64 >> bits };
        columns.push(TestColumn::new("random_unsigned", Type::UInt64, (0..rows).map(|row| (row % 9 != 4).then(|| unsigned(row))).collect(), true));
        let copying = CopyOptions { piece: *random.pick(&[1, 1000, 1 << 14]), waiting: *random.pick(&[0, 10_000, 64 << 20]), ..Default::default() };
        let mut engine = make_engine(Options { threads: 1 + random.below(6), copy: copying, ..options() });
        let lists = if rows > 30_000 { vec![] } else { (0..random.below(3)).map(|number| random_lists(number, rows, random)).collect() };
        let of_lists: Vec<(String, MemoryColumn)> = lists.iter().map(|list| (list.values.name.clone(), MemoryColumn::text_as(list.ty(), &(0..rows).map(|row| list.list(row)).collect::<Vec<_>>()))).collect();
        engine.add("t", table(&columns));
        engine.add("l", MemoryTable::new([("id".to_string(), MemoryColumn::int64(&(0..rows as i64).collect::<Vec<_>>()))].into_iter().chain(of_lists).collect()));
        let names: Vec<&str> = columns.iter().map(|column| &column.name[..]).collect();
        let (one, some) = (*random.pick(&names), random.below(rows + 1));
        let options = format!("(ROW_GROUP_SIZE {}, COMPRESSION {}, PARQUET_VERSION {})", if rows > 1000 { *random.pick(&[1000, 7001, 20_000, 122_880]) } else { *random.pick(&[1, 7, 1000]) }, random.pick(&["snappy", "none", "zstd"]), random.pick(&["v1", "v2"]));
        let copied = [
            "SELECT * FROM t".to_string(),
            "SELECT * FROM l".to_string(),
            format!("SELECT {one}, id FROM t WHERE id % 7 = 3 OR id < {some} LIMIT {} OFFSET {}", random.below(rows + 1), random.below(rows + 1)),
            format!("SELECT id, {one} FROM t ORDER BY id % 100, id"),
            format!("SELECT id, (id - 100)::DECIMAL(30, 5) * 12345678901234567 AS d, (id - 5)::DECIMAL(25, 3) AS e, (id % 50)::DECIMAL(20, 0) * 1000000000000000000 AS f FROM t WHERE {one} IS NOT NULL"),
            format!("SELECT id, CASE WHEN id % 5 > 0 THEN {{'x': {one}, 'y': CASE WHEN id % 7 > 0 THEN {{'id': id, 'l': [id, NULL]}} END}} END AS s FROM t WHERE id < 20000"),
            format!("SELECT id, id % 1000 * INTERVAL '1 hour' AS h, id * INTERVAL '1 month 2 days' AS i, [i, NULL, id % 9 * INTERVAL '1 day 3 seconds'] AS l FROM t WHERE {one} IS NOT NULL"),
        ];
        for (number, sql) in copied.iter().enumerate() {
            let path = directory.0.join(format!("{seed}-{number}.parquet"));
            copy(&engine, sql, &path, &options);
            let expected = engine.query(sql).unwrap();
            let context = format!("COPY_SEED={seed}: {sql} {options}");
            let file = format!("SELECT * FROM '{}'", path.display());
            let ours = engine.query(&file).unwrap_or_else(|error| panic!("{context}: {error}"));
            assert!(cells(&ours) == cells(&expected), "{context}: we read something else");
            // For PyArrow, intervals are only bytes.
            for_pyarrow.push((path.clone(), (number < 6).then(|| cells(&expected))));
            // DuckDB leaves out the 0 before the point, and in lists and structs, that's hard to change.
            let is_decimal = match number {
                1 => lists.iter().any(|list| matches!(list.values.ty, Type::Decimal { .. })),
                5 => columns.iter().any(|column| column.name == one && matches!(column.ty, Type::Decimal { .. } | Type::LargeDecimal { .. } | Type::Json)),
                _ => false,
            };
            if !is_decimal {
                let theirs = crate::common::expected("SET TimeZone = 'UTC';\n", std::slice::from_ref(&file));
                check(&context, Ok(expected), &theirs[0]);
            }
        }
        // With conditions, readers skip row groups by their statistics.
        let path = directory.0.join(format!("{seed}-0.parquet"));
        let columns: Vec<TestColumn> = columns.into_iter().filter(|column| column.ty != Type::Json).collect();
        let queries = [queries(&columns, "t", 2, seed), searching_queries(&columns, "t", 3, seed), extreme_queries(&columns, "t", 1, seed)].concat();
        let setup = format!("SET TimeZone = 'UTC';\nCREATE VIEW t AS SELECT * FROM '{}';\n", path.display());
        let theirs = crate::common::expected(&setup, &queries);
        let mut reader = make_engine(Options { enough_known: 0, ..crate::common::options() });
        reader.add("t", reader.open(&[&path]).unwrap());
        for (query, expected) in queries.iter().zip(&theirs) {
            check(&format!("COPY_SEED={seed}, in memory: {query}"), engine.query(query), expected);
            check(&format!("COPY_SEED={seed}, from the file: {query}"), reader.query(query), expected);
        }
    }
    check_with_pyarrow(&for_pyarrow.iter().map(|(path, _)| path.as_path()).collect::<Vec<_>>());
    let engine = engine();
    for (path, expected) in for_pyarrow.iter().filter_map(|(path, rows)| Some((path, rows.as_ref()?))) {
        let sql = format!("SELECT * FROM '{}.again.parquet'", path.display());
        assert!(cells(&engine.query(&sql).unwrap()) == *expected, "PyArrow reads something else from {}", path.display());
    }
}
