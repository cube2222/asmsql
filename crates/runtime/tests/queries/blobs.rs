//! Bytes, as the type `BLOB`. They're stored like texts, so most of this is about queries that have to give the same for both, whatever the bytes are.

use crate::common::make_engine;
use super::common::{Cell, Directory, InTime, Random, Row, all_on_disk, cells, check_any_order, grouping_engines, options, results, sorting_engines};
use compiler::Type;
use runtime::{Engine, MemoryColumn, MemoryTable, Options};

/// Many rows have the same bytes, or nearly. There are zeros at any place, bytes that aren't UTF-8, and empty ones.
fn random_bytes(random: &mut Random) -> Vec<Vec<u8>> {
    let mut all: Vec<Vec<u8>> = vec![vec![], vec![0], vec![0, 0], vec![0xff], b"\\x41".to_vec(), b"A".to_vec(), vec![0; 13], [&[0; 12][..], &[1]].concat()];
    for _ in 0..150 {
        let mut bytes = if random.below(3) == 0 { all[random.below(all.len())].clone() } else { (0..random.below(30)).map(|_| *random.pick(&[0, 1, 0x7f, 0x80, 0xff, b'a', b'\\'])).collect() };
        match random.below(3) {
            0 => bytes.push(*random.pick(&[0, 0xff])),
            1 => _ = bytes.pop(),
            _ => {}
        }
        all.push(bytes);
    }
    all
}

/// `b` and `s` have the same bytes, once as a `BLOB` and once as a text.
fn table(rows: usize, all: &[Vec<u8>], random: &mut Random) -> MemoryTable {
    let values: Vec<Option<&Vec<u8>>> = (0..rows).map(|_| (random.below(10) > 0).then(|| &all[random.below(all.len())])).collect();
    let numbers: Vec<i64> = (0..rows as i64).collect();
    MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&numbers)), ("b".into(), MemoryColumn::text_as(Type::Blob, &values)), ("s".into(), MemoryColumn::text_as(Type::Text, &values))])
}

fn engines() -> Vec<(String, InTime)> {
    let mut all: Vec<(String, InTime)> = grouping_engines().into_iter().chain(sorting_engines()).map(|(name, engine)| (name.to_string(), engine)).collect();
    all.push(("joins on disk".into(), make_engine(Options { spill: all_on_disk(1 << 20), ..options() }).into()));
    all
}

/// With `x` for either column.
#[test]
fn the_same_as_for_texts() {
    let queries = [
        // Groups.
        "SELECT encode(x, 'hex'), count(*), sum(n) FROM t GROUP BY x",
        "SELECT encode(x, 'hex'), n % 3, count(*), min(n) FROM t GROUP BY x, n % 3",
        "SELECT DISTINCT encode(x, 'hex') FROM t",
        "SELECT n % 10, count(DISTINCT x), encode(min(x), 'hex'), encode(max(x), 'hex'), count(x) FROM t GROUP BY n % 10",
        "SELECT encode(min(x), 'hex'), encode(max(x), 'hex'), count(DISTINCT x), approx_count_distinct(x) FROM t",
        "SELECT n % 5, encode(arg_max(x, n), 'hex'), encode(first(x ORDER BY n), 'hex'), max(octet_length(mode(x))) OVER () > 0 FROM t WHERE x IS NOT NULL GROUP BY n % 5",
        "SELECT n % 5, encode(string_agg(x, ',' ORDER BY n), 'hex') FROM t GROUP BY n % 5",
        "SELECT encode(x, 'hex'), n % 2, count(*) FROM t GROUP BY ROLLUP (x, n % 2)",
        "SELECT encode(quantile_disc(x, 0.5), 'hex') FROM t",
        // Sorting.
        "SELECT encode(x, 'hex'), n FROM t ORDER BY x, n",
        "SELECT encode(x, 'hex'), n FROM t ORDER BY x DESC NULLS FIRST, n DESC",
        "SELECT encode(x, 'hex'), n FROM t ORDER BY x, n LIMIT 30 OFFSET 7",
        "SELECT encode(x, 'hex'), n FROM t ORDER BY n % 7, x DESC, n LIMIT 100",
        "SELECT encode(x, 'hex'), count(*) FROM t GROUP BY x ORDER BY x LIMIT 20",
        // Joins.
        "SELECT count(*), sum(t.n), sum(u.n) FROM t JOIN u ON t.x = u.x",
        "SELECT t.n, encode(u.x, 'hex'), u.n FROM t LEFT JOIN u ON t.x = u.x AND u.n % 3 = 0",
        "SELECT count(*), count(t.x), count(u.x) FROM t FULL JOIN u ON t.x = u.x AND t.n % 5 = u.n % 5",
        "SELECT count(*), sum(t.n) FROM t JOIN u ON t.x < u.x AND t.n % 11 = u.n % 11",
        "SELECT t.n FROM t WHERE t.x IN (SELECT x FROM u WHERE n < 20)",
        "SELECT t.n FROM t WHERE NOT EXISTS (SELECT * FROM u WHERE u.x = t.x)",
        "SELECT count(*) FROM t JOIN u ON t.x IS NOT DISTINCT FROM u.x",
        "SELECT t.n, encode(u.x, 'hex') FROM t ASOF LEFT JOIN u ON t.x = u.x AND t.n >= u.n",
        // One after the other.
        "SELECT encode(x, 'hex') FROM t UNION SELECT encode(x, 'hex') FROM u",
        "SELECT encode(x, 'hex') FROM (SELECT x FROM t INTERSECT SELECT x FROM u)",
        "SELECT encode(x, 'hex'), n FROM (SELECT x, n % 4 AS n FROM t EXCEPT SELECT x, n % 4 FROM u)",
        // Windows.
        "SELECT n, encode(lag(x) OVER (ORDER BY n), 'hex'), rank() OVER (ORDER BY x), encode(first_value(x) OVER (PARTITION BY n % 4 ORDER BY x, n), 'hex') FROM t",
        "SELECT n, encode(max(x) OVER (ORDER BY n ROWS 3 PRECEDING), 'hex'), count(DISTINCT x) OVER (PARTITION BY n % 9) FROM t",
        "SELECT n FROM t QUALIFY row_number() OVER (PARTITION BY x ORDER BY n) = 1",
        // Conditions.
        "SELECT n FROM t WHERE x = (SELECT max(x) FROM t WHERE n > 3)",
        "SELECT n FROM t WHERE x > (SELECT quantile_disc(x, 0.3) FROM u) AND x <= (SELECT max(x) FROM t)",
        "SELECT n FROM t WHERE x IS DISTINCT FROM (SELECT min(x) FROM t)",
        // Functions.
        "SELECT n, octet_length(x), bit_length(x), md5(x), sha256(x), sha1(x), hash(x), to_base64(x), hex(x) FROM t",
        "SELECT n, encode(x || x, 'hex'), encode(coalesce(x, (SELECT min(x) FROM u)), 'hex'), encode(CASE WHEN n % 2 = 0 THEN x END, 'hex') FROM t",
        "SELECT t.n, encode(greatest(t.x, u.x), 'hex'), encode(least(t.x, u.x), 'hex'), encode(nullif(t.x, u.x), 'hex') FROM t JOIN u ON t.n = u.n",
        // Lists, structs and maps.
        "SELECT n % 7, list_transform(list_sort(array_agg(x)), lambda v: encode(v, 'hex')), list_distinct(array_agg(x)) = list_distinct(array_agg(x ORDER BY n)) FROM t GROUP BY n % 7",
        "SELECT n, [x, NULL, x] = [x, NULL, x], list_contains([x], x), encode([x, x][2], 'hex'), len([x] || [x, x]) FROM t",
        "SELECT l.n, encode(v, 'hex') FROM (SELECT n % 6 AS n, array_agg(x) AS a FROM t GROUP BY n % 6) AS l, unnest(l.a) AS u(v)",
        "SELECT encode((r).a, 'hex'), count(*) FROM (SELECT {'a': x, 'b': n % 2} AS r FROM t) GROUP BY r",
        "SELECT n, encode(map([n], [x])[n], 'hex') FROM t",
        "SELECT count(*) FROM t JOIN u ON (t.x, t.n % 3) = (u.x, u.n % 3)",
        // Stored somewhere.
        "WITH RECURSIVE r AS (SELECT x, 1 AS i FROM t WHERE n < 5 UNION ALL SELECT x || x, i + 1 FROM r WHERE i < 4) SELECT encode(x, 'hex'), i FROM r",
        "CREATE TEMP TABLE kept AS SELECT x, count(*) AS c FROM t GROUP BY x; SELECT encode(x, 'hex'), c, n FROM kept JOIN u USING (x)",
    ];
    for seed in 0..2 {
        let mut random = Random(seed);
        let all = random_bytes(&mut random);
        for (name, mut engine) in engines() {
            engine.add("t", table(700, &all, &mut random));
            engine.add("u", table(400, &all, &mut random));
            for query in queries {
                let of = |column: &str| {
                    let words = query.split_inclusive(|c: char| !c.is_ascii_alphanumeric() && c != '_');
                    let sql: String = words.map(|word| if word.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_') == "x" { word.replacen('x', column, 1) } else { word.into() }).collect();
                    let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
                    let mut rows = cells(&result);
                    // The order within a window function isn't the one of the rows.
                    if !query.contains("t ORDER BY x") && !query.contains("GROUP BY x ORDER BY x") {
                        rows.sort();
                    }
                    (sql, rows)
                };
                let ((_, texts), (sql, bytes)) = (of("s"), of("b"));
                let first = bytes.iter().zip(&texts).position(|(a, b)| a != b);
                assert!(bytes.len() == texts.len() && first.is_none(), "{name}, seed {seed}: {sql}: {} rows instead of {}, and the first other one is {first:?}", bytes.len(), texts.len());
                assert!(!bytes.is_empty(), "{sql} has no rows");
            }
        }
    }
}

fn text(engine: &Engine, sql: &str) -> String {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let rows: Vec<String> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join("|")).collect();
    rows.join("\n")
}

#[test]
fn how_bytes_are_written() {
    let engine = make_engine(options());
    for (sql, expected) in [
        (r"'\x00ff'::BLOB, '\x00FF'::BYTEA, '\x00\xff'::BINARY, 'a'::VARBINARY, BLOB '\x41', X'00fF', X'', '\x'::BYTES", r"\x00ff|\x00ff|\x00ff|\x61|\x41|\x00ff|\x|\x"),
        (r"'aü'::BLOB, 'C:\\temp\101\x41'::BLOB, ''::BLOB, ' a '::BLOB", r"\x61c3bc|\x433a5c74656d704141|\x|\x206120"),
        (r"typeof(X'41'), typeof([X'41']), typeof(unhex('41')), typeof(decode('41', 'hex')), typeof(from_base64('QQ==')), typeof(encode('a')), typeof(sha256('a'))", "BLOB|BLOB[]|BLOB|BLOB|BLOB|BLOB|VARCHAR"),
        (r"X'00ff'::VARCHAR, X'00ff'::VARCHAR::BLOB = X'00ff', concat(X'41', 'b', X''), [X'41', NULL, X'']::VARCHAR, {'a': X'41', 'b': 'x'}::VARCHAR", r"\x00ff|true|\x41b\x|[\x41, NULL, \x]|{'a': \x41, 'b': x}"),
        (r"[X'41', NULL, X''], {'a': X'41', 'b': 'x'}, map([X'41'], [X'42'])", r"[\x41, NULL, \x]|{'a': \x41, 'b': x}|{\x41=\x42}"),
        (r"to_json(X'00ff'), json_object('a', X'41'), to_json([X'41']), to_json({'a': X'41'})", r#""\\x00ff"|{"a":"\\x41"}|["\\x41"]|{"a":"\\x41"}"#),
        // Together with texts.
        (r"X'41' = '\x41', 'A' = X'41', X'41' <> 'B', X'41' IN ('\x42', 'A'), X'41' IN (X'42', NULL), X'41' BETWEEN '\x40' AND 'B', X'41' IS DISTINCT FROM 'A'", "true|true|true|true|NULL|true|false"),
        (r"X'41' || 'b', 'a' || X'42', X'41' || X'42', X'41' || NULL, coalesce(NULL, X'41', 'b'), CASE WHEN true THEN 'b' ELSE X'41' END, [X'41', 'b'], greatest(X'41', 'b')", r"\x4162|\x6142|\x4142|NULL|\x41|\x62|[\x41, \x62]|\x62"),
        // Functions.
        ("length(X'00ff41'), octet_length(X''), bit_length(X'00ff41'), hex(X'00ff'), encode(X'00ff', 'hex'), to_base64(X'00ff41'), md5(X''), length('aü'::BLOB)", "3|0|24|00FF|00ff|AP9B|d41d8cd98f00b204e9800998ecf8427e|3"),
        (r"substring(X'00ff41', 2, 1), substring(X'00ff41' FROM 2), substr(X'00ff41', -1), substring(X'00ff41', 0, 2), substring(X'00ff41', -5, 3), substring(X'00ff41', 9), substring(X'c3bc', 1, 1)", r"\xff|\xff41|\x41|\x00|\x00|\x|\xc3"),
        (r"decode(X'41c3bc'), convert_from('\x41', 'UTF8'), encode('aü'), convert_to('C:\temp', 'utf-8'), decode(X''), decode(encode('x')) = 'x', decode(X'4100') = 'A'", r"Aü|A|\x61c3bc|\x433a5c74656d70||true|false"),
        (r"try(decode(X'ff')), try(decode(X'41')), TRY_CAST('\xzz' AS BLOB), TRY_CAST('\x41' AS BLOB), try('C:\temp'::BLOB)", r"NULL|A|NULL|\x41|NULL"),
        ("encode(sha256('a'), 'hex') = sha256('a'), encode(decode('AP9B', 'base64'), 'hex'), unhex('00FF')", r"true|00ff41|\x00ff"),
    ] {
        assert_eq!(text(&engine, &format!("SELECT {sql}")), expected, "{sql}");
    }
    let sql = r"SELECT x, typeof(x) FROM (VALUES (X'41'), ('b'), (NULL)) AS v(x)";
    assert_eq!(text(&engine, sql), "\\x41|BLOB\n\\x62|BLOB\nNULL|BLOB");
    let sql = r"SELECT x FROM (SELECT X'41' AS x UNION ALL SELECT '\x00') ORDER BY x";
    assert_eq!(text(&engine, sql), "\\x00\n\\x41");
    let sql = r"SELECT string_agg(x, ',' ORDER BY x), string_agg(x, X'00' ORDER BY x DESC), min(x), typeof(string_agg(x, '')) FROM (VALUES (X'41'), (X'ff')) AS v(x)";
    assert_eq!(text(&engine, sql), r"\x412cff|\xff0041|\x41|BLOB");
}

/// Texts become bytes by themselves next to some, so the error has to say which one it is, and what else is possible.
#[test]
fn texts_that_are_no_bytes() {
    let mut engine = make_engine(options());
    let texts = |values: &[&str]| MemoryColumn::text(&values.iter().map(|value| Some(value.to_string())).collect::<Vec<_>>());
    engine.add("t", MemoryTable::new(vec![("s".into(), texts(&["a", r"C:\temp", r"\x41"])), ("good".into(), texts(&["a", r"C:\\temp", r"\x41"]))]));
    let hint = "to BLOB. `convert_to(s, 'UTF8')` takes a text as it is. `TRY_CAST` would give null instead";
    for sql in [
        "SELECT s::BLOB FROM t",
        "SELECT count(*) FROM t WHERE s = X'41'",
        "SELECT count(*) FROM t JOIN (SELECT encode(good) AS b FROM t) AS u ON t.s = u.b",
        "SELECT s FROM t UNION ALL SELECT X'41'",
        "SELECT coalesce(s, X'41') FROM t",
        r"SELECT 'C:\temp'::BLOB",
        r"SELECT X'41' = 'C:\temp'",
        r"SELECT X'41' IN ('A', 'C:\temp')",
    ] {
        let error = engine.query(sql).err().unwrap_or_else(|| panic!("{sql} doesn't fail")).to_string();
        assert!(error.contains(&format!(r"'C:\temp' {hint}")), "{sql}: {error}");
    }
    assert_eq!(text(&engine, "SELECT convert_to(s, 'UTF8'), TRY_CAST(s AS BLOB), good::BLOB FROM t"), "\\x61|\\x61|\\x61\n\\x433a5c74656d70|NULL|\\x433a5c74656d70\n\\x5c783431|\\x41|\\x41");
    assert_eq!(text(&engine, "SELECT count(*) FROM t WHERE good = X'41' OR good::BLOB = 'a'"), "2");

    // Everything else isn't for bytes, and says what to do instead.
    for (sql, part) in [
        ("upper(X'41')", "`decode(b)` makes a text of it"),
        ("X'41' LIKE 'A%'", "`decode(b)` makes a text of it"),
        ("trim(X'41')", "`decode(b)` makes a text of it"),
        ("X'41' ~ 'A'", "`decode(b)` makes a text of it"),
        ("X'41'::INTEGER", "casting BLOB to INTEGER"),
        ("X'41'::DATE", "casting BLOB to DATE"),
        ("X'41'::JSON", "casting BLOB to JSON"),
        ("5::BLOB", "casting INTEGER to BLOB"),
        ("'{}'::JSON::BLOB", "casting JSON to BLOB"),
        ("decode(X'41ff')", "aren't valid UTF-8"),
        ("decode(5)", "is a INTEGER, and not a BLOB"),
        ("X'4'", "pairs of hexadecimal digits"),
        ("'a'::BINARY(5)", "the type BINARY(5)"),
        ("sum(X'41')", "sum"),
        ("X'41' = 5", "comparing"),
    ] {
        let error = engine.query(&format!("SELECT {sql}")).err().unwrap_or_else(|| panic!("{sql} doesn't fail")).to_string();
        assert!(error.contains(part), "{sql}: {error}");
    }
}

/// With `hex` around all bytes, because DuckDB prints them in another way.
#[test]
fn the_same_as_in_duckdb() {
    let mut random = Random(3);
    let all = random_bytes(&mut random);
    let rows: Vec<[Option<Vec<u8>>; 2]> = (0..300).map(|_| [(); 2].map(|()| (random.below(8) > 0).then(|| all[random.below(all.len())].clone()))).collect();
    let mut engine = make_engine(options());
    let column = |number: usize| MemoryColumn::text_as(Type::Blob, &rows.iter().map(|row| row[number].clone()).collect::<Vec<_>>());
    let numbers: Vec<i64> = (0..rows.len() as i64).collect();
    engine.add("t", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&numbers)), ("b".into(), column(0)), ("c".into(), column(1))]));
    let digits = |bytes: &Option<Vec<u8>>| bytes.as_ref().map_or("NULL".into(), |bytes| format!("unhex('{}')", bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>()));
    let values: Vec<String> = rows.iter().enumerate().map(|(number, [b, c])| format!("({number}, {}, {})", digits(b), digits(c))).collect();
    let setup = format!("CREATE TABLE t (n BIGINT, b BLOB, c BLOB);\nINSERT INTO t VALUES {};\n", values.join(", "));
    let mut queries: Vec<String> = [
        "hex(b), octet_length(b), md5(b), sha256(b), sha1(b), to_base64(b), hex(b || c)", "b = c, b < c, b >= c, b IS DISTINCT FROM c, b IS NULL", "hex(coalesce(b, c)), hex(nullif(b, c)), hex(greatest(b, c)), hex(least(b, c))",
        "hex(from_base64(to_base64(b))), hex(unhex(hex(b)))", "[b, c] < [c, b], [b] = [c], list_contains([b, c], b), hex([b, c][2])", "b = '\\x00', b > 'a', b IN ('a', '\\xFF', '')", "typeof(b), typeof([b]), typeof({'a': b})",
        "hex((SELECT max(c) FROM t AS u WHERE u.b = t.b))", "hex(CASE WHEN n % 2 = 0 THEN b ELSE c END)", "rank() OVER (ORDER BY b), hex(lead(c) OVER (ORDER BY n))",
    ].iter().map(|items| format!("SELECT n, {items} FROM t")).collect();
    queries.extend([
        "SELECT hex(b), count(*), hex(min(c)), hex(max(c)), count(DISTINCT c) FROM t GROUP BY b",
        "SELECT count(*), sum(t.n), sum(u.n) FROM t JOIN t AS u ON t.b = u.c",
        "SELECT hex(b) FROM t EXCEPT SELECT hex(c) FROM t",
        "SELECT hex(mode(b)) FROM t WHERE b = (SELECT max(b) FROM t)",
        "SELECT n FROM t WHERE b IN (SELECT c FROM t WHERE n < 50)",
        "SELECT hex(b), row_number() OVER (ORDER BY b NULLS FIRST, n) FROM t",
    ].map(String::from));
    for (query, expected) in queries.iter().zip(results(&setup, &queries)) {
        let expected: Vec<Row> = expected.unwrap_or_else(|error| panic!("{query}: {error}"));
        check_any_order(query, &engine.query(query).unwrap_or_else(|error| panic!("{query}: {error}")), &expected);
    }
}

/// Bytes that are valid UTF-8 become the same text again, and all others are an error.
#[test]
fn characters_of_bytes() {
    let mut random = Random(4);
    let mut engine = make_engine(options());
    let words = ["a", "é", "€", "😀", "\0", "a longer text in ASCII, over several vectors"];
    let texts: Vec<Option<String>> = (0..3000).map(|_| (random.below(9) > 0).then(|| (0..random.below(20)).map(|_| *random.pick(&words)).collect())).collect();
    let cut: Vec<Option<&[u8]>> = texts.iter().map(|text| text.as_ref().map(|text| &text.as_bytes()[..text.len().saturating_sub(1)])).collect();
    engine.add("t", MemoryTable::new(vec![("s".into(), MemoryColumn::text(&texts)), ("cut".into(), MemoryColumn::text_as(Type::Blob, &cut))]));
    assert_eq!(text(&engine, "SELECT count(*), count(s) = count(decode(encode(s))), count(*) FILTER (WHERE decode(encode(s)) IS DISTINCT FROM s) FROM t"), "3000|true|0");
    // Without the last byte, it's cut off somewhere if that wasn't a character of its own.
    let count = texts.iter().flatten().filter(|text| text.chars().last().is_some_and(|last| !last.is_ascii())).count();
    let result = engine.query("SELECT count(*) FROM t WHERE cut IS NOT NULL AND try(decode(cut)) IS NULL").unwrap();
    assert_eq!(cells(&result), [[Some(Cell::Number(count as i128))]]);
    assert!(engine.query("SELECT max(decode(cut)) FROM t").unwrap_err().to_string().contains("aren't valid UTF-8"));
    // Only the rows that are left matter.
    assert_eq!(text(&engine, "SELECT count(decode(cut)) > 0 FROM t WHERE try(decode(cut)) IS NOT NULL"), "true");
}

/// In CSV and JSON, they look as in a result. In Parquet, they're bytes for everybody else, but we read those without a label as text.
#[test]
fn files_with_bytes() {
    let directory = Directory::new("blobs-files");
    let root = directory.0.display().to_string();
    let mut random = Random(5);
    let all = random_bytes(&mut random);
    let mut engine = make_engine(options());
    engine.add("t", table(5000, &all, &mut random));
    for name in ["t.parquet", "v2.parquet", "t.csv", "t.json"] {
        let options = if name == "v2.parquet" { " (PARQUET_VERSION v2)" } else { "" };
        engine.query(&format!("COPY (SELECT n, b, [b, NULL, b] AS l, {{'b': b}} AS s FROM t) TO '{root}/{name}'{options}")).unwrap();
    }
    let ours = engine.query("SELECT n, hex(b), hex(l[3]), hex(s.b) FROM (SELECT n, b, [b, NULL, b] AS l, {'b': b} AS s FROM t)").unwrap();
    for name in ["t.parquet", "v2.parquet"] {
        let queries = [format!("SELECT n, hex(b), hex(l[3]), hex(s.b) FROM '{root}/{name}'"), format!("SELECT DISTINCT typeof(b), typeof(l), typeof(s) FROM '{root}/{name}'")];
        let [rows, types] = &results("", &queries)[..] else { panic!("there are two") };
        check_any_order(name, &ours, rows.as_ref().unwrap());
        assert_eq!(types.as_ref().unwrap(), &[["BLOB", "BLOB[]", "STRUCT(b BLOB)"].map(|name| Some(Cell::Text(name.into()))).to_vec()]);
        let again = engine.query(&format!("SELECT count(*), count(*) FILTER (WHERE convert_to(f.b, 'UTF8') IS DISTINCT FROM t.b) FROM '{root}/{name}' AS f JOIN t USING (n)")).unwrap();
        assert_eq!(cells(&again), [[5000, 0].map(|number| Some(Cell::Number(number)))]);
    }
    for (name, list) in [("t.csv", "f.l = [t.b, NULL, t.b]::VARCHAR"), ("t.json", "(f.l->>2)::BLOB IS NOT DISTINCT FROM t.b")] {
        let again = engine.query(&format!("SELECT count(*), count(*) FILTER (WHERE f.b::BLOB IS DISTINCT FROM t.b), count(*) FILTER (WHERE {list}) FROM '{root}/{name}' AS f JOIN t USING (n)")).unwrap();
        assert_eq!(cells(&again), [[5000, 0, 5000].map(|number| Some(Cell::Number(number)))], "{name}");
    }
}
