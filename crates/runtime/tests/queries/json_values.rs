//! The type for JSON, and getting values out of it. The same values come from JSON files, Parquet files, memory, and casts of text.

use crate::{common::*, lines};
use runtime::{Engine, Error, Filtering, LineFormat, MemoryColumn, MemoryTable, QueryResult, Result, Table, Type};
use std::fmt::Write;

pub const KEYS: [&str; 6] = ["a", "b", "c d", "list", "é", "a_long_key_with_many_letters"];

/// A value without any spaces, and with numbers the way that DuckDB prints them, because it writes values again.
pub fn value(depth: usize, random: &mut Random) -> String {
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
pub struct Data {
    rows: Vec<[Option<String>; 2]>,
}

impl Data {
    pub fn new(rows: usize, random: &mut Random) -> Data {
        let row = |random: &mut Random| {
            let (n, m) = (object(3, random), value(1, random));
            // A null in a file is one in SQL.
            [(random.below(9) > 0).then_some(n), (random.below(9) > 0).then_some(m).filter(|m| m != "null")]
        };
        Data { rows: (0..rows).map(|_| row(random)).collect() }
    }

    /// With other values in both columns.
    pub fn of(rows: Vec<[Option<String>; 2]>) -> Data {
        Data { rows }
    }

    fn column(&self, column: usize) -> Vec<Option<&String>> {
        self.rows.iter().map(|row| row[column].as_ref()).collect()
    }

    fn ids(&self) -> MemoryColumn {
        MemoryColumn::int32(&(0..self.rows.len() as i32).collect::<Vec<_>>())
    }

    /// A statement that makes the same table in DuckDB.
    pub fn setup(&self, directory: &Directory) -> String {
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
    pub fn tables(&self, directory: &Directory) -> Vec<(&'static str, Box<dyn Fn(&Engine) -> Table>)> {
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
        // Stored by joins and as results of subqueries.
        "SELECT a.id, a.n, b.id, b.n, b.m FROM t a LEFT JOIN t b ON a.id = b.id * 2".into(),
        "SELECT a.id, a.m, b.id, b.n FROM t a FULL JOIN t b ON a.id = b.id + 7 AND a.m = b.m".into(),
        "SELECT id, (SELECT max(m) FROM t), (SELECT n FROM t WHERE id = 5) FROM t WHERE id < 20".into(),
        "SELECT id, (SELECT s.m FROM t s WHERE s.id = t.id + 3) FROM t".into(),
        "SELECT id, (SELECT max(s.m) FROM t s WHERE s.id < t.id) FROM t WHERE id < 300".into(),
        "SELECT id FROM t WHERE m IN (SELECT m FROM t WHERE id < 7)".into(),
        "SELECT id FROM t WHERE m NOT IN (SELECT m FROM t WHERE id < 7 AND m IS NOT NULL)".into(),
        "SELECT id FROM t WHERE NOT EXISTS (SELECT 1 FROM t s WHERE s.m = t.m AND s.id > t.id)".into(),
        "SELECT t.id, c, k FROM t JOIN (SELECT m AS k, count(*) AS c FROM t GROUP BY m) s ON m = k".into(),
        "WITH w AS (SELECT id, n, m FROM t WHERE id % 3 = 0) SELECT a.id, a.m, b.n, b.m FROM w a JOIN w b ON a.id = b.id + 3".into(),
        "WITH w AS (SELECT m, count(*) AS c FROM t GROUP BY m) SELECT m, c FROM w WHERE c = (SELECT max(c) FROM w)".into(),
        "SELECT id, (SELECT s.m FROM t s WHERE s.id > t.id AND s.m IS NOT NULL ORDER BY s.id LIMIT 1) FROM t WHERE id < 200".into(),
        "SELECT o.id, s.id, s.n FROM (SELECT * FROM t WHERE id < 200) o, LATERAL (SELECT * FROM t s WHERE s.id < o.id ORDER BY s.id DESC LIMIT 2) s".into(),
        "SELECT a.id, b.id FROM t a JOIN t b ON a.m < b.m WHERE a.id < 60 AND b.id < 60".into(),
        "SELECT median(m), median(DISTINCT n), min(n) FROM t".into(),
        "SELECT m FROM t WHERE id % 3 = 0 UNION ALL SELECT (n->'a') FROM t".into(),
        "SELECT m FROM t WHERE id % 3 = 0 UNION SELECT (n->'a') FROM t".into(),
        "SELECT m FROM t WHERE id % 3 = 0 INTERSECT SELECT (n->'a') FROM t".into(),
        "SELECT m FROM t EXCEPT SELECT (n->'a') FROM t WHERE id % 5 > 0".into(),
        "SELECT a.id, b.id, a.m, b.m FROM t a LEFT JOIN t b ON a.id = b.id + 1 AND a.m >= b.m".into(),
    ];
    for _ in 0..4 {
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
            format!("SELECT id, (SELECT {a} FROM t WHERE id = 9), ((SELECT {b} FROM t WHERE id = 8)->>'a') FROM t WHERE id < 20"),
            format!("SELECT id, (SELECT {} FROM t s WHERE s.id = t.id + 1) FROM t", a.replace("n->", "s.n->")),
            format!("SELECT id FROM t WHERE {a} IN (SELECT {b} FROM t WHERE id < 50)"),
            format!("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM t s WHERE {} = {} AND s.id <> t.id)", x.replace("n->", "s.n->"), y.replace("n->", "t.n->")),
            format!("SELECT t.id, c, (k->'a') FROM t JOIN (SELECT {a} AS k, count(*) AS c FROM t GROUP BY 1) s ON {a} = k"),
            format!("SELECT a.id, {}, {}, b.m FROM t a LEFT JOIN t b ON a.id = b.id + 2 AND {} = 'x'", a.replace("n->", "a.n->"), b.replace("n->", "b.n->"), x.replace("n->", "b.n->")),
            format!("SELECT id, (SELECT count(*) FROM t s WHERE {} = {}) FROM t", x.replace("n->", "s.n->"), y.replace("n->", "t.n->")),
            format!("SELECT {a} AS k, median({x}), min({b}), median({b}) FROM t GROUP BY k"),
            // Several paths of the same column only take one kernel, wherever it comes from.
            format!("SELECT a.id, {}, {}, {}, {} FROM t a LEFT JOIN t b ON a.id = b.id + 1", a.replace("n->", "a.n->"), x.replace("n->", "a.n->"), b.replace("n->", "b.n->"), y.replace("n->", "b.n->")),
            format!("SELECT b.id FROM t a JOIN t b ON a.id = b.id * 3 AND {} IS NOT NULL AND {} IS NULL WHERE {} IS NULL", x.replace("n->", "b.n->"), y.replace("n->", "b.n->"), a.replace("n->", "a.n->")),
            format!("SELECT id, {a}, {x}, {b}, {y}, (n->'a'), (n->>'a'), (n->'b'->'a'), (m->0), (m->>1), (m->-1), n, m FROM t WHERE {a} IS NOT NULL OR {y} = 'x'"),
            format!("SELECT id, (j->>'a'), (j->'b'), (j->'list'->0) FROM (SELECT id, ('{{\"list\":[' || id || '],\"a\":\"' || id || '\",\"b\":' || coalesce({a}::VARCHAR, '0') || '}}')::JSON AS j FROM t) s"),
            format!("SELECT id, (SELECT min({}) FROM t s WHERE s.m = t.m) FROM t", a.replace("n->", "s.n->")),
            format!("SELECT id, (SELECT {} FROM t s WHERE s.id <= t.id AND s.n IS NOT NULL ORDER BY s.id DESC LIMIT 1 OFFSET 1) FROM t WHERE id < 200", b.replace("n->", "s.n->")),
            format!("SELECT a.id, b.id FROM t a FULL JOIN t b ON a.id = b.id AND {} < {} WHERE a.id < 100 OR b.id < 100", x.replace("n->", "a.n->"), y.replace("n->", "b.n->")),
            format!("WITH w AS (SELECT id, {a} AS j, {x} AS k FROM t) SELECT a.id, (a.j->'a'), b.j, b.k FROM w a JOIN w b ON a.id = b.id + 1"),
        ]);
    }
    queries
}

/// The same queries as in DuckDB, over tables from everywhere, with all ways to filter and to group.
#[test]
fn random_values() {
    for (seed, rows) in [(1, 3000), (2, 300), (3, 2500)] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("json-values-{seed}"));
        let data = Data::new(rows, &mut random);
        let queries = queries(&mut random);
        let expected = expected(&data.setup(&directory), &queries);
        let mut engines: Vec<(&str, InTime)> = [Filtering::Adaptive, Filtering::First, Filtering::Together].map(|filtering| ("another way to filter", lines::engine_with(9999, filtering).into())).into();
        engines.extend(grouping_engines());
        for (number, (name, open)) in data.tables(&directory).into_iter().enumerate() {
            for (kind, engine) in engines.iter_mut().skip((number + seed as usize) % 4).step_by(4) {
                let table = open(engine);
                assert_eq!(table.schema().facts.columns.iter().map(|column| column.ty).collect::<Vec<_>>()[1..3], [Type::Json, Type::Json], "{name}");
                engine.add("t", table);
                for (query, expected) in queries.iter().zip(&expected) {
                    check(&format!("{query}, from {name} with {kind}"), engine.query(query), expected);
                }
            }
        }
        // Casts of text come before everything else. Joins don't support keys that can fail yet.
        let mut engine = engine();
        engine.add("texts", data.texts());
        for (query, expected) in queries.iter().zip(&expected).filter(|(query, _)| [" t.", "(t.", "JOIN"].iter().all(|part| !query.contains(part))) {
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
        ("n = n::VARCHAR::JSON", Some("true")), ("'1'::JSON = '1.0'::JSON", Some("false")), ("(n->'x')::VARCHAR || (n->'list')", Some("1[10, 20]")),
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
    assert_eq!(fails("SELECT s::JSON FROM t WHERE id = 1"), "cannot convert '{\"a\": 1' to JSON. `TRY_CAST` would give null instead");
    assert_eq!(fails("SELECT s->'a' FROM t WHERE id = 2"), "cannot convert an empty string. `TRY_CAST` would give null instead");
    // Any of the errors.
    assert!(fails("SELECT count(*) FROM t WHERE s->>'a' = '1'").starts_with("cannot convert "));
    assert_eq!(fails("SELECT '[1,]'::JSON"), "cannot convert '[1,]' to JSON. `TRY_CAST` would give null instead");
    for (sql, reason) in [
        ("n->s", "only constants"), ("n->id", "only constants"), ("n->'$x'", "the path `$x`"), ("n->'$[**]'", "the path `$[**]`"), ("id->'a'", "INTEGER and not JSON"), ("s.a", "no column `s.a`"), ("s['a']", "neither a list, a struct nor JSON"),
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

/// Values in JSON that are the same number as one in a column with whole numbers, however they are written.
#[test]
fn whole_numbers_in_joins() {
    let numbers = ["1", "2.0", "\"3\"", "4.5", "null", "30e-1", "9007199254740993", "9223372036854775807", "9223372036854775808", "-1e3", "true", "\" 4 \"", "1", "1e300", "0.5"];
    let ids = [Some(1), Some(2), Some(3), Some(4), None, Some(9007199254740992), Some(9007199254740993), Some(i64::MAX), Some(-1000), Some(0)];
    let mut engine = engine();
    engine.add("j", MemoryTable::new(vec![("row".into(), MemoryColumn::int64(&(0..numbers.len() as i64).collect::<Vec<_>>())), ("n".into(), MemoryColumn::text_as(Type::Json, &numbers.map(Some)))]));
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::nullable(Type::Int64, &ids))]));
    let run = |sql: &str| crate::common::rows(&engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")));
    let (large, max) = (9007199254740993, i64::MAX as i128);
    let pairs = |pairs: &[(i128, i128)]| pairs.iter().map(|(row, id)| vec![Some(*row), Some(*id)]).collect::<Vec<_>>();
    for on in ["n = id", "id = n", "(j.n->'$') = t.id"] {
        assert_eq!(run(&format!("SELECT row, id FROM j JOIN t ON {on} ORDER BY row")), pairs(&[(0, 1), (1, 2), (2, 3), (5, 3), (6, large), (7, max), (9, -1000), (10, 1), (11, 4), (12, 1)]), "{on}");
    }
    let without = [3, 4, 8, 13, 14];
    let single = |rows: &[i128]| rows.iter().map(|row| vec![Some(*row)]).collect::<Vec<_>>();
    assert_eq!(run("SELECT row FROM j LEFT JOIN t ON n = id WHERE id IS NULL ORDER BY row"), single(&without));
    assert_eq!(run("SELECT row FROM j ANTI JOIN t ON n = id ORDER BY row"), single(&without));
    assert_eq!(run("SELECT count(*) FROM j FULL JOIN t ON n = id"), [[Some(10 + 5 + 3)]]);
    assert_eq!(run("SELECT row FROM j WHERE n IN (SELECT id FROM t) ORDER BY row"), single(&[0, 1, 2, 5, 6, 7, 9, 10, 11, 12]));
    assert_eq!(run("SELECT row FROM j WHERE n NOT IN (SELECT id FROM t WHERE id IS NOT NULL) ORDER BY row"), single(&[3, 8, 13, 14]));
    assert_eq!(run("SELECT row FROM j WHERE n NOT IN (SELECT id FROM t) ORDER BY row"), single(&[]));
    // Casts are rounded, and fail for numbers that are too large.
    let cast = pairs(&[(0, 1), (1, 2), (2, 3), (3, 4), (5, 3), (6, large), (7, max), (9, -1000), (10, 1), (11, 4), (12, 1), (14, 0)]);
    assert_eq!(run("SELECT row, id FROM j JOIN t ON n::BIGINT = id WHERE row NOT IN (8, 13) ORDER BY row"), cast);
    assert_eq!(run("SELECT row, id FROM j JOIN t ON TRY_CAST(n AS BIGINT) = id ORDER BY row"), cast);
    assert!(engine.query("SELECT row, id FROM j JOIN t ON n::BIGINT = id").is_err());
    assert_eq!(run("SELECT row, count(n = id), sum(CASE WHEN n <> id THEN 1 ELSE 0 END) FROM j JOIN t ON id = 4 GROUP BY row ORDER BY row LIMIT 5"), [[0, 1, 1], [1, 1, 1], [2, 1, 1], [3, 1, 1], [4, 0, 0]].map(|row| row.map(Some).to_vec()));
}

/// If this went through all pairs of rows, it would take minutes.
#[test]
fn large_joins_with_whole_numbers() {
    let rows = 300_000;
    let mut engine = engine();
    let texts: Vec<String> = (0..rows).map(|row| format!("{{\"id\": {}}}", row * 2)).collect();
    engine.add("j", MemoryTable::new(vec![("n".into(), MemoryColumn::text_as(Type::Json, &texts.iter().map(Some).collect::<Vec<_>>()))]));
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&(0..rows).collect::<Vec<_>>())), ("short".into(), MemoryColumn::int32(&(0..rows as i32).collect::<Vec<_>>()))]));
    for sql in ["SELECT count(*) FROM j JOIN t ON n->'id' = id", "SELECT count(*) FROM t, j WHERE t.id = j.n.id", "SELECT count(*) FROM j JOIN t ON n->'id' = short", "SELECT count(*) FROM j WHERE n->'id' IN (SELECT id FROM t)",
        "SELECT count(*) FROM j JOIN t ON TRY_CAST(n->'id' AS BIGINT) = id", "SELECT count(*) FROM j JOIN t ON TRY_CAST(n->>'id' AS INTEGER) = short",
        "SELECT count(*) FROM j JOIN t ON (n->'id')::BIGINT = id", "SELECT count(*) FROM j JOIN t ON id = (n->>'id')::BIGINT", "SELECT count(*) FROM j JOIN t ON (n->>'id')::INTEGER = short", "SELECT count(*) FROM j JOIN t ON (n->'id')::DOUBLE = id", "SELECT count(*) FROM j JOIN t ON n->'id' = id::VARCHAR"] {
        assert_eq!(crate::common::rows(&engine.query(sql).unwrap()), [[Some(rows as i128 / 2)]], "{sql}");
    }
}

/// More paths than what fits into one kernel.
#[test]
fn many_paths() {
    let object = |row: usize| format!("{{{}}}", (0..100).filter(|key| (row + key) % 7 > 0).map(|key| format!("\"k{key}\": {}", row * key)).collect::<Vec<_>>().join(", "));
    let objects: Vec<String> = (0..3000).map(object).collect();
    let file: String = objects.iter().map(|object| format!("{{\"n\": {object}}}\n")).collect();
    let columns: Vec<String> = (0..100).map(|key| format!("sum((n->'k{key}')::INTEGER)")).collect();
    let expected = (0..100).map(|key| Some((0..3000).filter(|row| (row + key) % 7 > 0).map(|row| (row * key) as i128).sum())).collect::<Vec<_>>();
    let mut engine = engine();
    engine.add("file", lines::open(&engine, LineFormat::Json, &[&file], false).unwrap());
    engine.add("memory", MemoryTable::new(vec![("n".into(), MemoryColumn::text_as(Type::Json, &objects.iter().map(Some).collect::<Vec<_>>()))]));
    for table in ["file", "memory"] {
        assert_eq!(crate::common::rows(&engine.query(&format!("SELECT {} FROM {table}", columns.join(", "))).unwrap()), [expected.clone()], "{table}");
    }
}

/// Values are found right in the lines, but not every line has the field that they are in.
#[test]
fn lines_without_the_field() {
    let mut engine = engine();
    let file = "{\"n\": {\"a\": 1, \"b\": 2}, \"x\": 1}\n{\"x\": 2}\n{\"n\": null, \"x\": 3}\n{\"n\": 5, \"x\": 4}\n{\"x\": 5, \"n\": {\"b\": 6}}\n".repeat(500);
    engine.add("t", lines::open(&engine, LineFormat::Json, &[&file], false).unwrap());
    let run = |sql: &str| crate::common::rows(&engine.query(sql).unwrap());
    let counts = |all: [i128; 3]| [all.map(|count| Some(count * 500)).to_vec()];
    assert_eq!(run("SELECT count(n->'a'), sum((n->'b')::INTEGER), count(*) FROM t"), counts([1, 8, 5]));
    assert_eq!(run("SELECT count(n->'a'), count(n->'b'), sum(x) FROM t WHERE n->'b' IS NULL"), counts([0, 0, 9]));
}

/// JSON can have more of it in a string. Values from there and from the column itself aren't found at the same time.
#[test]
fn paths_into_different_texts() {
    let mut engine = engine();
    let rows = [r#"{"a": 1, "b": 2, "s": "{\"a\": 3, \"b\": 4}"}"#, r#"{"a": 5, "s": "{\"b\": 6}", "b": 7}"#].map(Some);
    engine.add("t", MemoryTable::new(vec![("n".into(), MemoryColumn::text_as(Type::Json, &rows))]));
    let sql = "SELECT (n->'a')::INTEGER, (n->'b')::INTEGER, ((n->>'s')::JSON->'a')::INTEGER, ((n->>'s')::JSON->'b')::INTEGER FROM t";
    assert_eq!(crate::common::rows(&engine.query(sql).unwrap()), [[Some(1), Some(2), Some(3), Some(4)], [Some(5), Some(7), None, Some(6)]]);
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

/// Queries that sort rows with this expression, or by it, next to others. Rows are packed for that, in another way for each kind of result.
fn sorted(expr: &str, other: &str, nulls: &str) -> [String; 5] {
    [
        format!("SELECT id, {expr} FROM t ORDER BY id"),
        format!("SELECT id, {expr}, {other} FROM t ORDER BY id DESC LIMIT 30"),
        format!("SELECT id, {other}, {expr} FROM t ORDER BY id % 3, m, id DESC"),
        format!("SELECT {expr} FROM t WHERE id % 2 = 0 ORDER BY {expr}"),
        format!("SELECT id, {expr} FROM t ORDER BY {expr} DESC NULLS {nulls}, {other} NULLS {nulls}, id LIMIT 40"),
    ]
}

/// Our way to write something, and one that means the same in DuckDB. That casts JSON to the type of the other side before comparing, so 7.5
/// is the same as 8 there.
fn casts_and_comparisons(random: &mut Random) -> Vec<(String, String)> {
    let mut all = vec![];
    let mut add = |ours: String, theirs: String| all.push((ours, theirs));
    for _ in 0..5 {
        let json = |random: &mut Random| if random.below(4) == 0 { "m".to_string() } else { access("n", "->", random) };
        let [a, b] = [(); 2].map(|()| json(random));
        let ty = *random.pick(&["INTEGER", "BIGINT", "DOUBLE", "FLOAT", "BOOLEAN", "DATE", "TIMESTAMP", "DECIMAL(9, 2)", "VARCHAR"]);
        for sql in [
            format!("SELECT id, TRY_CAST({a} AS {ty}) FROM t"),
            format!("SELECT TRY_CAST({a} AS {ty}) AS k, count(*) FROM t GROUP BY k"),
            format!("SELECT id, TRY_CAST({a} AS {ty}), TRY_CAST({b} AS DOUBLE) FROM t WHERE TRY_CAST({a} AS {ty}) IS NOT NULL ORDER BY id DESC LIMIT 20"),
            format!("SELECT sum(TRY_CAST({a} AS INTEGER)), max(TRY_CAST({b} AS {ty})) FROM t"),
            // These can't fail, because the condition comes first.
            format!("SELECT id, ({a})::DOUBLE FROM t WHERE json_type({a}) IN ('UBIGINT', 'BIGINT', 'DOUBLE')"),
            format!("SELECT id, CASE WHEN json_type({a}) = 'DOUBLE' THEN ({a})::DOUBLE + 1 ELSE json_array_length({a}) END FROM t"),
            format!("SELECT 'kind ' || json_type({a}) AS k, count(*), sum(json_array_length({b})), median(json_array_length({a})) FROM t GROUP BY k"),
            // Without the other word, the kind `NULL` would look like null in DuckDB's output.
            format!("SELECT id, 'kind ' || json_type(n, '$.a'), json_array_length(n, '$.list'), json_exists(n, '$.b'), json_exists({a}, '$[0]'), json_valid({b}), json_valid({a}::VARCHAR || '1') FROM t"),
        ] {
            add(sql.clone(), sql);
        }
        let nulls = *random.pick(&["FIRST", "LAST"]);
        let exprs = [
            a.clone(), format!("({a}->>'$')"), format!("TRY_CAST({a} AS {ty})"), format!("json_array_length({a})"), format!("'kind ' || json_type({a})"), format!("json_exists({a}, '$[0]')"),
            format!("json_valid({b}::VARCHAR || '1')"), format!("{a} IS NULL"), format!("length({a}->>'$')"),
        ];
        for expr in &exprs {
            sorted(expr, &exprs[random.below(exprs.len())], nulls).into_iter().for_each(|sql| add(sql.clone(), sql));
        }
        // What can't be a number is an error, so these only look at the others.
        let number = |x: &str| format!("TRY_CAST({x} AS DOUBLE)");
        let among = |ty: &str, condition: String| format!("CASE WHEN TRY_CAST({a} AS {ty}) IS NOT NULL THEN {condition} END");
        let op = *random.pick(&["=", "<>", "<", "<=", ">", ">="]);
        let (whole, fraction, word) = (*random.pick(&["0", "1", "12", "-7"]), *random.pick(&["12.5", "-0.25", "1e0", "0.0"]), *random.pick(&["\"x\"", "\"some text\"", "12", "\"\"", "\"say \\\"hi\\\"\"", "[]", "true"]));
        for (ours, theirs) in [
            (among("DOUBLE", format!("{a} {op} {whole}")), format!("({}) {op} {whole}", number(&a))),
            (among("DOUBLE", format!("{fraction} {op} {a}")), format!("{fraction}::DOUBLE {op} ({})", number(&a))),
            (among("DOUBLE", format!("{a} {op} id")), format!("({}) {op} id", number(&a))),
            (among("DOUBLE", format!("{a} IN ({whole}, {fraction})")), format!("({}) IN ({whole}, {fraction}::DOUBLE)", number(&a))),
            (among("DOUBLE", format!("{a} BETWEEN {whole} AND 100")), format!("({}) BETWEEN {whole} AND 100", number(&a))),
            (among("DOUBLE", format!("{a} IN (12, '{word}')")), among("DOUBLE", format!("({}) = 12 OR {a} = '{word}'", number(&a)))),
            (among("BOOLEAN", format!("{a} {op} true")), format!("TRY_CAST({a} AS BOOLEAN) {op} true")),
            (among("BOOLEAN", format!("NOT {a} OR id % 2 = 0")), format!("CASE WHEN TRY_CAST({a} AS BOOLEAN) IS NOT NULL THEN NOT TRY_CAST({a} AS BOOLEAN) OR id % 2 = 0 END")),
            // Text is read as JSON.
            (format!("{a} {op} '{word}'"), format!("{a} {op} '{word}'")),
            (format!("{a} IN ('\"x\"', '{word}', '[1]')"), format!("{a} = '\"x\"' OR {a} = '{word}' OR {a} = '[1]'")),
            (format!("{a} LIKE '%e%'"), format!("{a} LIKE '%e%'")),
            (format!("{a} {op} {b}::VARCHAR"), format!("{a} {op} {b}::VARCHAR")),
            (format!("{a} = {b}"), format!("{a} = {b}")),
        ] {
            add(format!("SELECT id, {ours} FROM t"), format!("SELECT id, {theirs} FROM t"));
            add(format!("SELECT id FROM t WHERE {ours}"), format!("SELECT id FROM t WHERE {theirs}"));
            add(format!("SELECT count(*) FROM t WHERE NOT ({ours}) AND id % 3 > 0"), format!("SELECT count(*) FROM t WHERE NOT ({theirs}) AND id % 3 > 0"));
            let other = &exprs[random.below(exprs.len())];
            sorted(&ours, other, nulls).into_iter().zip(sorted(&theirs, other, nulls)).for_each(|(ours, theirs)| add(ours, theirs));
        }
        // Rows that another condition rules out never fail, also not as keys of a join.
        add(format!("SELECT id FROM t WHERE {a} {op} {whole} AND {} IS NOT NULL", number(&a)), format!("SELECT id FROM t WHERE {} {op} {whole}", number(&a)));
        let of_x = if a == "m" { "x.m".to_string() } else { a.replace("n->", "x.n->") };
        let join = |on: String, more: String| format!("SELECT x.id, y.id FROM t x JOIN t y ON {on} WHERE x.id < 500{more}");
        add(join(format!("{of_x} = y.id"), format!(" AND {} IS NOT NULL", number(&of_x))), join(format!("{} = y.id", number(&of_x)), "".into()));
        let same = join(format!("{of_x} = (y.id % 20)::VARCHAR"), "".into());
        add(same.clone(), same);
    }
    all
}

/// Casts and comparisons. DuckDB has to be told what kinds of values can be compared.
#[test]
fn random_casts_and_comparisons() {
    for (seed, rows) in [(11, 3000), (12, 500)] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("json-casts-{seed}"));
        let data = Data::new(rows, &mut random);
        let queries = casts_and_comparisons(&mut random);
        let expected = expected(&data.setup(&directory), &queries.iter().map(|(_, theirs)| theirs.clone()).collect::<Vec<_>>());
        for (number, (name, open)) in data.tables(&directory).into_iter().enumerate() {
            let filtering = [Filtering::Adaptive, Filtering::First, Filtering::Together, Filtering::AnyOrder][number];
            let mut engine = lines::engine_with(9999, filtering);
            let table = open(&engine);
            engine.add("t", table);
            for ((ours, _), expected) in queries.iter().zip(&expected) {
                check(&format!("{ours}, from {name} with {filtering:?}"), engine.query(ours), expected);
            }
        }
    }
}

/// Comparing fails if any value can't be converted, and only then.
#[test]
fn comparisons_that_fail() {
    let mut random = Random(13);
    let directory = Directory::new("json-comparisons");
    let data = Data::new(200, &mut random);
    let types = [("DOUBLE", "> 5"), ("DOUBLE", "IN (1, 2)"), ("DOUBLE", "<> id"), ("DOUBLE", "= id::BIGINT"), ("BOOLEAN", "= false"), ("DATE", "< DATE '2020-01-01'"), ("TIMESTAMP", ">= TIMESTAMP '2020-01-01 10:00:00'")];
    let queries: Vec<(String, String)> = (0..60).map(|_| {
        // The most values are at short paths.
        let of = if random.below(2) == 0 { "m".to_string() } else { format!("(n->'{}')", random.pick(&KEYS)) };
        let ((ty, rest), first) = (*random.pick(&types), 2 * random.below(100));
        let rows = format!("FROM t WHERE id BETWEEN {first} AND {}", first + random.below(4));
        (format!("SELECT count({of} {rest}) {rows}"), format!("SELECT count(*) {rows} AND ({of}->>'$') IS NOT NULL AND TRY_CAST({of} AS {ty}) IS NULL"))
    }).collect();
    let bad = expected(&data.setup(&directory), &queries.iter().map(|(_, bad)| bad.clone()).collect::<Vec<_>>());
    let mut failed = 0;
    for (_, open) in data.tables(&directory) {
        let mut engine = engine();
        engine.add("t", open(&engine));
        for ((sql, _), bad) in queries.iter().zip(&bad) {
            let must_fail = bad[0] != [Some(Cell::Number(0))];
            match engine.query(sql) {
                Err(Error::Compiler(compiler::Error::NotConverted(_))) if must_fail => failed += 1,
                Ok(_) if !must_fail => {}
                other => panic!("{sql} is {:?}, and must it fail? {must_fail}", other.map(|result| cells(&result))),
            }
        }
    }
    assert!((1..240).contains(&failed), "{failed} of 240 failed");
}

/// Lengths and numbers next to `ORDER BY` that could be taken for long strings, or for addresses.
#[test]
fn sorting_large_numbers() {
    let rows = 3000;
    let object = |row: usize| format!("{{\"list\": [{}], \"x\": {}}}", vec!["0"; row % 90].join(","), if row % 7 == 0 { "null".into() } else { (row * 1_000_003).to_string() });
    let objects: Vec<String> = (0..rows).map(object).collect();
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&(0..rows as i64).collect::<Vec<_>>())), ("n".into(), MemoryColumn::text_as(Type::Json, &objects.iter().map(Some).collect::<Vec<_>>()))]));
    let row = |row: usize| {
        let x = (row % 7 > 0).then_some(row * 1_000_003);
        [Some(row), Some(row % 90), x, x.map(|x| (x > 1_500_000_000) as usize), x.map(|x| (x == row) as usize)].map(|value| value.map(|value| Cell::Number(value as i128))).to_vec()
    };
    let columns = "id, json_array_length(n->'list') AS len, TRY_CAST(n->'x' AS BIGINT) AS x, CASE WHEN n->'x' > 1500000000 THEN 1 WHEN n->'x' <= 1500000000 THEN 0 END, CASE WHEN n->'x' = id THEN 1 WHEN n->'x' <> id THEN 0 END";
    let mut by_len: Vec<usize> = (0..rows).collect();
    by_len.sort_by_key(|row| (std::cmp::Reverse(row % 90), *row));
    for (order, expected) in [("id", (0..rows).collect::<Vec<_>>()), ("id DESC LIMIT 100", (rows - 100..rows).rev().collect()), ("len DESC, id", by_len.clone()), ("len DESC, id LIMIT 50", by_len[..50].to_vec())] {
        let result = engine.query(&format!("SELECT {columns} FROM t ORDER BY {order}")).unwrap();
        assert!(cells(&result) == expected.into_iter().map(row).collect::<Vec<_>>(), "ORDER BY {order}");
    }
}

/// One side of a `UNION ALL` can have a constant where the other one has a column.
#[test]
fn json_from_constants() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&[1, 2, 3])), ("s".into(), MemoryColumn::text(&[Some("x"), Some("y"), None]))]));
    let run = |expr: &str| engine.query(&format!("SELECT {expr} FROM (SELECT a, s AS u FROM t UNION ALL SELECT a + 5, 'both' FROM t) AS q ORDER BY a"));
    let column = |result: Result<QueryResult>| result.unwrap().rows.iter().map(|mut row| row.next().unwrap().map(|value| value.to_string())).collect::<Vec<_>>();
    let texts = |values: [Option<&str>; 6]| values.map(|value| value.map(String::from)).to_vec();
    let json = "('[1, \"' || u || '\"]')::JSON";
    let whole = r#"[1, "both"]"#;
    assert_eq!(column(run(json)), texts([Some(r#"[1, "x"]"#), Some(r#"[1, "y"]"#), None, Some(whole), Some(whole), Some(whole)]));
    assert_eq!(column(run(&format!("{json}->>1"))), texts([Some("x"), Some("y"), None, Some("both"), Some("both"), Some("both")]));
    assert!(matches!(run("('[' || u)::JSON").unwrap_err(), Error::Compiler(compiler::Error::NotConverted(_))));
}

/// Where we differ from DuckDB, and other single values.
#[test]
fn comparing_values() {
    let json = r#"{"five": 5, "point": 5.0, "text": "5", "word": "x y", "yes": true, "no": null, "list": [1, 2], "large": 9007199254740993, "huge": 18446744073709551616, "tiny": 1e-3, "day": "2020-01-31", "bad": "2020-13-31", "empty": ""}"#;
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![
        ("n".into(), MemoryColumn::text_as(Type::Json, &[Some(json)])), ("i".into(), MemoryColumn::int64(&[9007199254740992])), ("j".into(), MemoryColumn::int64(&[9007199254740993])), ("k".into(), MemoryColumn::int32(&[5])),
    ]));
    for (sql, expected) in [
        ("n.five = 5", Some("true")), ("n.point = 5", Some("true")), ("n.text = 5", Some("true")), ("n.yes = 1", Some("true")), ("n.yes > 5", Some("false")), ("n.no = 5", None), ("n.nothing = 5", None),
        ("n.five = 5.0", Some("true")), ("n.five < 5.5", Some("true")), ("5 >= n.five", Some("true")), ("n.five <> 5", Some("false")), ("n.five BETWEEN 4 AND 6", Some("true")), ("n.five = k", Some("true")),
        ("n.word = '\"x y\"'", Some("true")), ("n->>'word' = 'x y'", Some("true")), ("n.text = '5'", Some("false")), ("n.text = '\"5\"'", Some("true")), ("n.five = '5'", Some("true")), ("n.five < '7'", Some("true")), ("n.yes = 'true'", Some("true")), ("n.list = '[1, 2]'", Some("true")), ("n.word LIKE '\"x%'", Some("true")), ("n.no = 'null'", Some("true")), ("n.empty = '\"\"'", Some("true")), ("n.nothing = '5'", None), ("n.word > '\"a\"'", Some("true")), ("n.word = '\"' || 'x y' || '\"'", Some("true")),
        // It's how they are written that counts, also with spaces. DuckDB removes these when it reads a file.
        ("n.list = '[1,2]'", Some("false")), ("n.point = '5'", Some("false")),
        ("n.yes = true", Some("true")), ("n.yes <> true", Some("false")), ("n.five = true", Some("true")), ("n.yes", Some("true")), ("CASE WHEN n.yes THEN 1 ELSE 2 END", Some("1")), ("CASE WHEN NOT n.yes OR n.five THEN 1 ELSE 2 END", Some("1")),
        ("n.day = DATE '2020-01-31'", Some("true")), ("n.day > TIMESTAMP '2020-01-31 00:00:01'", Some("false")), ("n.day > n.day::DATE", Some("false")),
        // Not rounded to a whole number first, which DuckDB does.
        ("'7.5'::JSON IN (7, 8)", Some("false")), ("'7.2'::JSON > 7", Some("true")),
        // Floats don't have all of these.
        ("n.large = 9007199254740993", Some("true")), ("n.large = 9007199254740992", Some("false")), ("n.large > 9007199254740992", Some("true")), ("n.large = i", Some("false")), ("n.large = j", Some("true")), ("n.point < j", Some("true")),
        ("n.huge > 9007199254740993", Some("true")), ("n.huge = 18446744073709551616", Some("true")), ("n.huge < i", Some("false")), ("n.tiny < 1", Some("true")), ("n.large IN (1, 9007199254740992)", Some("false")), ("n.large IN (1, 9007199254740993)", Some("true")),
        ("n.five IN (4, 5)", Some("true")), ("n.five IN ('5', '\"x\"')", Some("true")), ("n.text IN (7, '\"x\"')", Some("false")), ("'\"9007199254740993\"'::JSON = j", Some("true")), ("'\"9007199254740993\"'::JSON = i", Some("false")), ("n.word IN ('5', '\"x y\"')", Some("true")), ("n.word IN (5, '\"x y\"')", Some("true")), ("n.five NOT IN (4, 6)", Some("true")), ("n.five IN (k, 7)", Some("true")),
        ("n.five::INTEGER", Some("5")), ("n.text::INTEGER", Some("5")), ("(n->'five')::BIGINT + 1", Some("6")), ("n->'five'::INTEGER", Some("5")), ("n.yes::INTEGER", Some("1")), ("n.no::INTEGER", None), ("n.nothing::DOUBLE", None),
        ("n.point::DECIMAL(5, 2)", Some("5.00")), ("n.tiny::DOUBLE", Some("0.001")), ("n.huge::DOUBLE", Some("1.8446744073709552e+19")), ("n.day::DATE", Some("2020-01-31")), ("n.day::TIMESTAMP", Some("2020-01-31 00:00:00")), ("n.five::BOOLEAN", Some("true")),
        ("n.word::VARCHAR", Some("\"x y\"")), ("(n->>'point')::DOUBLE", Some("5.0")), ("(n->>'word')::VARCHAR", Some("x y")), ("n->>'day' >= '2020-01-01'", Some("true")), 
        ("TRY_CAST(n.word AS INTEGER)", None), ("TRY_CAST(n.list AS INTEGER)", None), ("TRY_CAST(n.bad AS DATE)", None), ("TRY_CAST(n.huge AS BIGINT)", None), ("TRY_CAST(n.five AS DATE)", None), ("TRY_CAST(n.day AS DATE)", Some("2020-01-31")),
        ("json_type(n)", Some("OBJECT")), ("json_type(n, 'five')", Some("UBIGINT")), ("json_type(n, '$.point')", Some("DOUBLE")), ("json_type(n.huge)", Some("DOUBLE")), ("json_type(n.no)", Some("NULL")), ("json_type(n.nothing)", None), ("json_type('-5')", Some("BIGINT")),
        ("json_array_length(n.list)", Some("2")), ("json_array_length(n, '$.list')", Some("2")), ("json_array_length(n)", Some("0")), ("json_array_length('[]')", Some("0")), ("json_array_length(n.nothing)", None), ("json_array_length('[[1,2],[3]]', 0)", Some("2")),
        ("json_exists(n, 'no')", Some("true")), ("json_exists(n, '$.list[1]')", Some("true")), ("json_exists(n, '$.list[2]')", Some("false")), ("json_exists(NULL, 'a')", None), ("json_exists(n.nothing, 'a')", None),
        ("json_valid('[1, 2]')", Some("true")), ("json_valid('[1, 2')", Some("false")), ("json_valid(n)", Some("true")), ("json_valid(NULL)", None), ("json_valid(n->>'word')", Some("false")),
        // In DuckDB, strings in JSON have other rules than text.
        ("'\"y\"'::JSON::BOOLEAN", Some("true")), ("'\"12.5\"'::JSON::INTEGER", Some("13")), ("'12.5'::JSON::INTEGER", Some("12")),
        ("('5'::JSON)::INTEGER", Some("5")), ("'\"5\"'::JSON::INTEGER", Some("5")), ("'5'::JSON = 5", Some("true")), ("TRY_CAST('\"x\"'::JSON AS INTEGER)", None),
    ] {
        let result = engine.query(&format!("SELECT {sql} FROM t")).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(first(Ok(result)), [expected.map(String::from)], "{sql}");
    }
    for (sql, reason) in [
        ("n.word::INTEGER", "cannot convert '\"x y\"' to INTEGER"), ("n.list::DOUBLE", "cannot convert '[1, 2]' to DOUBLE"), ("n.bad::DATE", "cannot convert '\"2020-13-31\"' to DATE"), ("n.huge::BIGINT", "cannot convert '18446744073709551616' to BIGINT"),
        ("n.five::DATE", "cannot convert '5' to DATE"), ("'[1]'::JSON::INTEGER", "cannot convert '[1]' to INTEGER"),
        ("n.word = 5", "cannot convert '\"x y\"' to DOUBLE. `TRY_CAST` would give null instead"), ("n.list <> 5", "cannot convert '[1, 2]' to DOUBLE"), ("n.word IN (5, '\"x\"')", "cannot convert '\"x y\"' to DOUBLE"),
        ("n.word = 'x y'", "'x y' isn't valid JSON. To compare a value in JSON with text, use `->>`"), ("n.word IN (5, 'x')", "'x' isn't valid JSON"), ("n.day >= '2020-01-01'", "isn't valid JSON"), ("'' <> n.empty", "an empty string isn't valid JSON"),
        ("n.word = n->>'word'", "cannot convert 'x y' to JSON"), ("n.word = i", "cannot convert '\"x y\"' to DOUBLE"),
        ("n.word = true", "cannot convert '\"x y\"' to BOOLEAN"), ("NOT n.list", "cannot convert '[1, 2]' to BOOLEAN"), ("n.bad < DATE '2020-01-31'", "cannot convert '\"2020-13-31\"' to DATE"), ("n.five = DATE '2020-01-31'", "cannot convert '5' to DATE"),
        ("n->>'five' > 0", "With `->`, it's converted first"), ("n->>'five' = 5", "With `->`, it's converted first"), ("sum(n.five)", "because it's of JSON"),
    ] {
        let Err(Error::Compiler(error)) = engine.query(&format!("SELECT {sql} FROM t")) else { panic!("{sql} should fail") };
        assert!(error.to_string().contains(reason), "{sql}: {error}");
    }
}

/// Errors have to stay while rows are sorted, and values that aren't there must not look like one.
#[test]
fn errors_while_sorting() {
    let mut engine = engine();
    let value = |id: usize| match id % 5 {
        0 => format!("{{\"x\": {id}}}"),
        1 => format!("{{\"x\": \"{id}\"}}"),
        2 => "{}".into(),
        3 => "{\"x\": null}".into(),
        _ => format!("{{\"x\": \"value {id}\"}}"),
    };
    let rows = 20_000;
    let values: Vec<Option<String>> = (0..rows).map(|id| (id % 11 > 0).then(|| value(id))).collect();
    engine.add("t", MemoryTable::new(vec![("id".into(), MemoryColumn::int32(&(0..rows as i32).collect::<Vec<_>>())), ("n".into(), MemoryColumn::text_as(Type::Json, &values))]));
    let number = |id: usize| (id % 11 > 0 && id % 5 < 2).then(|| id.to_string());
    for (sql, ids) in [
        ("SELECT id, n.x::INTEGER FROM t WHERE id % 5 <> 4 ORDER BY id DESC LIMIT 100", (0..rows).rev().filter(|id| id % 5 != 4).take(100).collect::<Vec<_>>()),
        ("SELECT id, n.x::INTEGER FROM t WHERE id % 5 <> 4 ORDER BY id DESC", (0..rows).rev().filter(|id| id % 5 != 4).collect()),
        ("SELECT id, TRY_CAST(n.x AS INTEGER) FROM t ORDER BY id DESC LIMIT 1000", (0..rows).rev().take(1000).collect()),
        // The error isn't among the first rows.
        ("SELECT id, n.x::INTEGER FROM t ORDER BY id LIMIT 4", (0..4).collect()),
    ] {
        let expected: Vec<Vec<Option<String>>> = ids.into_iter().map(|id| vec![Some(id.to_string()), number(id)]).collect();
        assert_eq!(lines::texts(cells(&engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")))), expected, "{sql}");
    }
    let Err(Error::Compiler(error)) = engine.query("SELECT id, n.x::INTEGER FROM t ORDER BY id LIMIT 10") else { panic!("this should fail") };
    assert_eq!(error.to_string(), "cannot convert '\"value 4\"' to INTEGER. `TRY_CAST` would give null instead");
}
