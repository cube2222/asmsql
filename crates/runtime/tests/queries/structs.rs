//! Structs: in files, as values that are made in queries, and in everything that queries do with them.

use crate::common::*;
use compiler::Error::Unsupported;
use runtime::{Engine, Error::Compiler};

/// What can be done with a single one.
#[test]
fn single_values() {
    let queries: Vec<String> = [
        // Making them, and how they are printed.
        "{'a': 1, 'b': 'x'}", "{'a': NULL, 'b': NULL}", "{'a b': 1, 'c''d': 2, 'E': 3}", "row(1, 'x')", "(1, 'x', NULL)", "struct_pack(a := 1, b := 'x y')", "NULL::STRUCT(a INTEGER)",
        "{'a': DATE '2020-01-01', 'b': TIMESTAMP '2020-01-01 10:00:00', 'c': 1.50, 'd': 2.0::DOUBLE, 'e': true, 'f': [1, NULL], 'g': ['a', 'b c'], 'h': {'x': 'y z'}, 'i': INTERVAL '1 day', 'j': TIME '10:00:00'}",
        "{'a': 'a:b', 'b': 'a=b', 'c': '(x', 'd': 'x]', 'e': 'a\"b', 'f': 'a\\b', 'g': ' a', 'h': 'a b', 'i': 'NULL', 'j': '', 'k': 'a,b', 'l': 'a''b'}",
        "row('a:b', 'null', '', ' ', 'x', row('y', 1))", "{'a': '{\"x\":1}'::JSON, 'b': '\"s\"'::JSON}", "{'a': 1}::VARCHAR", "{'a': 'b c', 'd': {'e': NULL}}::VARCHAR || '!'", "row(1, 'a, b')::VARCHAR",
        "to_json({'a': 1, 'b': NULL, 'c': {'d': [1, 2]}, 'e': 'x\"y'})", "to_json(row(1, 'x'))", "{'a': 1}::JSON", "typeof({'a': 1, 'b': {'c': [1.5]}})", "typeof(row(1, 'x'))", "typeof({'A b': 1})",
        // Fields.
        "({'a': 1, 'b': 'x'}).b", "({'a': 1, 'b': 'x'})['a']", "struct_extract({'a': 1}, 'a')", "({'A': 1}).a", "({'a': {'b': {'c': 7}}}).a.b.c", "({'a': [1, 2, 3]}).a[2]", "({'a': [1, 2, 3]})['a'][2:3]",
        "row(5, 6)[2]", "(5, 6)[1]", "struct_extract_at(row(5, 6), 2)", "({'a': '{\"x\": [1, 2]}'::JSON}).a->'x'->1", "(NULL::STRUCT(a INTEGER)).a", "struct_keys({'a': 1, 'b': 2})", "struct_values({'a': 1, 'b': 'x'})",
        // Changing them.
        "struct_insert({'a': 1}, b := 2, c := 'x')", "struct_update({'a': 1, 'b': 2}, b := 'y', c := 3)", "struct_concat({'a': 1}, {'b': 2}, {'c': 3})",
        "{'a': 1}::STRUCT(a VARCHAR)", "{'a': 1, 'b': 2}::STRUCT(b INTEGER, a BIGINT)", "row(1, 2)::STRUCT(x INTEGER, y VARCHAR)", "{'a': 1}::STRUCT(a INTEGER, b INTEGER)", "{'a': 1, 'c': 2}::STRUCT(a INTEGER)",
        "TRY_CAST({'a': 'x', 'b': '7'} AS STRUCT(a INTEGER, b INTEGER))", "'{\"a\": 1, \"b\": \"x\", \"c\": {\"d\": [1, 2]}}'::JSON::STRUCT(a INTEGER, b VARCHAR, c STRUCT(d INTEGER[]))",
        // Comparing them.
        "{'a': 1, 'b': 'x'} = {'a': 1, 'b': 'x'}", "{'a': 1, 'b': 'x'} = {'b': 'x', 'a': 1}", "{'a': 1} = {'a': 1, 'b': 2}", "{'a': 1} = {'b': 1}", "{'a': NULL} = {'a': NULL}", "{'a': 1} = {'a': 1.5}", "{'a': 1} = NULL",
        "{'a': NULL} < {'a': 1}", "{'a': 1} < {'a': NULL}", "{'a': 1, 'b': 2} < {'a': 1, 'b': 3}", "{'a': 1, 'b': 2} <= {'a': 1, 'b': 2}", "{'a': 1, 'b': 'z'} > {'a': 1, 'b': 'y'}", "{'a': 2, 'b': 1} >= {'a': 1, 'b': 5}",
        "{'a': 1} <> {'a': 2}", "{'a': {'b': 1}} = {'a': {'b': 1}}", "{'a': {'b': 1}} < {'a': NULL}", "{'a': [1, 2]} < {'a': [1, 3]}", "row(1, 'x') = row(1, 'x')", "(1, 2) < (1, 3)", "row(1, 2) = {'a': 1, 'b': 2}",
        "{'a': NULL} IS NULL", "NULL::STRUCT(a INTEGER) IS NULL", "{'a': 1} IS NOT DISTINCT FROM NULL", "{'a': NULL} IS NOT DISTINCT FROM {'a': NULL}", "{'a': 1} IS DISTINCT FROM {'a': 2}",
        "{'a': 1} IN ({'a': 1}, {'a': 2})", "{'a': 1} IN (NULL, {'a': 2})", "(1, 2) IN ((1, 2), (3, 4))", "(1, 2) NOT IN ((1, 3), (3, 4))",
        // One of several ones.
        "CASE WHEN true THEN {'a': 1} ELSE {'a': 2} END", "coalesce(NULL, {'a': 1})", "coalesce(NULL::STRUCT(a INTEGER), {'a': 1, 'b': 2})", "nullif({'a': 1}, {'a': 1})", "nullif({'a': 1}, {'a': 2})",
        "greatest({'a': 1}, {'a': 2})", "least({'a': 1}, {'a': NULL})", "greatest(NULL, {'a': 2})", "hash({'a': 1}) = hash({'a': 1})", "hash({'a': 1}) = hash({'a': 2})",
        "(SELECT {'a': 1, 'b': 'x'})", "(SELECT {'a': 1, 'b': 'x'}).b", "(SELECT {'a': 1} WHERE false)", "(SELECT s.a FROM (SELECT {'a': 7} AS s))",
    ].map(|item| format!("SELECT {item}")).into();
    let engine = engine();
    for (sql, expected) in queries.iter().zip(expected("", &queries)) {
        check(sql, engine.query(sql), &expected);
    }
}

#[test]
fn what_is_not_possible() {
    let engine = engine();
    for sql in [
        "{'a': 1, 'a': 2}", "({'a': 1}).b", "({'a': 1})['b']", "({'a': 1})[1]", "row(1, 2)[3]", "row(1, 2)[0]", "row(1, 2).a", "{'a': 1}::STRUCT(b INTEGER)", "row(1, 2)::STRUCT(a INTEGER)", "{'a': 1}::INTEGER", "upper({'a': 1})",
        "{'a': 1} + 1", "{'a': 1} = 1", "abs({'a': 1})", "sum({'a': 1})", "avg({'a': 1})", "{'a': 1} LIKE 'x'", "NOT {'a': 1}", "-{'a': 1}", "struct_insert({'a': 1}, a := 2)", "struct_pack(1)", "length({'a': 1})", "date_trunc('day', {'a': 1})",
        "[{'a': 1}]", "array_agg({'a': 1})", "list_transform([1, 2], lambda x: {'a': x})", "[{'a': x} for x in array_agg(1)]", "median({'a': 1})", "CASE WHEN true THEN {'a': 1} ELSE 5 END", "row(1, 2) = row(1, 2, 3)", "extract(year FROM {'a': 1})", "{'a': 1} BETWEEN 1 AND 2", "round({'a': 1})", "string_split({'a': 1}, ',')",
        "row_number() OVER (ORDER BY 1) + {'a': 1}", "sum({'a': 1}) OVER ()", "{'a': 1}::DATE", "'x'::STRUCT(a INTEGER)", "unnest({'a': 1})",
    ] {
        let result = engine.query(&format!("SELECT {sql}"));
        assert!(matches!(result, Err(Compiler(Unsupported(_)))), "{sql}: {result:?}");
    }
}

/// A file with structs, and queries about it.
struct File {
    directory: Directory,
    engine: Engine,
}

impl File {
    /// `sql` is what DuckDB writes to the file.
    fn new(name: &str, sql: &str, options: &str) -> File {
        let directory = Directory::new(name);
        duckdb(&format!("COPY ({sql}) TO '{}/t.parquet' (FORMAT parquet{options});", directory.0.display()));
        let mut engine = engine();
        engine.add("t", engine.open(&[directory.0.join("t.parquet")]).unwrap());
        File { directory, engine }
    }

    /// `t` stands for the file.
    fn compare(&self, queries: &[&str]) {
        let setup = format!("CREATE VIEW t AS SELECT * FROM '{}/t.parquet';\n", self.directory.0.display());
        let queries: Vec<String> = queries.iter().map(|query| query.to_string()).collect();
        for (sql, expected) in queries.iter().zip(results(&setup, &queries)) {
            let expected = expected.unwrap_or_else(|error| panic!("{sql}: {error}"));
            let ours = self.engine.query(sql);
            if sql.contains("ORDER BY") && !sql.contains(" OVER ") { check(sql, ours, &expected) } else { check_any_order(sql, &ours.unwrap_or_else(|error| panic!("{sql}: {error}")), &expected) }
        }
    }
}

const PEOPLE: &str = "SELECT range::INTEGER AS id,
    CASE WHEN range % 7 > 0 THEN {'name': 'user ' || range % 20, 'country': CASE WHEN range % 5 > 0 THEN ['PL', 'DE', 'US'][1 + range % 3] END, 'age': CASE WHEN range % 11 > 0 THEN (range * 37 % 80)::INTEGER END,
        'address': CASE WHEN range % 3 > 0 THEN {'city': 'city ' || range % 9, 'zip': range % 50} END, 'tags': CASE WHEN range % 4 > 0 THEN list_value('t' || range % 3, 'u')[1:range % 3] END} END AS person,
    {'x': range % 10, 'y': range / 4} AS point, range % 6 AS k
    FROM range(3000)";

#[test]
fn from_files() {
    for options in ["", ", ROW_GROUP_SIZE 700", ", PARQUET_VERSION v2, ROW_GROUP_SIZE 1000", ", CODEC zstd"] {
        File::new("structs-from-files", PEOPLE, options).compare(&[
            "SELECT id, person.country, person.age, person.address.city, person.tags FROM t",
            "SELECT id, person, point FROM t",
            "SELECT * FROM t WHERE id < 100",
            "SELECT person.* FROM t WHERE id < 50",
            "SELECT person.* EXCLUDE (tags) FROM t WHERE id % 100 = 3",
            "SELECT person.country, count(*), avg(person.age), max(point.y) FROM t GROUP BY person.country",
            "SELECT count(*) FROM t WHERE person.country = 'PL' AND person.age > 30",
            "SELECT count(*), count(person), count(person.age), count(person.address), count(person.address.zip) FROM t",
            "SELECT id FROM t WHERE person IS NULL",
            "SELECT id FROM t WHERE person.address IS NULL AND person IS NOT NULL",
            "SELECT id, person.address FROM t WHERE person.address.zip = 7",
            "SELECT sum(person.address.zip), min(person.name), max(person.name) FROM t WHERE id > 2500",
            "SELECT id, t.person.name FROM t WHERE t.point.x = 3 AND t.id < 200",
            "SELECT id, person['name'], person['address']['city'] FROM t WHERE id < 60",
            "SELECT id, person.tags[1], len(person.tags) FROM t",
            "SELECT id FROM t WHERE point = {'x': 3, 'y': 3.25}",
            "SELECT id, person.address = {'city': 'city 1', 'zip': 1} FROM t WHERE id < 300",
        ]);
    }
}

/// Everything that needs a query of its own has a column for each part.
#[test]
fn through_queries() {
    File::new("structs-through-queries", PEOPLE, ", ROW_GROUP_SIZE 1000").compare(&[
        "SELECT p.city, count(*) FROM (SELECT person.address AS p FROM t WHERE id < 2000 LIMIT 5000) AS q GROUP BY p.city",
        "SELECT person.address, count(*), max(id) FROM t GROUP BY person.address",
        "SELECT person.address.zip % 3 AS z, person.address IS NULL AS n, count(*) FROM t GROUP BY z, n",
        "SELECT DISTINCT point.x, person.address FROM t",
        "SELECT DISTINCT person.address FROM t ORDER BY person.address",
        "SELECT DISTINCT person.address FROM t ORDER BY person.address DESC NULLS FIRST LIMIT 7",
        "SELECT a.city, n FROM (SELECT person.address AS a, count(*) AS n FROM t GROUP BY ALL) AS q WHERE a.zip > 40",
        "SELECT count(DISTINCT person.address), count(DISTINCT point), mode({'a': k // 5, 'b': point.x > 3}) FROM t WHERE id % 9 = 1",
        "SELECT k, max(person.address), min(person.address), arg_max(person.address, id), arg_min(person, id), first(point ORDER BY id DESC) FROM t GROUP BY k",
        "SELECT arg_max(person, person.age).name IS NOT NULL, arg_max(id, point), min(point) FROM t",
        "SELECT id, person.address FROM t ORDER BY person.address, id LIMIT 40",
        "SELECT id, person.address FROM t ORDER BY person.address DESC, id LIMIT 40",
        "SELECT id, person.address FROM t ORDER BY person.address NULLS FIRST, id DESC LIMIT 40",
        "SELECT id, point FROM t ORDER BY point.x DESC, id LIMIT 10 OFFSET 5",
        "SELECT id, lag(person.address) OVER (ORDER BY id), lead(person, 2) OVER (ORDER BY id) FROM t WHERE id < 100",
        "SELECT id, lag(person.address, 1, {'city': 'none', 'zip': -1}) OVER (PARTITION BY k ORDER BY id) FROM t WHERE id < 100",
        "SELECT id, first_value(person.address) OVER w, last_value(person.address IGNORE NULLS) OVER w FROM t WHERE id < 100 WINDOW w AS (PARTITION BY k ORDER BY id)",
        "SELECT id, count(*) OVER (PARTITION BY person.address), rank() OVER (ORDER BY person.address) FROM t WHERE id < 500",
        "SELECT * FROM (SELECT person.address AS a FROM t WHERE id < 20 UNION ALL SELECT {'zip': id, 'other': 'x'} FROM t WHERE id < 5) AS q",
        "SELECT person.address AS a FROM t UNION SELECT {'city': 'city 1', 'zip': 1}",
        "SELECT person.address AS a FROM t INTERSECT SELECT person.address FROM t WHERE id % 5 = 1",
        "SELECT person.address AS a FROM t EXCEPT SELECT person.address FROM t WHERE id % 5 > 1",
        "SELECT person.address AS a FROM t WHERE id < 100 EXCEPT ALL SELECT person.address FROM t WHERE id < 70",
        "SELECT t.id, u.id FROM t JOIN t AS u ON t.person.address = u.person.address AND t.id + 1 = u.k",
        "SELECT t.id, u.point FROM t JOIN t AS u ON t.id = u.point.y WHERE t.id < 100",
        "SELECT q.id, u.person FROM (SELECT * FROM t WHERE id < 50) AS q LEFT JOIN (SELECT * FROM t WHERE id % 3 = 1) AS u ON q.id = u.id",
        "SELECT q.id, u.s, u.s IS NULL, u.s.a FROM (SELECT id FROM t WHERE id < 50) AS q LEFT JOIN (SELECT id, {'a': id, 'b': 'constant'} AS s FROM t WHERE id % 3 = 1) AS u ON q.id = u.id",
        "SELECT q.s, u.s FROM (SELECT id, {'a': id} AS s FROM t WHERE id < 20) AS q FULL JOIN (SELECT id, {'a': 1, 'b': id} AS s FROM t WHERE id BETWEEN 10 AND 30) AS u ON q.id = u.id",
        "SELECT q.id, (SELECT max(u.person.age) FROM t AS u WHERE u.person.country = q.person.country AND u.id < q.k * 100) FROM (SELECT * FROM t WHERE id < 100) AS q",
        "SELECT q.id, (SELECT u.point FROM t AS u WHERE u.id = q.id + 1) FROM (SELECT * FROM t WHERE id < 100) AS q",
        "SELECT q.id FROM (SELECT * FROM t WHERE id < 1000) AS q WHERE EXISTS (SELECT * FROM t AS u WHERE u.person.address = q.person.address AND u.id = q.id + 9)",
        "SELECT q.id FROM (SELECT * FROM t WHERE id < 1000) AS q WHERE q.person.address IN (SELECT person.address FROM t WHERE id BETWEEN 50 AND 60)",
        "SELECT q.id, s FROM (SELECT * FROM t WHERE id < 100) AS q, LATERAL (SELECT {'z': q.person.address.zip + 1, 'p': q.point} AS s) AS l WHERE s.z > 10",
        "SELECT q.id, l.s FROM (SELECT * FROM t WHERE id < 100) AS q, LATERAL (SELECT u.person.address AS s FROM t AS u WHERE u.k = q.k AND u.point.x = q.point.x ORDER BY u.id LIMIT 1) AS l",
        "WITH q AS (SELECT person.address AS a, id FROM t WHERE id < 100) SELECT x.a, y.a.zip FROM q AS x JOIN q AS y ON x.id = y.id + 1",
        "WITH RECURSIVE r (n, s) AS (SELECT 1, {'a': 1, 'b': 'x'} UNION ALL SELECT n + 1, {'a': s.a * 2, 'b': s.b || 'x'} FROM r WHERE n < 6) SELECT * FROM r",
        "SELECT q FROM (SELECT id, k FROM t WHERE id < 10) AS q",
        "SELECT q.k, count(DISTINCT q), any_value(q) IS NULL FROM (SELECT id % 7 AS i, k FROM t) AS q GROUP BY q.k",
        "SELECT to_json(person), to_json(point) FROM t WHERE id < 50",
        "SELECT person::VARCHAR, point::VARCHAR FROM t WHERE id < 50",
        "SELECT string_agg(person.address::VARCHAR, ';' ORDER BY id) FROM t WHERE id < 30",
        "SELECT s FROM (VALUES ({'a': 1, 'b': NULL}), ({'a': 1, 'b': 2}), (NULL), ({'a': NULL, 'b': 1}), ({'a': NULL, 'b': NULL}), ({'a': 0, 'b': 5})) AS v (s) ORDER BY s",
        "SELECT s FROM (VALUES ({'a': 1, 'b': NULL}), ({'a': 1, 'b': 2}), (NULL), ({'a': NULL, 'b': 1}), ({'a': NULL, 'b': NULL}), ({'a': 0, 'b': 5})) AS v (s) ORDER BY s DESC",
        "SELECT person.address AS a, k, count(*) FROM t WHERE id < 200 GROUP BY ROLLUP (person.address, k)",
        "SELECT {'a': k} AS s, k, count(*), grouping({'a': k}) FROM t GROUP BY GROUPING SETS (({'a': k}), (k), ())",
        "SELECT DISTINCT ON (point.x) point.x, point FROM t ORDER BY point.x, point.y DESC",
    ]);
}

/// Files that we've written, with a folder for each value of a column. That one comes after all parts of the structs.
#[test]
fn in_folders() {
    let (engine, directory) = (engine(), Directory::new("structs-in-folders"));
    let folder = directory.0.join("t");
    let rows = "SELECT i AS id, i % 3 AS k, CASE WHEN i % 7 > 0 THEN {'a': i, 'b': {'c': 'x' || i % 10, 'l': [i, NULL]}} END AS s FROM range(5000) r(i)";
    let copied = engine.query(&format!("COPY ({rows}) TO '{}' (FORMAT parquet, PARTITION_BY (k), ROW_GROUP_SIZE 500)", folder.display())).unwrap();
    assert_eq!(copied.rows.iter().next().unwrap().next().unwrap().unwrap().to_string(), "5000");
    let files = format!("'{}/*/*.parquet'", folder.display());
    let queries = [
        format!("SELECT * FROM {files}"),
        format!("SELECT k, s.b.c, count(*), sum(s.a) FROM {files} GROUP BY ALL"),
        format!("SELECT id, s.b, k FROM {files} WHERE k = 2 AND s.a > 4000"),
        format!("SELECT count(*), count(s), count(s.b.l[2]) FROM {files} WHERE split_part(filename, '=', 2) LIKE '1%'"),
    ];
    for (query, expected) in queries.iter().zip(&expected("", &queries)) {
        check(query, engine.query(query), expected);
    }
}
