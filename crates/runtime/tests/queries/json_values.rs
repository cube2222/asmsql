//! The type for JSON, and getting values out of it. The same values come from JSON files, Parquet files, memory, and casts of text.

use crate::{common::*, lines};
use runtime::{Engine, Error, Filtering, LineFormat, MemoryColumn, MemoryTable, QueryResult, Result, Table, Type};
use std::fmt::Write;

const KEYS: [&str; 6] = ["a", "b", "c d", "list", "é", "a_long_key_with_many_letters"];

/// A value without any spaces, and with numbers the way that DuckDB prints them, because it writes values again.
fn value(depth: usize, random: &mut Random) -> String {
    let texts = ["", "x", "z", "some text", "a longer text with more than 12 bytes", "ünï", "say \\\"hi\\\"", "a\\\\b", "}, {", "\\\"a\\\":", "12", "true"];
    match random.below(if depth == 0 { 7 } else { 12 }) {
        0 => "null".into(),
        1 | 2 => random.pick(&["0", "1", "-7", "12", "12.5", "9007199254740993", "-0.25"]).to_string(),
        3 => random.pick(&["true", "false"]).to_string(),
        4..7 => format!("\"{}\"", random.pick(&texts)),
        7..9 => format!("[{}]", (0..random.below(5)).map(|_| value(depth - 1, random)).collect::<Vec<_>>().join(",")),
        _ => object(depth, random),
    }
}

fn object(depth: usize, random: &mut Random) -> String {
    let mut fields = vec![];
    for key in KEYS {
        if random.below(3) > 0 {
            fields.push(format!("\"{key}\":{}", value(depth - 1, random)));
        }
    }
    fields.sort_by_key(|_| random.next());
    format!("{{{}}}", fields.join(","))
}

/// A path as it's written in SQL, with all its operators, up to the last one.
fn access(column: &str, form: &str, random: &mut Random) -> String {
    let mut parts: Vec<String> = (0..1 + random.below(3)).map(|_| if random.below(3) > 0 { format!("'{}'", random.pick(&KEYS)) } else { (random.below(5) as i64 - 2).to_string() }).collect();
    let mut result = column.to_string();
    // DuckDB's operators come last, so it needs brackets where we don't.
    let last = parts.pop().unwrap();
    parts.iter().for_each(|part| result = format!("({result}->{part})"));
    format!("({result}{form}{last})")
}

fn path(random: &mut Random) -> String {
    let step = |random: &mut Random| match random.below(3) {
        0 => format!("[{}]", random.below(5) as i64 - 2),
        1 => format!(".\"{}\"", random.pick(&KEYS)),
        _ => format!(".{}", random.pick(&["a", "b", "list"])),
    };
    format!("${}", (0..1 + random.below(3)).map(|_| step(random)).collect::<String>())
}

/// `n` always has objects, and `m` anything.
struct Data {
    rows: Vec<[Option<String>; 2]>,
}

impl Data {
    fn new(rows: usize, random: &mut Random) -> Data {
        let row = |random: &mut Random| {
            let (n, m) = (object(3, random), value(1, random));
            // A null in a file is one in SQL.
            [(random.below(9) > 0).then_some(n), (random.below(9) > 0).then_some(m).filter(|m| m != "null")]
        };
        Data { rows: (0..rows).map(|_| row(random)).collect() }
    }

    fn column(&self, column: usize) -> Vec<Option<&String>> {
        self.rows.iter().map(|row| row[column].as_ref()).collect()
    }

    fn ids(&self) -> MemoryColumn {
        MemoryColumn::int32(&(0..self.rows.len() as i32).collect::<Vec<_>>())
    }

    /// A statement that makes the same table in DuckDB.
    fn setup(&self, directory: &Directory) -> String {
        let path = directory.0.join("t.csv");
        let field = |value: &Option<String>| value.as_ref().map_or("N".into(), |value| format!("\"{}\"", value.replace('"', "\"\"")));
        let rows: String = self.rows.iter().enumerate().fold(String::new(), |mut all, (id, [n, m])| {
            writeln!(all, "{id},{},{}", field(n), field(m)).unwrap();
            all
        });
        std::fs::write(&path, rows).unwrap();
        let options = "auto_detect = false, delim = ',', header = false, nullstr = 'N', columns = {id: 'INTEGER', n: 'VARCHAR', m: 'VARCHAR'}";
        format!("CREATE TABLE t AS SELECT id, n::JSON AS n, m::JSON AS m FROM read_csv('{}', {options});\n", path.display())
    }

    /// The table from all kinds of sources, with a name for each.
    fn tables(&self, directory: &Directory) -> Vec<(&'static str, Box<dyn Fn(&Engine) -> Table>)> {
        let file: String = self.rows.iter().enumerate().fold(String::new(), |mut all, (id, [n, m])| {
            let [n, m] = [n, m].map(|value| value.as_deref().unwrap_or("null"));
            writeln!(all, "{{\"id\": {id}, \"n\": {n}, \"m\": {m}}}").unwrap();
            all
        });
        let parquet = directory.0.join("t.parquet");
        let compressed = directory.0.join("t2.parquet");
        duckdb(&format!("{}COPY t TO '{}'; COPY t TO '{}' (ROW_GROUP_SIZE 2048, PARQUET_VERSION v2);\n", self.setup(directory), parquet.display(), compressed.display()));
        let columns = [0, 1].map(|column| MemoryColumn::text_as(Type::Json, &self.column(column)));
        let ids = self.ids();
        vec![
            ("JSON", Box::new(move |engine| lines::open(engine, LineFormat::Json, &[&file], false).unwrap().into())),
            ("Parquet", Box::new(move |engine| engine.open(&[&parquet]).unwrap().into())),
            ("Parquet with other encodings", Box::new(move |engine| engine.open(&[&compressed]).unwrap().into())),
            ("memory", Box::new(move |_| MemoryTable::new(vec![("id".into(), ids.clone()), ("n".into(), columns[0].clone()), ("m".into(), columns[1].clone())]).into())),
        ]
    }

    /// The same as text.
    fn texts(&self) -> MemoryTable {
        MemoryTable::new(vec![("id".into(), self.ids()), ("n".into(), MemoryColumn::text(&self.column(0))), ("m".into(), MemoryColumn::text(&self.column(1)))])
    }
}

fn queries(random: &mut Random) -> Vec<String> {
    let mut queries = vec![
        "SELECT id, n, m FROM t".to_string(),
        "SELECT m, count(*) FROM t GROUP BY m".into(),
        "SELECT count(DISTINCT m), min(m), max(m), count(n) FROM t".into(),
        "SELECT id, m FROM t WHERE m IS NOT NULL ORDER BY m DESC, id LIMIT 20".into(),
        "SELECT a.id, b.id FROM t a JOIN t b ON a.m = b.m WHERE a.id < 100 AND b.id < 100".into(),
        "SELECT id FROM t WHERE m LIKE '%text%' OR length(m) = 2".into(),
        "SELECT id, n.a, n['b'], n.list[0], n.list[-1], t.n.a.b, n['list'][1]['a'] FROM t".into(),
    ];
    for _ in 0..8 {
        let json = |random: &mut Random| if random.below(3) == 0 { format!("(n->'{}')", path(random)) } else { access("n", "->", random) };
        let text = |random: &mut Random| if random.below(3) == 0 { format!("(n->>'{}')", path(random)) } else { access("n", "->>", random) };
        let [a, b] = [(); 2].map(|()| json(random));
        let [x, y] = [(); 2].map(|()| text(random));
        let word = *random.pick(&["x", "some text", "12", "ünï", "say \"hi\""]);
        queries.extend([
            format!("SELECT id, {a}, {x}, {b}, {y} FROM t"),
            format!("SELECT count({a}), count({x}), count(DISTINCT {x}), min({x}), max({y}) FROM t"),
            format!("SELECT {x} AS k, count(*), min(id) FROM t GROUP BY k"),
            format!("SELECT {a} AS k, {y} AS l, count(*) FROM t GROUP BY k, l"),
            format!("SELECT id FROM t WHERE {x} = '{word}'"),
            format!("SELECT id FROM t WHERE {x} <> '{word}' AND {y} IS NULL"),
            format!("SELECT id, {b} FROM t WHERE {x} LIKE '%e%' AND id % 7 < 3"),
            format!("SELECT id FROM t WHERE {a} IS NOT NULL AND {b} IS NULL"),
            format!("SELECT id, upper({x}), length({y}), {x} || '-' || id, coalesce({x}, {y}, 'none') FROM t"),
            format!("SELECT id, CASE WHEN {x} IS NULL THEN {y} ELSE 'there' END FROM t"),
            format!("SELECT id, {x} FROM t WHERE {x} IS NOT NULL ORDER BY {x}, id LIMIT 15"),
            format!("SELECT id FROM t WHERE {x} IN ('x', 'z', '1') OR {x} < 'b'"),
            format!("SELECT id FROM t WHERE {x} = {y} OR {a} = {b}"),
            format!("SELECT id, {x} = {y}, {a} <> {b}, {a} = {a} FROM t"),
            format!("SELECT {x} AS k, count(*) FROM t GROUP BY {x}, {y} HAVING {x} = {y} OR max({x}) = min({y})"),
            format!("SELECT a.id, b.id FROM t a JOIN t b ON {} = {} WHERE a.id < 200 AND b.id < 200", x.replace("n->", "a.n->"), y.replace("n->", "b.n->")),
            format!("SELECT a.id FROM t a JOIN t b ON a.id = b.id AND {} <> {}", x.replace("n->", "a.n->"), y.replace("n->", "b.n->")),
            format!("SELECT id, (j->'a'), (j->>'b') FROM (SELECT id, {a} AS j FROM t) s"),
            format!("SELECT k, upper(k), length(k) FROM (SELECT {x} AS k FROM t GROUP BY 1) s"),
            format!("SELECT k->'a', k->>'b', c FROM (SELECT {a} AS k, count(*) AS c FROM t GROUP BY 1) s"),
        ]);
    }
    queries
}

/// The same queries as in DuckDB, over tables from everywhere, with all ways to filter and to group.
#[test]
fn random_values() {
    for (seed, rows) in [(1, 3000), (2, 300), (3, 5000)] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("json-values-{seed}"));
        let data = Data::new(rows, &mut random);
        let queries = queries(&mut random);
        let expected = expected(&data.setup(&directory), &queries);
        let mut engines: Vec<(&str, Engine)> = [Filtering::Adaptive, Filtering::First, Filtering::Together].map(|filtering| ("another way to filter", lines::engine_with(9999, filtering))).into();
        engines.extend(grouping_engines());
        for (number, (name, open)) in data.tables(&directory).into_iter().enumerate() {
            for (kind, engine) in engines.iter_mut().skip((number + seed as usize) % 4).step_by(4) {
                let table = open(engine);
                assert_eq!(table.schema().columns.iter().map(|column| column.ty).collect::<Vec<_>>()[1..], [Type::Json, Type::Json], "{name}");
                engine.add("t", table);
                for (query, expected) in queries.iter().zip(&expected) {
                    check(&format!("{query}, from {name} with {kind}"), engine.query(query), expected);
                }
            }
        }
        // Casts of text come before everything else. Joins don't support keys that can fail yet.
        let mut engine = engine();
        engine.add("texts", data.texts());
        for (query, expected) in queries.iter().zip(&expected).filter(|(query, _)| !query.contains(" t.") && !query.contains("JOIN")) {
            let cast = query.replace("FROM t", "FROM (SELECT id, n::JSON AS n, m::JSON AS m FROM texts)");
            check(&cast, engine.query(&cast), expected);
        }
    }
}

fn first(result: Result<QueryResult>) -> Vec<Option<String>> {
    let rows = result.unwrap().rows;
    let row = rows.iter().next().expect("there's a row");
    row.map(|value| value.map(|value| value.to_string())).collect()
}

/// The table in the plan, and other single values.
#[test]
fn single_values() {
    let json = r#"{"x": 1, "y": {"z": "deep"}, "list": [10, 20], "e": "é\n\"q\"\\ \u00e9", "no": null, "a b": {"c.d": [[7]]}, "0": "zero"}"#;
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("n".into(), MemoryColumn::text_as(Type::Json, &[Some(json)])), ("s".into(), MemoryColumn::text(&[Some(json)]))]));
    for (sql, expected) in [
        ("n->'x'", Some("1")), ("n.x", Some("1")), ("n['x']", Some("1")), ("n->'$.x'", Some("1")), ("t.n.x", Some("1")), ("t.n['x']", Some("1")), ("(n)['x']", Some("1")),
        ("n->'y'->'z'", Some("\"deep\"")), ("n.y.z", Some("\"deep\"")), ("n->'$.y.z'", Some("\"deep\"")), ("t.n.y['z']", Some("\"deep\"")), ("n.y->'z'", Some("\"deep\"")), ("n->'y'", Some(r#"{"z": "deep"}"#)),
        ("n->'y'->>'z'", Some("deep")), ("n->>'$.y.z'", Some("deep")), ("n.y->>'z'", Some("deep")), ("n->>'y'", Some(r#"{"z": "deep"}"#)),
        ("n->'list'->0", Some("10")), ("n->'list'->-1", Some("20")), ("n->'$.list[1]'", Some("20")), ("n->'$.list[-2]'", Some("10")), ("n->'$.list[#-1]'", Some("20")), ("n.list[1]", Some("20")),
        ("n->'list'->2", None), ("n->'list'->-3", None), ("n->'X'", None), ("n->'y'->'z'->'x'", None), ("n->0", None), ("n->'list'->'0'", None), ("n.nothing.at.all", None),
        ("n->>'e'", Some("é\n\"q\"\\ é")), ("n->'e'", Some(r#""é\n\"q\"\\ \u00e9""#)), ("n->'no'", Some("null")), ("n->>'no'", None), ("n->'no' IS NULL", Some("false")), ("n->>'no' IS NULL", Some("true")),
        ("n->'$.\"a b\".\"c.d\"[0][0]'", Some("7")), ("n->'a b'->>'c.d'", Some("[[7]]")), ("n->'0'", Some("\"zero\"")), ("n->>'$'", Some(json)), ("n->'$'", Some(json)),
        // The operators come before all others.
        ("n->>'x' = '1'", Some("true")), ("n->>'x' || 'a'", Some("1a")), ("'a' || n->>'x'", Some("a1")), ("n->>'x' IS NULL OR n->>'x' LIKE '1%'", Some("true")), ("n->>'x' IN ('1', '2')", Some("true")),
        ("n->>'x'::VARCHAR", Some("1")), ("n->'y'::VARCHAR->>'z'", Some("deep")), ("'2' > n->>'x' AND NOT n->>'x' = '2'", Some("true")),
        // Text is JSON as well.
        ("s->>'x'", Some("1")), ("s->'y'->>'z'", Some("deep")), ("'{\"a\": [5]}'->'$.a[0]'", Some("5")), ("'{\"a\": \"b\"}'::JSON->>'a'", Some("b")), ("'[1]'::JSON->1", None), ("NULL->'a'", None),
        ("json_extract(n, 'x')", Some("1")), ("json_extract_string(n, '$.y.z')", Some("deep")), ("json_extract_path(n, 'x')", Some("1")), ("json_extract_path_text(n, 'no')", None), ("json_extract(s, 'x')", Some("1")),
        ("n::VARCHAR", Some(json)), ("' [1, 2] '::JSON", Some(" [1, 2] ")), ("TRY_CAST('[1' AS JSON)", None), ("TRY_CAST(s AS JSON)->>'x'", Some("1")), ("CAST(s || '' AS JSON)->>'x'", Some("1")),
        ("coalesce(n->'nothing', n->'x')", Some("1")), ("coalesce(n->'y'->'z', 'none')", Some("\"deep\"")), ("coalesce(n->'nothing', 'none')", Some("none")), ("upper(n.y)", Some(r#"{"Z": "DEEP"}"#)),
        ("n = n::VARCHAR::JSON", Some("true")), ("'1'::JSON = '1.0'::JSON", Some("false")), ("n->'x' || n->'list'", Some("1[10, 20]")),
    ] {
        assert_eq!(first(engine.query(&format!("SELECT {sql} FROM t"))), [expected.map(String::from)], "{sql}");
    }
    let names = engine.query("SELECT n.x, t.n.y.z, n->'x' FROM t").unwrap().names;
    assert_eq!(names, ["x", "z", "n -> 'x'"]);
    // Without a table as well.
    assert_eq!(first(engine.query("SELECT '{\"a\": 1}'::JSON->'a'")), [Some("1".into())]);
}

#[test]
fn errors() {
    let mut engine = engine();
    let texts = ["{\"a\": 1}", "{\"a\": 1", "", "x", "[1, 2,]"].map(Some);
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int32(&[0, 1, 2, 3, 4])), ("s".into(), MemoryColumn::text(&texts)), ("n".into(), MemoryColumn::text_as(Type::Json, &["1"; 5].map(Some)))]));
    let fails = |sql: &str| match engine.query(sql) {
        Err(Error::Compiler(error)) => error.to_string(),
        other => panic!("{sql} should fail, but it's {:?}", other.map(|result| cells(&result))),
    };
    assert_eq!(fails("SELECT s::JSON FROM t WHERE id = 1"), "cannot convert '{\"a\": 1' to JSON");
    assert_eq!(fails("SELECT s->'a' FROM t WHERE id = 2"), "cannot convert an empty string");
    // Any of the errors.
    assert!(fails("SELECT count(*) FROM t WHERE s->>'a' = '1'").starts_with("cannot convert "));
    assert_eq!(fails("SELECT '[1,]'::JSON"), "cannot convert '[1,]' to JSON");
    for (sql, reason) in [
        ("n->s", "only constants"), ("n->id", "only constants"), ("n->'$x'", "the path `$x`"), ("n->'$.a[*]'", "several values"), ("id->'a'", "INTEGER and not JSON"), ("s.a", "no column `s.a`"), ("s['a']", "isn't JSON"),
        ("nothing->'a'", "no column `nothing`"), ("nothing.a.b", "no column `nothing.a.b`"), ("n->'a' + 1", "calculating with JSON"), ("sum(n)", "JSON"), ("n[1:2]", "not supported"), ("5::JSON", "casting INTEGER to JSON"),
    ] {
        let error = fails(&format!("SELECT {sql} FROM t"));
        assert!(error.contains(reason), "{sql}: {error}");
    }
    assert!(fails("SELECT n.a, count(*) FROM t GROUP BY id").contains("`n` is neither in `GROUP BY`"));
    // Only what's needed can fail.
    let rows = engine.query("SELECT s::JSON, TRY_CAST(s AS JSON) FROM t WHERE id = 0 OR id > 7").unwrap();
    assert_eq!(lines::texts(cells(&rows)), [["{\"a\": 1}"; 2].map(|text| Some(text.to_string()))]);
    let rows = engine.query("SELECT id, CASE WHEN id = 0 THEN s->>'a' END, TRY_CAST(s AS JSON)->>'a' FROM t ORDER BY id").unwrap();
    assert_eq!(lines::texts(cells(&rows))[..2], [[Some("0".into()), Some("1".into()), Some("1".into())], [Some("1".into()), None, None]]);
}

/// A single text that isn't valid, in which nothing is at the path. That's an error in all kinds of loops.
#[test]
fn broken_texts_without_the_value() {
    let ids: Vec<i32> = (0..5000).collect();
    let text = |id: &i32| Some(if *id == 3001 { "{\"b\": [1, 2}" } else { "{\"b\": [1, 2]}" });
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int32(&ids)), ("s".into(), MemoryColumn::text(&ids.iter().map(text).collect::<Vec<_>>()))]));
    for sql in ["SELECT count(s->'a') FROM t", "SELECT sum(id) FROM t WHERE s->'a' IS NULL", "SELECT max(id) FROM t GROUP BY s->'a'", "SELECT s->>'a' FROM t", "SELECT id FROM t ORDER BY s->>'a', id LIMIT 3"] {
        let filtered = sql.replace("FROM t", "FROM (SELECT * FROM t WHERE id <> 3001) s");
        assert!(engine.query(&filtered).is_ok(), "{filtered}");
        assert!(matches!(engine.query(sql), Err(Error::Compiler(compiler::Error::NotConverted(_)))), "{sql}");
    }
}

/// Fields of columns can be keys of groups, and names of tables come first.
#[test]
fn names() {
    let mut engine = engine();
    let column = |values: &[&str]| MemoryColumn::text_as(Type::Json, &values.iter().map(Some).collect::<Vec<_>>());
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int32(&[1, 2])), ("n".into(), column(&[r#"{"x": 1, "y": 5}"#, r#"{"x": 1, "y": 6}"#])), ("t".into(), column(&[r#"{"n": 7}"#; 2]))]));
    engine.add("n", MemoryTable::new(vec![("id".into(), MemoryColumn::int32(&[1])), ("x".into(), MemoryColumn::int32(&[100])), ("z".into(), MemoryColumn::int32(&[200]))]));
    for (sql, expected) in [
        ("SELECT n.x, count(*) FROM t GROUP BY n.x", vec!["1", "2"]), ("SELECT n['x'], max(n.y) FROM t GROUP BY n['x']", vec!["1", "6"]), ("SELECT n->'x', count(*) FROM t GROUP BY 1", vec!["1", "2"]),
        ("SELECT n.y FROM t ORDER BY n.y DESC LIMIT 1", vec!["6"]), ("SELECT t.n.x FROM t LIMIT 1", vec!["1"]), ("SELECT t.t.n FROM t LIMIT 1", vec!["7"]), ("SELECT a.n.y FROM t AS a LIMIT 1", vec!["5"]),
        ("SELECT m.y FROM (SELECT n AS m FROM t) s ORDER BY m.y LIMIT 1", vec!["5"]), ("SELECT n AS m FROM t ORDER BY m.y DESC LIMIT 1", vec![r#"{"x": 1, "y": 6}"#]),
        ("SELECT n.x, n.z FROM t JOIN n ON t.id = n.id", vec!["100", "200"]), ("SELECT t.n.y, n.x FROM t, n WHERE t.id = n.id AND t.n.x < n.x::VARCHAR::JSON", vec!["5", "100"]), ("SELECT (SELECT max(o.x) FROM n o)", vec!["100"]), ("SELECT count(*) FROM t HAVING max(n.y) = '6'::JSON", vec!["2"]),
        ("SELECT n.x FROM t WHERE n.y = '5'::JSON GROUP BY n.x HAVING count(n.y) = 1", vec!["1"]),
    ] {
        assert_eq!(first(engine.query(sql)), expected.into_iter().map(|text| Some(text.to_string())).collect::<Vec<_>>(), "{sql}");
    }
}
