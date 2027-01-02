//! The type `UUID`, compared with DuckDB. What PostgreSQL returns is written here, where it's something else or where DuckDB can't do it.

use super::common::{Cell, Directory, InTime, Random, Row, all_on_disk, check_any_order, duckdb, expected, grouping_engines, make_engine, options, results, sorting_engines};
use compiler::uuid;
use runtime::{ByCode, Engine, GroupOptions, MemoryColumn, MemoryTable, Options, Type, Zone, rows_by_code};
use std::{path::Path, process::Command};

const ID: &str = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";

fn text(engine: &Engine, sql: &str) -> String {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let rows: Vec<String> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join("|")).collect();
    rows.join("\n")
}

#[test]
fn how_they_are_written() {
    let engine = make_engine(Options { time_zone: Zone::utc(), ..options() });
    let large = ID.to_uppercase();
    for (sql, expected) in [
        (format!("'{large}'::UUID, UUID '{large}', CAST('{}' AS UUID), '{{{ID}}}'::UUID", ID.replace('-', "")), [ID; 4].join("|")),
        ("'a0ee-bc99-9c0b-4ef8-bb6d-6bb9-bd38-0a11'::UUID, '{a0eebc99-9c0b4ef8-bb6d6bb9-bd380a11}'::UUID".into(), [ID; 2].join("|")),
        (format!("typeof('{ID}'::UUID), typeof(['{ID}'::UUID]), typeof({{'a': '{ID}'::UUID}}), typeof('{ID}'::UUID::VARCHAR)"), "UUID|UUID[]|STRUCT(a UUID)|VARCHAR".into()),
        (format!("['{ID}'::UUID, NULL], {{'a': '{ID}'::UUID}}, map(['{ID}'::UUID], [1]), ['{ID}'::UUID, NULL]::VARCHAR"), format!("[{ID}, NULL]|{{'a': {ID}}}|{{{ID}=1}}|[{ID}, NULL]")),
        (format!("to_json('{ID}'::UUID), json_object('a', '{ID}'::UUID), to_json(['{ID}'::UUID]), '\"{large}\"'::JSON::UUID, '{{\"a\": \"{large}\"}}'::JSON::STRUCT(a UUID)"), format!("\"{ID}\"|{{\"a\":\"{ID}\"}}|[\"{ID}\"]|{ID}|{{'a': {ID}}}")),
        (format!("'{ID}'::UUID::BLOB, '{ID}'::UUID::BLOB::UUID, X'{}'::UUID", ID.replace('-', "")), format!("\\x{}|{ID}|{ID}", ID.replace('-', ""))),
        // Next to texts.
        (format!("'{ID}'::UUID = '{large}', '{large}' = '{ID}'::UUID, '{ID}'::UUID <> '{{{large}}}', '{ID}'::UUID = upper('{ID}'), '{ID}'::UUID::VARCHAR = '{large}'"), "true|true|false|true|false".into()),
        (format!("'{ID}'::UUID IN ('{large}', NULL), '{ID}'::UUID NOT IN ('{}'), '{ID}'::UUID BETWEEN '{}' AND '{}', '{ID}'::UUID IS DISTINCT FROM '{large}'", uuid::written(&[1; 16]), uuid::written(&[1; 16]), uuid::written(&[255; 16])), "true|true|true|false".into()),
        (format!("'{ID}'::UUID || 'x', 'x' || '{ID}'::UUID, concat('{ID}'::UUID, 1), string_agg('{large}'::UUID, ',')"), format!("{ID}x|x{ID}|{ID}1|{ID}")),
        (format!("coalesce(NULL::UUID, '{large}'), CASE WHEN true THEN '{large}' ELSE '{ID}'::UUID END, greatest('{ID}'::UUID, '{}'), nullif('{ID}'::UUID, '{large}'), ['{large}', '{ID}'::UUID]", uuid::written(&[1; 16])), format!("{ID}|{ID}|{ID}|NULL|[{ID}, {ID}]")),
        (format!("TRY_CAST('{large}' AS UUID), TRY_CAST('x' AS UUID), TRY_CAST(X'00' AS UUID), try('{ID}0'::UUID), NULL::UUID, TRY_CAST('{{\"a\": \"x\"}}'::JSON AS STRUCT(a UUID))"), format!("{ID}|NULL|NULL|NULL|NULL|{{'a': NULL}}")),
        // What's in one, as in PostgreSQL. DuckDB has neither version 1, nor null for all others.
        (format!("uuid_extract_version('{ID}'::UUID), uuid_extract_version('00000000-0000-0000-0000-000000000000'), uuid_extract_version('00000000-0000-4000-0000-000000000000'), uuid_extract_version('ffffffff-ffff-ffff-bfff-ffffffffffff'), typeof(uuid_extract_version('{ID}'))"), "4|NULL|NULL|15|SMALLINT".into()),
        (format!("uuid_extract_timestamp('019b76da-a800-7000-8000-000000000000'::UUID), uuid_extract_timestamp('c232ab00-9414-11ec-b3c8-9f6bdeced846'), uuid_extract_timestamp('{ID}'), uuid_extract_timestamp('ffffffff-ffff-7fff-8000-000000000000'::UUID)"), "2026-01-01 00:00:00+00|2022-02-22 19:22:22+00|NULL|10889-08-02 05:31:50.655+00".into()),
        ("uuid_extract_timestamp(NULL::UUID), uuid_extract_version(NULL::UUID)".into(), "NULL|NULL".into()),
    ] {
        assert_eq!(text(&engine, &format!("SELECT {sql}")), expected, "{sql}");
    }
    let sql = format!("SELECT x, typeof(x) FROM (VALUES ('{large}'::UUID), ('{}'), (NULL)) AS v(x)", uuid::written(&[1; 16]));
    assert_eq!(text(&engine, &sql), format!("{ID}|UUID\n{}|UUID\nNULL|UUID", uuid::written(&[1; 16])));
    assert_eq!(text(&engine, &format!("DESCRIBE SELECT '{ID}'::UUID AS id, uuidv7() AS n")).replace('\n', " "), "id|UUID n|UUID");
}

#[test]
fn what_is_an_error() {
    let mut engine = make_engine(options());
    let texts = MemoryColumn::text(&[Some(ID.to_uppercase()), None, Some("not one".into())]);
    engine.add("t", MemoryTable::new(vec![("s".into(), texts), ("n".into(), MemoryColumn::int64(&[1, 2, 3]))]));
    for (sql, part) in [
        ("SELECT s::UUID FROM t".to_string(), "'not one' to UUID"),
        (format!("SELECT n FROM t WHERE s = '{ID}'::UUID"), "'not one' to UUID"),
        (format!("SELECT n FROM t JOIN (SELECT '{ID}'::UUID AS id) AS u ON s = id"), "'not one' to UUID"),
        (format!("SELECT s FROM t UNION ALL SELECT '{ID}'::UUID"), "'not one' to UUID"),
        (format!("SELECT '{ID}'::UUID = 'x'"), "'x' to UUID"),
        (format!("SELECT '{ID}'::UUID IN ('{ID}', 'x')"), "'x' to UUID"),
        (format!("SELECT '{ID}-'::UUID"), "to UUID"),
        (format!("SELECT ' {ID}'::UUID"), "to UUID"),
        ("SELECT X'0011'::UUID".into(), "a UUID has exactly 16 bytes"),
        (format!("SELECT '{ID}'::UUID LIKE 'a0%'"), "`id::VARCHAR` makes a text of it"),
        (format!("SELECT '{ID}'::UUID ~ 'a0'"), "`id::VARCHAR` makes a text of it"),
        (format!("SELECT upper('{ID}'::UUID)"), "`id::VARCHAR` makes a text of it"),
        ("SELECT replace(uuid(), '-', '')".into(), "`id::VARCHAR` makes a text of it"),
        (format!("SELECT length('{ID}'::UUID)"), "`id::VARCHAR` makes a text of it"),
        (format!("SELECT substring('{ID}'::UUID, 1, 3)"), "`id::VARCHAR` makes a text of it"),
        (format!("SELECT '{ID}'::UUID::BIGINT"), "casting UUID to BIGINT"),
        ("SELECT 1::UUID".into(), "casting INTEGER to UUID"),
        ("SELECT DATE '2024-01-01'::UUID".into(), "casting DATE to UUID"),
        (format!("SELECT '{ID}'::UUID = 1"), "comparing"),
        (format!("SELECT sum('{ID}'::UUID)"), "sum"),
        ("SELECT uuid_extract_version(5)".into(), "that's a INTEGER, and not a UUID"),
        ("SELECT uuid_extract_version(s) FROM t".into(), "that's a VARCHAR, and not a UUID"),
    ] {
        let error = engine.query(&sql).err().unwrap_or_else(|| panic!("{sql} doesn't fail")).to_string();
        assert!(error.contains(part), "{sql}: {error}");
    }
    assert_eq!(text(&engine, "SELECT TRY_CAST(s AS UUID), n FROM t"), format!("{ID}|1\nNULL|2\nNULL|3"));
    assert_eq!(text(&engine, &format!("SELECT n FROM t WHERE n < 3 AND s = '{ID}'::UUID")), "1");
}

/// Many are there several times, and many of them start with the same bytes, or end with them.
fn random_ids(random: &mut Random, count: usize) -> Vec<Option<[u8; 16]>> {
    let mut all: Vec<[u8; 16]> = vec![[0; 16], [255; 16], [127; 16], [128; 16]];
    for _ in 0..count / 3 {
        let mut id: [u8; 16] = if random.below(3) == 0 { all[random.below(all.len())] } else { std::array::from_fn(|_| random.below(256) as u8) };
        id[*random.pick(&[0, 3, 4, 7, 8, 11, 12, 15])] = random.below(256) as u8;
        all.push(id);
    }
    (0..count).map(|_| (random.below(12) > 0).then(|| all[random.below(all.len())])).collect()
}

/// `a` and `b` are UUIDs, and `n` is the number of the row. The same table for DuckDB comes as a statement.
fn table(random: &mut Random, rows: usize) -> (MemoryTable, String) {
    let columns = [random_ids(random, rows), random_ids(random, rows)];
    // So that there are pairs.
    let [a, b] = [columns[0].clone(), columns[1].iter().enumerate().map(|(row, id)| if row % 3 == 0 { columns[0][rows - 1 - row] } else { *id }).collect::<Vec<_>>()];
    let written = |id: &Option<[u8; 16]>| id.map_or("NULL".into(), |id| format!("'{}'", uuid::written(&id)));
    let values: Vec<String> = a.iter().zip(&b).enumerate().map(|(row, (a, b))| format!("({row}, {}, {})", written(a), written(b))).collect();
    let numbers: Vec<i64> = (0..rows as i64).collect();
    let table = MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&numbers)), ("a".into(), MemoryColumn::text_as(Type::Uuid, &a)), ("b".into(), MemoryColumn::text_as(Type::Uuid, &b))]);
    (table, format!("CREATE TABLE t (n BIGINT, a UUID, b UUID);\nINSERT INTO t VALUES {};\n", values.join(", ")))
}

fn engines() -> Vec<(String, InTime)> {
    let mut all: Vec<(String, InTime)> = grouping_engines().into_iter().chain(sorting_engines()).map(|(name, engine)| (name.to_string(), engine)).collect();
    all.push(("joins on disk".into(), make_engine(Options { spill: all_on_disk(1 << 20), ..options() }).into()));
    all
}

#[test]
fn the_same_as_in_duckdb() {
    let make = || table(&mut Random(1), 900);
    let (_, setup) = make();
    let queries: Vec<String> = [
        "SELECT * FROM t",
        "SELECT n, a = b, a < b, a >= b, a IS DISTINCT FROM b, a IS NULL, a::VARCHAR, a || b, hex(a::BLOB), a::VARCHAR::UUID = a FROM t",
        "SELECT n, coalesce(a, b), nullif(a, b), greatest(a, b), least(a, b), CASE WHEN n % 2 = 0 THEN a ELSE b END, if(n % 3 = 0, a, NULL) FROM t",
        "SELECT n, [a, b], [b, a][1], list_contains([a, b], a), list_sort([a, b]), {'a': a, 'b': b}, [a] < [b], row(a, n) < row(b, n) FROM t",
        "SELECT n FROM t WHERE a > '80000000-0000-0000-0000-000000000000' AND b <= 'FFFFFFFF-0000-0000-0000-000000000000'",
        "SELECT n FROM t WHERE a = '7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f' OR b IN ('00000000-0000-0000-0000-000000000000', '{ffffffff-ffff-ffff-ffff-ffffffffffff}')",
        // Groups.
        "SELECT a, count(*), sum(n), min(b), max(b), count(DISTINCT b) FROM t GROUP BY a",
        "SELECT a, b, count(*) FROM t GROUP BY a, b", "SELECT a, n % 3, count(*) FROM t GROUP BY ALL", "SELECT DISTINCT a FROM t", "SELECT DISTINCT b, n % 2 FROM t",
        "SELECT min(a), max(a), count(DISTINCT a), count(a) FROM t", "SELECT n % 5, min(a), max(b), count(DISTINCT a) FROM t GROUP BY n % 5",
        "SELECT n % 5, arg_max(a, n), first(b ORDER BY n), list(a ORDER BY n), string_agg(a, ',' ORDER BY n) FROM t GROUP BY n % 5",
        "SELECT a, n % 2, count(*) FROM t GROUP BY ROLLUP (a, n % 2)", "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) > 1 ORDER BY a LIMIT 20", "SELECT quantile_disc(a, 0.5), mode(a) FROM t WHERE a = (SELECT max(a) FROM t)",
        "SELECT a::VARCHAR, count(*) FROM t GROUP BY a", "SELECT substring(a::VARCHAR, 1, 2), count(*), min(a) FROM t GROUP BY 1",
        "SELECT a, count(*) FROM t GROUP BY a HAVING a > '80000000-0000-0000-0000-000000000000' OR count(*) > 1", "SELECT n % 3, a FROM t GROUP BY 1, 2 ORDER BY a DESC, 1 LIMIT 40 OFFSET 3", "SELECT b, count(*), min(a) FROM (SELECT DISTINCT a, b FROM t) GROUP BY b",
        "SELECT c, count(*), max(a) FROM (SELECT a, count(*) AS c FROM t GROUP BY a) GROUP BY c", "SELECT a, string_agg(n, ',' ORDER BY n DESC), median(n), count(*) FILTER (WHERE b > a) FROM t GROUP BY a", "SELECT upper(a::VARCHAR)::UUID AS x, count(*) FROM t GROUP BY x ORDER BY x LIMIT 30",
        "SELECT DISTINCT ON (a) a, b, n FROM t ORDER BY a, n", "SELECT b, n + 1, [a] FROM t ORDER BY a DESC NULLS LAST, b, n LIMIT 25", "SELECT count(*), max(r) FROM (SELECT a, rank() OVER (ORDER BY count(*) DESC) AS r FROM t GROUP BY a)", "SELECT a IS NULL, a = '00000000-0000-0000-0000-000000000000', count(*) FROM t GROUP BY a",
        // Sorted rows come in any order here, so there are numbers for their places.
        "SELECT a, n, row_number() OVER (ORDER BY a, n), rank() OVER (ORDER BY a DESC NULLS FIRST), lag(b) OVER (ORDER BY a, n) FROM t",
        "SELECT n, count(*) OVER (PARTITION BY a), sum(n) OVER (PARTITION BY a ORDER BY b, n), first_value(b) OVER (PARTITION BY a ORDER BY n), max(b) OVER (PARTITION BY n % 7) FROM t",
        "SELECT a, b, n FROM t ORDER BY a, b DESC, n LIMIT 70 OFFSET 11", "SELECT a, n FROM t ORDER BY a DESC NULLS LAST, n LIMIT 50", "SELECT n FROM t ORDER BY b NULLS FIRST, n LIMIT 200",
        "SELECT * FROM t QUALIFY row_number() OVER (PARTITION BY a ORDER BY b DESC, n) = 1",
        // Joins.
        "SELECT count(*), sum(t.n), sum(u.n) FROM t JOIN t AS u ON t.a = u.b", "SELECT t.n, t.a, u.b, u.n FROM t JOIN t AS u ON t.a = u.b AND t.n % 3 = u.n % 3", "SELECT t.n, u.n, u.a FROM t LEFT JOIN t AS u ON t.a = u.b AND u.n % 3 = 0",
        "SELECT t.n, u.n FROM t FULL JOIN t AS u ON t.a = u.b AND t.n % 5 = u.n % 5", "SELECT count(*), min(u.n) FROM t JOIN t AS u ON t.a = u.a AND t.b = u.b", "SELECT count(*) FROM t JOIN t AS u ON t.a < u.b AND t.n % 11 = u.n % 11",
        "SELECT n FROM t WHERE a IN (SELECT b FROM t WHERE n < 300)", "SELECT n FROM t WHERE NOT EXISTS (SELECT 1 FROM t AS u WHERE u.b = t.a)", "SELECT n, (SELECT max(u.b) FROM t AS u WHERE u.a = t.b) FROM t",
        "SELECT count(*), sum(t.n) FROM t JOIN (SELECT b::VARCHAR AS s FROM t WHERE b IS NOT NULL) AS u ON t.a = s", "SELECT count(*) FROM t JOIN (SELECT upper(b::VARCHAR) AS s FROM t) AS u ON t.a = s::UUID",
        // Sets.
        "SELECT a FROM t UNION SELECT b FROM t", "SELECT a FROM t INTERSECT SELECT b FROM t", "SELECT a, n % 2 FROM t EXCEPT SELECT b, n % 2 FROM t", "SELECT a FROM t UNION ALL SELECT b::VARCHAR FROM t",
        "SELECT x, count(*) FROM (SELECT unnest([a, b]) AS x FROM t) GROUP BY x", "SELECT typeof(a), typeof([a]), typeof({'a': a}), typeof(a || ''), typeof(min(a)) FROM t GROUP BY ALL",
        "WITH RECURSIVE r AS (SELECT a AS x, 0 AS step FROM t WHERE n = 5 UNION SELECT b, step + 1 FROM r JOIN t ON a = x WHERE step < 3) SELECT x, step FROM r",
    ].map(String::from).to_vec();
    let of_duckdb: Vec<Vec<Row>> = queries.iter().zip(results(&setup, &queries)).map(|(query, rows)| rows.unwrap_or_else(|error| panic!("{query}: {error}"))).collect();
    for (name, mut engine) in engines() {
        engine.add("t", make().0);
        for (query, expected) in queries.iter().zip(&of_duckdb) {
            check_any_order(&format!("{name}: {query}"), &engine.query(query).unwrap_or_else(|error| panic!("{name}: {query}: {error}")), expected);
            // The same from a temporary table.
            if name == "joins on disk" {
                let sql = format!("CREATE TEMP TABLE u AS SELECT * FROM t; {}", query.replace("FROM t", "FROM u").replace("JOIN t", "JOIN u AS t").replace("u AS t AS u", "u AS u"));
                if !query.contains("AS u") && !query.contains("t.") {
                    check_any_order(&sql, &engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected);
                }
            }
        }
    }
}

/// Hash tables and sorting only see both halves, and the values of a dictionary are still found by their codes.
#[test]
fn halves_as_keys() {
    let directory = Directory::new("halves-of-uuids");
    let root = directory.0.display().to_string();
    let (table, _) = table(&mut Random(3), 3000);
    let mut engine = make_engine(Options { record: true, groups: GroupOptions { by_code: ByCode::Always, ..Default::default() }, ..options() });
    engine.add("t", table);
    let splits = |sql: &str| {
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.record.iter().any(|note| note.text.contains("has halves of UUIDs as its keys"))
    };
    for sql in ["SELECT a, count(*) FROM t GROUP BY a", "SELECT DISTINCT a, n % 2 FROM t", "SELECT n FROM t ORDER BY a", "SELECT a, b FROM t ORDER BY a LIMIT 5", "SELECT a, sum(n) AS s FROM t GROUP BY a ORDER BY s LIMIT 5"] {
        assert!(splits(sql), "{sql}");
    }
    // The bytes have to come along anyway, or conditions come from the keys.
    for sql in ["SELECT a FROM t ORDER BY a", "SELECT t.n FROM t JOIN t AS u ON t.a = u.b", "SELECT a::VARCHAR AS s, count(*) FROM t GROUP BY s"] {
        assert!(!splits(sql), "{sql}");
    }
    engine.query(&format!("COPY (SELECT ('00000000-0000-0000-0000-00000000000' || i % 7)::UUID AS id, i FROM range(50000) AS r(i)) TO '{root}/few.parquet'")).unwrap();
    let before = rows_by_code();
    let result = text(&engine, &format!("SELECT id, count(*), sum(i) FROM '{root}/few.parquet' GROUP BY id ORDER BY sum(i) LIMIT 2"));
    assert_eq!(result, "00000000-0000-0000-0000-000000000006|7142|178546429\n00000000-0000-0000-0000-000000000000|7143|178553571");
    assert!(rows_by_code() >= before + 40_000);
}

#[test]
fn in_files() {
    let directory = Directory::new("uuids-in-files");
    let root = directory.0.display().to_string();
    let (table, _) = table(&mut Random(2), 5000);
    let mut engine = make_engine(options());
    engine.add("t", table);
    let select = "SELECT n, a, b, CASE WHEN n % 4 = 0 THEN b END AS few, [a, b] AS l, {'u': a, 'n': n} AS s, map([coalesce(a, b, '00000000-0000-0000-0000-000000000000')], [b]) AS m, a::VARCHAR AS t FROM t";
    engine.query(&format!("COPY ({select}) TO '{root}/ours.parquet' (ROW_GROUP_SIZE 2048)")).unwrap();
    // A file with arrays also says what Arrow's types are.
    engine.query(&format!("COPY (SELECT a, [a] AS l, [1, 2]::FLOAT[2] AS v FROM t ORDER BY n) TO '{root}/with_arrays.parquet'")).unwrap();
    engine.query(&format!("COPY (SELECT n, a, b FROM t) TO '{root}/ours.csv'")).unwrap();
    engine.query(&format!("COPY (SELECT n, a, b, [a] AS l FROM t) TO '{root}/ours.json'")).unwrap();
    duckdb(&format!("COPY (FROM '{root}/ours.parquet') TO '{root}/duckdb.parquet' (ROW_GROUP_SIZE 2048)"));
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/queries/pyarrow_read_uuids.py");
    let output = Command::new("uv").args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python"]).arg(python).arg(&directory.0).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let output = String::from_utf8(output.stdout).unwrap();
    for expected in ["ours.a: extension<arrow.uuid>", "ours.l: list<element: extension<arrow.uuid>>", "with_arrays.a: extension<arrow.uuid>", "with_arrays.v: fixed_size_list<element: float>[2]"] {
        assert!(output.contains(expected), "{expected}: {output}");
    }

    let types = "typeof(a), typeof(l), typeof(s), typeof(m), typeof(t)";
    let queries: Vec<String> = [
        &format!("SELECT {types} FROM f LIMIT 1")[..], "SELECT n, a, b, few, l, s, m, t FROM f", "SELECT a, count(*), max(few) FROM f GROUP BY a", "SELECT count(*), sum(f.n) FROM f JOIN f AS g ON f.a = g.b",
        "SELECT n FROM f WHERE a = (SELECT b FROM f WHERE n = 4998)", "SELECT min(a), max(a), min(b), max(few) FROM f", "SELECT count(*) FROM f WHERE a::VARCHAR = t", "SELECT n, a FROM f ORDER BY a, n LIMIT 30",
    ].map(String::from).to_vec();
    let of = |file: &str, sql: &str| format!("WITH f AS (SELECT * FROM '{root}/{file}.parquet') {sql}");
    let of_duckdb = expected("", &queries.iter().map(|sql| of("ours", sql)).collect::<Vec<_>>());
    assert_eq!(of_duckdb[0][0][0], Some(Cell::Text("UUID".into())));
    for file in ["ours", "duckdb", "pyarrow"] {
        for (sql, expected) in queries.iter().zip(&of_duckdb) {
            let sql = of(file, sql);
            check_any_order(&sql, &engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected);
        }
    }
    // The constant is in each row group, going by the smallest and largest one.
    let result = engine.query(&format!("SELECT n FROM '{root}/ours.parquet' WHERE a = '12345678-1234-1234-1234-123456789abc'")).unwrap();
    assert_eq!(result.rows.len(), 0);

    // Lines only have texts, so they stay some, unless the query says otherwise.
    for (file, read) in [("ours.csv", "read_csv"), ("ours.json", "read_json")] {
        assert_eq!(text(&engine, &format!("SELECT typeof(a) FROM '{root}/{file}' LIMIT 1")), "VARCHAR", "{file}");
        let same = |from: &str, condition: &str| text(&engine, &format!("SELECT count(*), sum(f.n) FROM {from} AS f JOIN t ON f.n = t.n WHERE {condition}"));
        assert_eq!(same(&format!("'{root}/{file}'"), "f.a::UUID IS NOT DISTINCT FROM t.a AND f.b::UUID IS NOT DISTINCT FROM t.b"), "5000|12497500", "{file}");
        let typed = format!("{read}('{root}/{file}', columns = {{'n': 'BIGINT', 'a': 'UUID', 'b': 'UUID'}})");
        assert_eq!(same(&typed, "f.a IS NOT DISTINCT FROM t.a AND f.b IS NOT DISTINCT FROM t.b"), "5000|12497500", "{file}");
    }
    // Of two files with other types, the first one counts, and with `union_by_name`, it's what can have both.
    engine.query(&format!("COPY (SELECT upper(a::VARCHAR) AS a FROM t) TO '{root}/texts.parquet'")).unwrap();
    for (files, option, expected) in [(["ours", "texts"], "", "UUID|10000"), (["texts", "ours"], "", "VARCHAR|10000"), (["ours", "texts"], ", union_by_name = true", "VARCHAR|10000")] {
        let sql = format!("SELECT typeof(a), count(*) FROM read_parquet(['{root}/{}.parquet', '{root}/{}.parquet']{option}) GROUP BY ALL", files[0], files[1]);
        assert_eq!(text(&engine, &sql), expected, "{sql}");
    }
}
