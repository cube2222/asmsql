//! Whole queries over Parquet files from different writers, compared with DuckDB.

use crate::common::*;
use runtime::{Engine, MemoryColumn, MemoryTable, Options, Type};
use parquet::{ParquetOptions, SkipOptions};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// An engine that says what it has read, and may ask Bloom filters, dictionaries and page indexes even if that saves hardly anything.
fn asking_always(always: bool) -> Engine {
    with_parquet(Options { record: true, ..options() }, ParquetOptions { skip: SkipOptions { always, ..Default::default() }, ..Default::default() })
}

/// Writes the same rows in many ways.
fn write_files(columns: &[TestColumn], directory: &Path) -> Vec<PathBuf> {
    let mut script = create_table(columns, directory);
    for version in ["v1", "v2"] {
        for compression in ["snappy", "uncompressed", "gzip", "zstd"] {
            for row_group_size in [2048, 122_880] {
                let path = directory.join(format!("duckdb_{version}_{compression}_{row_group_size}.parquet"));
                let options = format!("PARQUET_VERSION {version}, COMPRESSION {compression}, ROW_GROUP_SIZE {row_group_size}");
                script += &format!("COPY t TO '{}' (FORMAT parquet, {options});\n", path.display());
            }
        }
    }
    duckdb(&script);
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/queries/pyarrow_variants.py");
    let source = directory.join("duckdb_v1_snappy_122880.parquet");
    let mut command = Command::new("uv");
    command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python"]).arg(python).args([&source, directory]);
    assert!(command.status().unwrap().success());

    let files = std::fs::read_dir(directory).unwrap().map(|f| f.unwrap().path());
    let mut files: Vec<PathBuf> = files.filter(|f| f.extension().is_some_and(|e| e == "parquet")).collect();
    files.sort();
    assert_eq!(files.len(), 16 + 11);
    files
}

fn compare(rows: usize, per_column: usize) {
    let columns = columns(rows, rows as u64);
    let mut queries = queries(&columns, "t", per_column, rows as u64);
    queries.extend(searching_queries(&columns, "t", 1, rows as u64));
    queries.extend(grouping_queries(&columns, "t", 1, rows as u64));
    queries.extend(extreme_queries(&columns, "t", per_column, rows as u64));
    let directory = Directory::new(&format!("parquet-test-{rows}"));
    let files = write_files(&columns, &directory.0);
    let expected = expected(&create_table(&columns, &directory.0), &queries);
    let sorted = row_queries(&columns, "t", 40, rows as u64);
    let expected_rows = expected_in_order(&create_table(&columns, &directory.0), &sorted);
    std::thread::scope(|scope| {
        for file in &files {
            let (queries, expected, sorted, expected_rows) = (&queries, &expected, &sorted, &expected_rows);
            scope.spawn(move || {
                let mut engines = filtering_engines();
                engines.iter_mut().for_each(|engine| engine.add("t", engine.open(&[file]).unwrap()));
                for ((query, expected), engine) in queries.iter().zip(expected).zip(engines.iter().cycle()) {
                    check(&format!("{query} -- {}", file.display()), engine.query(query), expected);
                }
                for ((query, expected), engine) in sorted.iter().zip(expected_rows).zip(engines.iter().cycle()) {
                    check_rows(&file.display().to_string(), query, engine.query(&query.sql), expected);
                }
            });
        }
    });
}

#[test]
fn few_rows() {
    [0, 1, 9].into_iter().for_each(|rows| compare(rows, 2));
}

#[test]
fn many_rows() {
    compare(40_000, 3);
}

/// Strings of groups have to outlive the pages, whose memory is used again for the next ones. Unlike in memory, a query
/// has wrong results if it forgets to copy some of them.
#[test]
fn groups_of_texts() {
    const ROWS: usize = 40_000;
    let random = &mut Random(1);
    let mut column = |name: &str, texts: Vec<String>, nulls: usize| {
        let values = (0..ROWS).map(|_| (random.below(100) >= nulls).then(|| random.below(texts.len()) as i64)).collect();
        TestColumn { texts, ..TestColumn::new(name, Type::Text, values, nulls > 0) }
    };
    let text = |i: usize| format!("{}{i}{}", "a long start ".repeat(i % 7), "/end".repeat(i / 7 % 5));
    let mut columns = vec![
        column("few", (0..300).map(text).collect(), 0),
        column("many", (0..100_000).map(text).collect(), 0),
        column("many_nulls", (0..100_000).map(text).collect(), 20),
        column("short", (0..100_000).map(|i| i.to_string()).collect(), 0),
    ];
    // Here, the largest text of each group changes all the time, and it often gets longer by one byte.
    let sorted = (0..ROWS).map(|i| format!("{i:0width$}", width = 8 + i / 1000)).collect();
    columns.push(TestColumn { texts: sorted, ..TestColumn::new("sorted", Type::Text, (0..ROWS as i64).map(Some).collect(), false) });
    columns.push(TestColumn::new("k", Type::Int32, (0..ROWS as i64).map(|i| Some(i * 7919 % 1000)).collect(), false));

    let mut queries = grouping_queries(&columns, "t", 4, 1);
    queries.push("SELECT k, max(sorted), min(sorted), max(many) FROM t GROUP BY k".into());
    // Each thread has some of the rows, and any of them can have the right ones.
    queries.extend(["many", "many_nulls", "sorted", "short"].map(|name| format!("SELECT max({name}), min({name}), count(*) FROM t")));
    queries.push("SELECT min(sorted), max(many) FROM t WHERE k > 990 AND few <> ''".into());
    let directory = Directory::new("parquet-test-texts");
    let setup = create_table(&columns, &directory.0);
    let files = ["v1", "v2"].map(|version| directory.0.join(format!("{version}.parquet")));
    let copy = |(file, version): (&PathBuf, &str)| format!("COPY t TO '{}' (FORMAT parquet, PARQUET_VERSION {version}, ROW_GROUP_SIZE 4096);\n", file.display());
    duckdb(&(setup.clone() + &files.iter().zip(["v1", "v2, COMPRESSION zstd"]).map(copy).collect::<String>()));
    let expected = expected(&setup, &queries);
    // One file after the other, because each query has room for a few hundred MB of groups.
    for file in &files {
        std::thread::scope(|scope| {
            for (name, mut engine) in grouping_engines() {
                let tests = queries.iter().zip(&expected).filter(move |(_, expected)| !name.starts_with("bad") || expected.len() < 5000);
                scope.spawn(move || {
                    let t = engine.open(&[file]).unwrap();
                    engine.add("t", t);
                    tests.for_each(|(query, expected)| check(&format!("{query} -- {name}, {}", file.display()), engine.query(query), expected));
                });
            }
        });
    }
}

/// The files of a table don't have to look the same.
#[test]
fn files_that_differ() {
    let directory = Directory::new("parquet-test-differ");
    let files = |selects: &[&str]| -> Vec<PathBuf> {
        let mut script = String::new();
        let files: Vec<PathBuf> = (0..selects.len()).map(|i| directory.0.join(format!("{i}.parquet"))).collect();
        for (select, file) in selects.iter().zip(&files) {
            script += &format!("COPY (SELECT {select} FROM range(5000)) TO '{}' (FORMAT parquet);\n", file.display());
        }
        duckdb(&script);
        files
    };
    let query = "SELECT count(*), sum(a), sum(b) FROM t WHERE a < 3000".to_string();
    let run = |files: &[PathBuf]| {
        let mut engine = engine();
        let table = engine.open(files).unwrap();
        engine.add("t", table);
        engine.query(&query)
    };

    let same = "range::INTEGER a, (range * 3)::BIGINT b";
    let nulls = "range::INTEGER a, CASE WHEN range % 3 = 0 THEN range END::BIGINT b";
    let other_order = "'x' AS c, (range * 7)::BIGINT b, range::INTEGER a";
    // What the first file has is the type.
    let smaller = "range::INTEGER a, range::INTEGER b";
    for selects in [[same, nulls], [nulls, same], [same, other_order], [other_order, nulls], [same, smaller], [smaller, nulls]] {
        let files = files(&selects);
        let list: Vec<String> = files.iter().map(|f| format!("'{}'", f.display())).collect();
        let view = format!("CREATE VIEW t AS SELECT a, b FROM read_parquet([{}]);\n", list.join(", "));
        check(&format!("{query} -- {selects:?}"), run(&files), &expected(&view, std::slice::from_ref(&query))[0]);
    }
    let error = run(&files(&[same, "range::INTEGER a"])).unwrap_err();
    assert!(error.to_string().contains("column `b`"), "{error}");
}

#[test]
fn columns_that_cannot_be_read() {
    let directory = Directory::new("parquet-test-unsupported");
    let file = directory.0.join("t.parquet");
    let columns = "[1::DECIMAL(19, 2)] AS large, 'x' AS text, {'a': 1, 'b': [1::DECIMAL(19, 2)]} AS struct, {'a': [1::DECIMAL(19, 2)]} AS nothing, map {'a': 1::DECIMAL(19, 2)} AS map, 1::DECIMAL(18, 2) AS small";
    duckdb(&format!("COPY (SELECT {columns}) TO '{}' (FORMAT parquet);\n", file.display()));
    let mut engine = engine();
    engine.add("t", engine.open(&[&file]).unwrap());
    let error = |column: &str| engine.query(&format!("SELECT {column} FROM t GROUP BY {column}")).unwrap_err().to_string();
    assert_eq!(error("large"), "not supported: column `large`, which has decimals with more than 18 digits in lists");
    // One of its fields works.
    assert_eq!(error("struct"), "not supported: a struct with the field `b`, which has decimals with more than 18 digits in lists");
    assert_eq!(error("struct.b"), "not supported: the field `b`, which has decimals with more than 18 digits in lists");
    assert_eq!(error("nothing"), "not supported: column `nothing`, a struct without any field that can be read");
    assert_eq!(rows(&engine.query("SELECT struct.a FROM t GROUP BY struct.a").unwrap()), [[Some(1)]]);
    assert_eq!(error("map"), "not supported: column `map`, which has decimals with more than 18 digits in lists");
    assert_eq!(engine.query("SELECT small FROM t GROUP BY small").unwrap().rows.len(), 1);
}

/// Files have UUIDs as 16 bytes, which is how we store them, too. So statistics, Bloom filters and dictionaries work for them as for any bytes.
#[test]
fn uuids() {
    let directory = Directory::new("parquet-test-uuids");
    let root = directory.0.display().to_string();
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/queries/pyarrow_uuids.py");
    assert!(Command::new("uv").args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python"]).arg(python).arg(&directory.0).status().unwrap().success());
    duckdb(&format!("COPY (FROM '{root}/default.parquet') TO '{root}/duckdb.parquet' (FORMAT parquet, ROW_GROUP_SIZE 2048); COPY (FROM '{root}/default.parquet') TO '{root}/duckdb_v2.parquet' (FORMAT parquet, PARQUET_VERSION v2)"));
    let constants = expected("", &[format!("SELECT u::VARCHAR, s.u::VARCHAR FROM '{root}/default.parquet' WHERE id = 12345")]);
    let [one, other] = [0, 1].map(|column| if let Some(Cell::Text(text)) = &constants[0][0][column] { text.clone() } else { panic!("there's one") });
    let queries: Vec<String> = [
        "SELECT * FROM t", "SELECT id FROM t WHERE u = 'ONE'", "SELECT id, su FROM t WHERE su = 'OTHER' OR u = 'ONE'", "SELECT id FROM t WHERE u IN ('ONE', 'OTHER', uuid_nil)", "SELECT id FROM t WHERE upper(u::VARCHAR) = upper('ONE')", "SELECT typeof(u), typeof(l) FROM t LIMIT 1",
        "SELECT count(*) FROM t WHERE u = upper('ONE')", "SELECT count(*) FROM t WHERE u = replace('ONE', '-', '')", "SELECT count(*), min(sorted), max(sorted) FROM t WHERE sorted > FROM_C", "SELECT count(*), max(id) FROM t WHERE sorted BETWEEN FROM_1 AND '{12000000-0000-0000-0000-000000000000}'",
        "SELECT count(*) FROM t WHERE sorted < 'ONE'", "SELECT id FROM t WHERE sorted = 'OTHER'", "SELECT few, count(*), min(u) FROM t GROUP BY few", "SELECT count(u), min(u), max(u), count(DISTINCT u) FROM t", "SELECT id, u FROM t ORDER BY u LIMIT 20",
        "SELECT id, u FROM t ORDER BY u DESC NULLS LAST LIMIT 20", "SELECT count(*) FROM t WHERE few = (SELECT few FROM t WHERE id = 7)", "SELECT a.id, b.id FROM t a JOIN t b ON a.u = b.su WHERE a.id < 100", "SELECT id, length(u::VARCHAR), substring(u::VARCHAR, 1, 8) FROM t WHERE u::VARCHAR LIKE 'ab%'", "SELECT u::VARCHAR || 'x', u || 'x', hex(u::BLOB) FROM t WHERE id < 50",
        "SELECT count(*) FROM t WHERE l[1] = 'ONE'", "SELECT count(*) FROM t WHERE u IS NULL", "SELECT count(*) FROM t WHERE len(l) = 3 AND l[3] > FROM_C", "SELECT uuid_extract_version(u), count(*) FROM t WHERE u IS NOT NULL AND substring(hex(u::BLOB), 17, 1) = '9' AND uuid_extract_version(u) < 10 GROUP BY 1",
    ].iter().map(|sql| sql.replace("ONE", &one).replace("OTHER", &other).replace("uuid_nil", "'00000000-0000-0000-0000-000000000000'").replace("FROM_C", "'c0000000-0000-0000-0000-000000000000'").replace("FROM_1", "'10000000-0000-0000-0000-000000000000'")).collect();
    let with_table = |sql: &str, file: &str| format!("WITH t AS (SELECT id, u, sorted, few, s.u AS su, l FROM '{root}/{file}.parquet') {sql}");
    let of_duckdb = expected("", &queries.iter().map(|sql| with_table(sql, "default")).collect::<Vec<_>>());
    for file in ["default", "index", "split", "delta", "nothing_known", "duckdb", "duckdb_v2"] {
        for always in [false, true] {
            let engine = asking_always(always);
            for (sql, expected) in queries.iter().zip(&of_duckdb) {
                check_any_order(&format!("{file}: {sql}"), &engine.query(&with_table(sql, file)).unwrap_or_else(|error| panic!("{file}: {sql}: {error}")), expected);
            }
        }
    }
    let notes = |file: &str, condition: &str| {
        let result = asking_always(true).query(&format!("SELECT id FROM '{root}/{file}.parquet' WHERE {condition}")).unwrap();
        (rows(&result).len(), result.record.iter().map(|note| note.text.clone()).collect::<Vec<_>>().join(", "))
    };
    let (count, record) = notes("index", &format!("u = '{one}'"));
    assert!(count == 1 && record.contains("Bloom filters ruled out 2 of 3 row groups"), "{record}");
    // The smallest and largest ones in the footer leave a single row group, and those of the page index most of its rows.
    let (count, record) = notes("index", &format!("sorted = '{one}'"));
    assert!(count == 1 && record.contains("1 of 3 row groups") && record.contains("page index"), "{record}");
    // DuckDB writes Bloom filters for columns with a dictionary.
    let smallest = &expected("", &[format!("SELECT min(few)::VARCHAR FROM '{root}/default.parquet'")])[0][0][0];
    let Some(Cell::Text(smallest)) = smallest else { panic!("there's one") };
    let (count, record) = notes("duckdb", &format!("few = '{}ffff-ffffffffffff'", &smallest[..19]));
    assert!(count == 0 && record.contains("ruled out"), "{record}");
}

/// Bytes with a fixed length are a `BLOB`, and all functions of the file, such as statistics and Bloom filters, work for them as well.
#[test]
fn bytes_with_a_fixed_length() {
    let directory = Directory::new("parquet-test-fixed");
    let root = directory.0.display().to_string();
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/queries/pyarrow_fixed.py");
    assert!(Command::new("uv").args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python"]).arg(python).arg(&directory.0).status().unwrap().success());
    let constants = expected("", &[format!("SELECT hex(hash), hex(s.hash) FROM '{root}/default.parquet' WHERE id = 12345")]);
    let [one, other] = [0, 1].map(|column| if let Some(Cell::Text(text)) = &constants[0][0][column] { format!("X'{text}'") } else { panic!("there's one") });
    let queries: Vec<String> = [
        "SELECT id, hex(hash), hex(sorted), hex(code), hex(few), hex(one), hex(long), hex(s.hash), hex(l[1]), hex(l[3]), len(l) FROM t",
        "SELECT typeof(hash), typeof(code), typeof(l), typeof(s) FROM t LIMIT 1",
        "SELECT id FROM t WHERE hash = ONE", "SELECT id, hex(s.hash) FROM t WHERE s.hash = OTHER OR hash = ONE", "SELECT id FROM t WHERE hash IN (ONE, OTHER, X'00')", "SELECT count(*) FROM t WHERE hash = X'00'",
        "SELECT count(*) FROM t WHERE sorted < ONE", "SELECT id FROM t WHERE sorted = OTHER", "SELECT count(*), hex(min(sorted)), hex(max(sorted)) FROM t WHERE sorted > X'c0'",
        "SELECT hex(code), count(*), hex(min(hash)), hex(max(long)) FROM t GROUP BY code", "SELECT hex(few), hex(code), count(*) FROM t GROUP BY few, code", "SELECT count(DISTINCT hash), count(DISTINCT long), count(DISTINCT one) FROM t",
        "SELECT id FROM t WHERE code = 'EUR' AND id % 10 = 3", "SELECT id, octet_length(long) FROM t WHERE code > 'PLN' AND one = 'a'", "SELECT count(*) FROM t WHERE hash IS NULL",
        "SELECT id, hex(hash) FROM t ORDER BY hash DESC NULLS LAST LIMIT 20", "SELECT id, hex(code) FROM t ORDER BY code, id LIMIT 500 OFFSET 4000",
        "SELECT a.id, b.id FROM t a JOIN t b ON a.hash = b.s.hash WHERE a.id < 100", "SELECT count(*) FROM t a JOIN t b ON a.one = b.one AND a.id = b.id + 256", "SELECT count(*) FROM t WHERE few = (SELECT few FROM t WHERE id = 7)",
        "SELECT count(*) FROM t WHERE l[1] = substring_of_one", "SELECT count(*) FROM t WHERE list_contains(l, substring_of_one)", "SELECT id, hex(one || code) FROM t WHERE id BETWEEN 5000 AND 5100",
    ].iter().map(|sql| sql.replace("substring_of_one", &format!("{}'", &one[..34])).replace("ONE", &one).replace("OTHER", &other)).collect();
    let with_table = |sql: &str, file: &str| format!("WITH t AS (SELECT * FROM '{root}/{file}.parquet') {sql}");
    let of_duckdb = expected("", &queries.iter().map(|sql| with_table(sql, "default")).collect::<Vec<_>>());
    for file in ["default", "index", "split", "delta", "plain", "zstd"] {
        for always in [false, true] {
            let engine = asking_always(always);
            for (sql, expected) in queries.iter().zip(&of_duckdb) {
                let ours = engine.query(&with_table(sql, file)).unwrap_or_else(|error| panic!("{file}: {sql}: {error}"));
                check_any_order(&format!("{file}: {sql}"), &ours, expected);
            }
        }
    }
    let notes = |condition: &str| {
        let result = asking_always(true).query(&format!("SELECT id FROM '{root}/index.parquet' WHERE {condition}")).unwrap();
        (result.rows.len(), result.record.iter().map(|note| note.text.clone()).collect::<Vec<_>>().join(", "))
    };
    let (count, record) = notes(&format!("hash = {one}"));
    assert!(count == 1 && record.contains("Bloom filters ruled out 2 of 3 row groups"), "{record}");
    let (count, record) = notes(&format!("sorted = {one}"));
    assert!(count == 1 && record.contains("1 of 3 row groups") && record.contains("page index"), "{record}");
}

/// What the footer proves about the values has to hold for all row groups, not only the first ones.
#[test]
fn statistics_of_all_row_groups() {
    let directory = Directory::new("parquet-test-statistics");
    let file = directory.0.join("t.parquet");
    let run = |value: &str, sql: &str| {
        let select = format!("SELECT range % 2 AS k, CASE WHEN range < 5000 THEN 1 ELSE {value} END::BIGINT AS v FROM range(10000)");
        duckdb(&format!("COPY ({select}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", file.display()));
        let mut engine = engine();
        engine.add("t", engine.open(&[&file]).unwrap());
        engine.query(sql).map(|result| rows(&result))
    };
    let sum = "SELECT k, sum(v), count(*) FROM t GROUP BY k";
    for value in ["9000000000000000000", "-9000000000000000000"] {
        let error = run(value, sum).unwrap_err();
        assert!(matches!(error, runtime::Error::Compiler(compiler::Error::SumOverflow)), "{error}");
    }
    assert_eq!(run("NULL", sum).unwrap(), [[Some(0), Some(2500), Some(5000)], [Some(1), Some(2500), Some(5000)]]);
    assert_eq!(run("NULL", "SELECT v, count(*) FROM t GROUP BY v").unwrap(), [[None, Some(5000)], [Some(1), Some(5000)]]);
}

/// PyArrow leaves NaN out of the largest value. Filters then skip row groups with it, as in DuckDB and DataFusion, but
/// nothing else may rely on that value.
#[test]
fn nan_that_is_not_in_the_footer() {
    let directory = Directory::new("parquet-test-nan");
    let file = directory.0.join("t.parquet");
    let script = "import sys, pyarrow as pa, pyarrow.parquet as pq\n\
        x = [1.0, 2.0, 3.0, float('nan')] * 250 + [10.0, 50.0] * 500 + [150.0, 200.0] * 500 + [3.0] * 999 + [float('nan')]\n\
        pq.write_table(pa.table({'x': pa.array(x, getattr(pa, sys.argv[2])())}), sys.argv[1], row_group_size=1000)";
    for ty in ["float32", "float64"] {
        let mut command = Command::new("uv");
        command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python", "-c", script]).arg(&file).arg(ty);
        assert!(command.status().unwrap().success());
        for mut engine in filtering_engines() {
            engine.add("t", engine.open(&[&file]).unwrap());
            let values = |sql: &str| -> Vec<String> {
                engine.query(sql).unwrap().rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string()).collect()
            };
            let count = |filter: &str| values(&format!("SELECT count(*) FROM t WHERE {filter}"))[0].parse::<usize>().unwrap();
            assert_eq!([count("x > 100"), count("x >= 100"), count("x <> 3"), count("x < 100")], [1000, 1000, 2750, 2749]);
            // Going by the footer, this is true for all rows.
            assert_eq!(count("x < 1000"), 3749);
            // The row group with the largest number has no NaN, and those with NaN come first and last.
            let sorted = [vec!["nan"; 251], vec!["200.0"; 349]].concat();
            assert_eq!(values("SELECT x FROM t ORDER BY x DESC LIMIT 600"), sorted);
            assert_eq!(values("SELECT x FROM t ORDER BY x DESC")[..600], sorted);
            assert_eq!(values("SELECT max(x) FROM t"), ["nan"]);
            assert_eq!(values("SELECT max(x) FROM t WHERE x <> 3"), ["nan"]);
            assert_eq!(values("SELECT max(x) + min(x) FROM t WHERE x < 200"), ["151.0"]);
            assert_eq!(values("SELECT x FROM t GROUP BY x ORDER BY x"), ["1.0", "2.0", "3.0", "10.0", "50.0", "150.0", "200.0", "nan"]);
            // The keys of another table must not skip them either.
            for (keys, expected) in [(vec![f64::NAN], "251"), (vec![f64::NAN, 50.0], "751"), (vec![50.0, 60.0], "500"), (vec![4.0], "0")] {
                let keys: Vec<i64> = keys.iter().map(|key| key.to_bits() as i64).collect();
                engine.add("keys", MemoryTable::new(vec![("key".into(), MemoryColumn::typed(Type::Float64, &keys))]));
                assert_eq!(engine.query("SELECT count(*) FROM t JOIN keys ON x = key").unwrap().rows.iter().next().unwrap().next().unwrap().unwrap().to_string(), expected);
            }
        }
    }
}

/// Each row group has a dictionary of its own, which can be as large as the one before. If a column has too many different values, a row group goes on without one, and then a batch can have both.
#[test]
fn dictionaries_of_row_groups() {
    let directory = Directory::new("parquet-test-dictionaries");
    let file = directory.0.join("t.parquet");
    let script = "import sys, pyarrow as pa, pyarrow.parquet as pq\n\
        few = lambda name: [f'{name} number {i * 7 % 8} of eight' if i % 11 else None for i in range(5000)]\n\
        many = [f'some number {i % 8}' if i < 1700 else f'other number {i}' for i in range(5000)]\n\
        s = few('first') + few('later') + many + few('third') + few('first')\n\
        table = pa.table({'id': pa.array(range(len(s)), pa.int32()), 's': s})\n\
        pq.write_table(table, sys.argv[1], row_group_size=5000, data_page_size=2000, write_batch_size=100, dictionary_pagesize_limit=5000)";
    let mut command = Command::new("uv");
    command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python", "-c", script]).arg(&file);
    assert!(command.status().unwrap().success());
    let encodings = format!("SELECT string_agg(encodings, ' ' ORDER BY row_group_id) FROM parquet_metadata('{}') WHERE path_in_schema = 's'", file.display());
    let Some(Cell::Text(encodings)) = &expected("", &[encodings])[0][0][0] else { panic!("there are some") };
    assert_eq!(encodings.matches("RLE_DICTIONARY").count(), 5, "{encodings}");
    let queries = [
        "SELECT id, upper(s), s FROM t", "SELECT upper(s), length(upper(s)), count(*), min(id) FROM t GROUP BY 1, 2", "SELECT count(*), sum(id) FROM t WHERE s LIKE '%er number 3%'", "SELECT id, s FROM t WHERE s LIKE '%7%' AND id % 100 = 6",
        // Few rows are left, so a function isn't always worth it for a whole dictionary.
        "SELECT id, reverse(s), length(s) FROM t WHERE id % 1000 IN (3, 11)", "SELECT id, left(upper(s), 7), s FROM t WHERE id BETWEEN 11000 AND 13000 AND id % 3 = 0", "SELECT max(s), min(upper(s)), count(DISTINCT s) FROM t WHERE id < 12000",
        "SELECT id FROM t WHERE upper(s) = 'LATER NUMBER 5 OF EIGHT' OR s = 'other number 14321'",
    ].map(String::from);
    let expected = expected(&format!("CREATE VIEW t AS FROM '{}';\n", file.display()), &queries);
    for threads in [1, 4] {
        let mut engine = make_engine(Options { threads, ..options() });
        engine.add("t", engine.open(&[&file]).unwrap());
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("{query}, {threads} threads"), engine.query(query), expected);
        }
    }
}

/// Writers can also split up the bytes of whole numbers and decimals.
#[test]
fn split_bytes_of_other_types() {
    let directory = Directory::new("parquet-test-split");
    let file = directory.0.join("t.parquet");
    let script = "import sys, decimal, pyarrow as pa, pyarrow.parquet as pq\n\
        rows = range(-5000, 5000)\n\
        decimals = lambda digits: pa.array([None if i % 7 == 0 else decimal.Decimal(i).scaleb(-2) for i in rows], pa.decimal128(digits, 2))\n\
        t = pa.table({'i': pa.array(rows, pa.int32()), 'b': pa.array([i << 40 for i in rows], pa.int64()), 'small': decimals(6), 'large': decimals(18)})\n\
        encodings = {name: 'BYTE_STREAM_SPLIT' for name in t.column_names}\n\
        pq.write_table(t, sys.argv[1], use_dictionary=False, column_encoding=encodings, compression=sys.argv[2], data_page_size=5000, write_batch_size=700)";
    for compression in ["none", "snappy", "gzip", "zstd"] {
        let mut command = Command::new("uv");
        command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python", "-c", script]).arg(&file).arg(compression);
        assert!(command.status().unwrap().success());
        for mut engine in filtering_engines() {
            engine.add("t", engine.open(&[&file]).unwrap());
            // The second one starts early in the third batch, and in the middle of a page that also has rows of the second one.
            for (from, to) in [(-5000, 5000), (-900, 3000), (4999, 5000)] {
                let sql = format!("SELECT i, b, small, large FROM t WHERE i >= {from} AND i < {to} ORDER BY i");
                let decimal = |i: i64| (i % 7 != 0).then(|| Cell::new(runtime::Value::Decimal(i, 2)));
                let expected: Vec<Row> = (from..to).map(|i| vec![Some(Cell::Number(i as i128)), Some(Cell::Number((i as i128) << 40)), decimal(i), decimal(i)]).collect();
                assert!(cells(&engine.query(&sql).unwrap()) == expected, "{sql} with {compression}");
            }
        }
    }
}

/// The smallest and largest values are the same whether they come from the footer or from the rows.
#[test]
fn extremes_from_the_footer() {
    let directory = Directory::new("parquet-test-extremes");
    let path = |number: usize| directory.0.join(format!("t{number}.parquet"));
    // The first file has nulls only in some row groups, the second one only nulls, and the last one no rows.
    let select = |i: &str, rows: usize| format!(
        "SELECT CASE WHEN range > 3000 THEN {i} END::INTEGER AS i, ({i} * 5000000000)::BIGINT AS b, DATE '2020-01-01' + ({i} % 900)::INTEGER AS d, ({i} / 100)::DECIMAL(12, 2) AS m,
         {i} % 2 = 0 AS even, TIMESTAMP '2020-01-01' + INTERVAL ({i}) SECOND AS t, ({i} / 7)::DOUBLE AS f, 'text ' || {i} AS s, range::INTEGER AS n FROM range({rows})"
    );
    let setup: String = [("(range * 7919 % 10007 - 5000)", 10_000), ("NULL::BIGINT", 3000), ("range", 0)].iter().enumerate().map(|(number, (i, rows))| {
        format!("COPY ({}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", select(i, *rows), path(number).display())
    }).collect();
    duckdb(&setup);
    for files in [vec![0], vec![1], vec![2], vec![0, 1], vec![2, 0, 1]] {
        let paths: Vec<_> = files.iter().map(|file| path(*file)).collect();
        let list = paths.iter().map(|path| format!("'{}'", path.display())).collect::<Vec<_>>().join(", ");
        let queries = [
            "SELECT min(i), max(i), count(*), count(i) FROM t",
            "SELECT min(b), max(b), min(d), max(d), min(m), max(m), min(t), max(t) FROM t",
            "SELECT min(even), max(even), count(even) FROM t",
            // Not all of these are in the footer.
            "SELECT min(i), sum(b) FROM t",
            "SELECT max(i), min(s), max(s) FROM t",
            "SELECT max(f), min(f), min(i) FROM t",
            // Row groups that can't have a better value aren't read.
            "SELECT min(s) FROM t",
            "SELECT max(s), min(s) FROM t",
            "SELECT max(s || '!'), min(s) FROM t",
            "SELECT min(i), max(s), max(f) FROM t WHERE n % 3 = 0",
            "SELECT max(b) FROM t WHERE n % 5 = 1 AND i < 4000",
            "SELECT max(s) FROM t WHERE i IS NULL",
            "SELECT max(i), min(i) FROM t WHERE s LIKE '%9'",
            "SELECT max(s), min(s), max(even) FROM t WHERE s > 'text 5' OR i IS NULL",
            "SELECT max(s), min(m) FROM t WHERE n < 0",
            "SELECT max(i) FROM t WHERE i < 100",
            "SELECT max(i), min(i) FROM t HAVING count(*) > 5000",
            "SELECT max(i) - min(i), count(*) * 2 FROM t",
            "SELECT max(i + 1), count(DISTINCT i) FROM t",
            "SELECT max(i) FROM (SELECT * FROM t LIMIT 0) AS t",
            // Only the counts are in the footer, and maybe one of the values.
            "SELECT count(*), max(s) FROM t",
            "SELECT count(i) - count(*), min(s) || max(i), max(f), count(b), max(even), max(s) FROM t",
            "SELECT count(*), max(length(s)), min(i + 1) FROM t",
            "SELECT count(*), min(s) FROM t WHERE n >= 2048",
            "SELECT count(*), min(s) FROM t WHERE n >= 3000",
            "SELECT count(*), min(s), count(i) FROM t WHERE n < 0",
            "SELECT max(s), min(i) FROM t HAVING count(*) > 5000",
            // The footer proves these for all rows of some row groups, and that none passes in others.
            "SELECT min(i), max(i), count(*), count(i) FROM t WHERE n >= 3000",
            "SELECT min(b), count(*) FROM t WHERE n BETWEEN 2048 AND 6143",
            "SELECT count(*), max(d) FROM t WHERE n <> 5000 AND n < 9000",
            "SELECT count(*), max(n) FROM t WHERE n > 4096 AND n <= 8191 AND i IS NOT NULL",
            "SELECT count(*), min(n) FROM t WHERE n = 4096",
            "SELECT count(*), max(n) FROM t WHERE n < 0",
            // Nulls don't pass, and a file may not say that there's a NaN.
            "SELECT count(*), min(n) FROM t WHERE i > -6000",
            "SELECT count(*), min(n) FROM t WHERE i > -6000 AND n > 4096",
            "SELECT count(*), max(n) FROM t WHERE f < 100000",
            "SELECT count(*), max(n) FROM t WHERE NOT even",
            "SELECT max(n) FROM t WHERE n > 100 GROUP BY ()",
            "SELECT count(*), max(i) FROM t GROUP BY GROUPING SETS ((), ())",
        ].map(String::from);
        let expected = expected(&format!("CREATE VIEW t AS SELECT * FROM read_parquet([{list}]);\n"), &queries);
        for enough_known in [0, 5000, usize::MAX] {
            let mut engine = make_engine(Options { threads: 3, enough_known, ..Default::default() });
            engine.add("t", engine.open(&paths).unwrap());
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query} -- {files:?}, {enough_known}"), engine.query(query), expected);
            }
        }
    }
}
