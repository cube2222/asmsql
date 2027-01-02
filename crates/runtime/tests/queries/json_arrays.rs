//! JSON with several values: rows from arrays and objects, paths such as `$.items[*].sku`, and making JSON from other values.

use crate::{
    common::*,
    conveniences::{check_errors_of, rows},
    json_values::{Data, KEYS, value},
    lines,
};
use runtime::{Engine, Filtering, MemoryColumn, MemoryTable, Options, Type};

/// Items, tags and `of` for each event. In a file, `None` is a field that isn't there.
const EVENTS: [[Option<&str>; 3]; 5] = [
    [Some(r#"[{"sku": "a", "n": 2}, {"sku": "b", "n": "3"}, {"sku": null}]"#), Some(r#"["x", "y\"z", null]"#), Some(r#"{"k": 1, "l\u0061": [true]}"#)],
    [Some("[]"), Some("[]"), Some("{}")],
    [None, None, None],
    [Some("null"), Some("null"), Some("null")],
    [Some(r#"[7, [8], {"n": 4, "sku": "c"}, "d"]"#), Some(r#"["x"]"#), Some(r#"{"items": [{"sku": "e"}], "k": {"k": 2}}"#)],
];

/// Both from a file and from memory.
fn engines() -> Vec<Engine> {
    engines_with(false)
}

fn engines_with(record: bool) -> Vec<Engine> {
    let names = ["items", "tags", "of"];
    let lines = EVENTS.iter().zip(1..).map(|(fields, id)| {
        let fields = names.iter().zip(fields).filter_map(|(name, field)| Some(format!(", \"{name}\": {}", (*field)?)));
        format!("{{\"id\": {id}{}}}\n", fields.collect::<String>())
    });
    // A null in a file is one in SQL.
    let column = |field: usize| MemoryColumn::text_as(Type::Json, &EVENTS.map(|fields| fields[field].filter(|text| *text != "null")));
    let memory = [("id".into(), MemoryColumn::int64(&[1, 2, 3, 4, 5]))].into_iter().chain((0..3).map(|field| (names[field].into(), column(field))));
    let [mut from_file, mut from_memory] = [(); 2].map(|()| make_engine(Options { record, ..options() }));
    from_file.add("t", lines::open(&from_file, LineFormat::Json, &[&lines.collect::<String>()], false).unwrap());
    from_memory.add("t", MemoryTable::new(memory.collect()));
    vec![from_file, from_memory]
}

fn check_all(queries: &[(&str, &str)]) {
    for engine in engines() {
        for (sql, expected) in queries {
            match rows(&engine, sql) {
                Ok((_, rows)) => assert_eq!(rows.join("; "), *expected, "{sql}"),
                Err(error) => panic!("{sql}: {error}"),
            }
        }
    }
}

fn check_names(queries: &[(&str, &str)]) {
    let engine = &engines()[0];
    for (sql, expected) in queries {
        assert_eq!(rows(engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")).0, *expected, "{sql}");
    }
}

#[test]
fn rows_from_arrays() {
    check_all(&[
        ("SELECT t.id, i->>'sku', (i->>'n')::INT FROM t, unnest(t.items) AS u(i) WHERE t.id < 5", "1 a 2; 1 b 3; 1 NULL NULL"),
        ("SELECT id, i FROM t, unnest(items) AS u(i) WHERE id = 5", "5 7; 5 [8]; 5 {\"n\": 4, \"sku\": \"c\"}; 5 \"d\""),
        ("SELECT id, unnest(items)->>'sku' AS s FROM t WHERE id < 5", "1 a; 1 b; 1 NULL"),
        ("SELECT id, unnest(tags) FROM t", "1 \"x\"; 1 \"y\\\"z\"; 1 null; 5 \"x\""),
        ("SELECT id, e FROM t LEFT JOIN LATERAL unnest(tags) AS u(e) ON true", "1 \"x\"; 1 \"y\\\"z\"; 1 null; 2 NULL; 3 NULL; 4 NULL; 5 \"x\""),
        ("SELECT id, value, ordinality FROM t, json_array_elements_text(tags) WITH ORDINALITY", "1 x 1; 1 y\"z 2; 1 NULL 3; 5 x 1"),
        ("SELECT id, value->'sku' FROM t, json_array_elements(items) WHERE id = 1", "1 \"a\"; 1 \"b\"; 1 null"),
        ("SELECT e->>'n' FROM t, json_array_elements(t.items) AS e WHERE id = 1", "2; 3; NULL"),
        ("SELECT e.value->>'n' FROM t, json_array_elements(t.items) AS e WHERE id = 1", "2; 3; NULL"),
        ("SELECT json_array_elements_text(tags) FROM t WHERE id = 5", "x"),
        ("SELECT json_array_elements_text(tags) AS e, count(*) FROM (SELECT * FROM t WHERE id = 5) GROUP BY tags", "x 1"),
        ("SELECT * FROM json_array_elements('[1, \"a\", null, {\"b\": [2]}]')", "1; \"a\"; null; {\"b\": [2]}"),
        ("SELECT * FROM unnest('[1, 2]'::JSON), json_array_elements_text('[\"a\", null]') ORDER BY 1, 2", "1 a; 1 NULL; 2 a; 2 NULL"),
        ("SELECT unnest('[1, 2, 3]'::JSON), unnest('[\"a\"]'::JSON)", "1 \"a\"; 2 NULL; 3 NULL"),
        ("SELECT count(*) FROM unnest('null'::JSON)", "0"),
        ("SELECT count(*), count(DISTINCT e), min(e) FROM t, json_array_elements_text(tags) AS e", "4 2 x"),
        // Keys, and both of them.
        ("SELECT id, json_object_keys(of) FROM t", "1 k; 1 la; 5 items; 5 k"),
        ("SELECT id, k FROM t, json_object_keys(of) AS k", "1 k; 1 la; 5 items; 5 k"),
        ("SELECT id, key, value FROM t, json_each(of)", "1 k 1; 1 la [true]; 5 items [{\"sku\": \"e\"}]; 5 k {\"k\": 2}"),
        ("SELECT id, e.key, e.value FROM t LEFT JOIN json_each(t.of) AS e ON true WHERE id < 5", "1 k 1; 1 la [true]; 2 NULL NULL; 3 NULL NULL; 4 NULL NULL"),
        ("SELECT id, k, v, o FROM t, json_each_text(tags) WITH ORDINALITY AS e(k, v, o)", "1 0 x 1; 1 1 y\"z 2; 1 2 NULL 3; 5 0 x 1"),
        ("SELECT id, key FROM t, json_each(items) WHERE id = 5", "5 0; 5 1; 5 2; 5 3"),
        ("SELECT id, key, value FROM t, json_each(of, '$.k') WHERE id = 5", "5 k 2"),
        ("SELECT key, sum(value::INT) FROM json_each('{\"a\": 1, \"b\": 5, \"a\": 2}') GROUP BY key ORDER BY key", "a 3; b 5"),
        ("SELECT * FROM json_each('{}')", ""),
        ("SELECT * FROM json_each(NULL)", ""),
        // Several arrays within each other.
        ("SELECT id, i, k FROM t, unnest(items) AS u(i), json_each(CASE WHEN json_type(i) = 'OBJECT' THEN i END) AS e(k, v) WHERE id = 5", "5 {\"n\": 4, \"sku\": \"c\"} n; 5 {\"n\": 4, \"sku\": \"c\"} sku"),
        ("SELECT id, (SELECT sum((i->>'n')::INT) FROM unnest(items) AS u(i)) FROM t WHERE id < 5", "1 5; 2 NULL; 3 NULL; 4 NULL"),
        ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM unnest(tags) AS u(e) WHERE e->>'$' = 'y\"z')", "1"),
    ]);
    check_names(&[
        ("SELECT * FROM unnest('[1]'::JSON)", "unnest"),
        ("SELECT * FROM json_array_elements('[1]')", "value"),
        ("SELECT * FROM json_array_elements('[1]') AS e", "value"),
        ("SELECT * FROM json_array_elements('[1]') AS e(x)", "x"),
        ("SELECT * FROM json_object_keys('{}')", "json_object_keys"),
        ("SELECT * FROM json_object_keys('{}') AS k", "k"),
        ("SELECT * FROM json_each('{}') AS e", "key value"),
        ("SELECT * FROM json_each('{}') WITH ORDINALITY", "key value ordinality"),
        ("SELECT unnest('[1]'::JSON)", "unnest('[1]'::JSON)"),
    ]);
    for engine in engines() {
        check_errors_of(&engine, &[
            ("SELECT unnest(of) FROM t", "' to JSON[]"),
            ("SELECT * FROM json_array_elements('5')", "cannot convert '5' to JSON[]"),
            ("SELECT unnest('{\"a\": 1}'::JSON)", "cannot convert '{\"a\": 1}' to JSON[]"),
            ("SELECT * FROM t, json_each(CASE WHEN id = 3 THEN '\"abc\"'::JSON END)", "'\"abc\"' is neither an object nor an array in JSON"),
            ("SELECT json_object_keys(items) FROM t", "isn't an object in JSON"),
            ("SELECT json_each(of) FROM t", "because it has 2 columns"),
            ("SELECT unnest('[1]')", "is VARCHAR and not a list"),
            ("SELECT * FROM json_each('[1', '$')", "cannot convert '[1' to JSON"),
        ]);
    }
}

#[test]
fn several_values() {
    check_all(&[
        ("SELECT id, items->'$[*].sku' FROM t", "1 [\"a\", \"b\", null]; 2 []; 3 NULL; 4 NULL; 5 [\"c\"]"),
        ("SELECT id, items->>'$[*].sku' FROM t", "1 [a, b, NULL]; 2 []; 3 NULL; 4 NULL; 5 [c]"),
        ("SELECT id, of->'$.*', of->'$..k' FROM t WHERE id IN (1, 5)", "1 [1, [true]] [1]; 5 [[{\"sku\": \"e\"}], {\"k\": 2}] [{\"k\": 2}, 2]"),
        ("SELECT id, of->'$.items[*].sku', of->'$.k[*]' FROM t", "1 [] []; 2 [] []; 3 NULL NULL; 4 NULL NULL; 5 [\"e\"] []"),
        // If there's nothing at `items`, the whole value is null, but with a path that includes it, nothing matches.
        ("SELECT id, of->'items'->'$[*].sku' FROM t", "1 NULL; 2 NULL; 3 NULL; 4 NULL; 5 [\"e\"]"),
        ("SELECT id, unnest(items->>'$[*].sku') FROM t", "1 a; 1 b; 1 NULL; 5 c"),
        ("SELECT id, len(items->'$[*].n'), (items->'$[*].n')::INT[] FROM t", "1 2 [2, 3]; 2 0 []; 3 NULL NULL; 4 NULL NULL; 5 1 [4]"),
        ("SELECT id FROM t WHERE list_contains(items->>'$[*].sku', 'c')", "5"),
        ("SELECT json_type(items, '$[*]'), json_array_length(items, '$[*]') FROM t WHERE id = 5", "[UBIGINT, ARRAY, OBJECT, VARCHAR] [0, 1, 0, 0]"),
        ("SELECT id, json_exists(items, '$[*].sku'), json_exists(items, '$[0]') FROM t", "1 true true; 2 false false; 3 NULL NULL; 4 NULL NULL; 5 true true"),
        ("SELECT json_extract('{\"a\": 1, \"b\": \"x\"}', ['a', '$.b', 'c'])", "[1, \"x\", NULL]"),
        ("SELECT id, json_extract_string(items, ['$[0].sku', '$[-1].sku']) FROM t WHERE id < 4", "1 [a, NULL]; 2 [NULL, NULL]; 3 NULL"),
        ("SELECT of->['k', 'la'] FROM t WHERE id = 1", "[1, [true]]"),
        // From PostgreSQL. A number can be a key or a place.
        ("SELECT id, items #> '{0,sku}', items #>> '{-1, sku}' FROM t WHERE id IN (1, 5)", "1 \"a\" NULL; 5 NULL NULL"),
        ("SELECT '{\"a\": {\"1\": \"key\", \"x,y\": [5]}}'::JSON #>> '{a,1}', '{\"a\": [\"p\", \"q\"]}'::JSON #>> '{a,1}', '{\"a\": {\"x,y\": [5]}}'::JSON #> '{a,\"x,y\",0}'", "key q 5"),
        ("SELECT '{\"a\": 5}'::JSON #> '{}', '{\"a\": 5}'::JSON #>> ARRAY['a'], '{\"a\": 5}'::JSON #>> '{a}' = '5', '{\"a\": 5}'::JSON #>> '{a}'::INT + 1", "{\"a\": 5} 5 true 6"),
        ("SELECT json_extract_path(items, '0', 'sku'), json_extract_path_text(items, '1', 'sku') FROM t WHERE id = 1", "\"a\" b"),
    ]);
    for engine in engines() {
        check_errors_of(&engine, &[
            ("SELECT json_extract(items, ['$[*]', 'a']) FROM t", "a path in a list can only lead to a single value"),
            ("SELECT items->'$[**]' FROM t", "the path `$[**]`"),
            ("SELECT items #> 'a' FROM t", "only a constant such as"),
            ("SELECT items #> '{1,2,3,4,5}' FROM t", "so many numbers"),
        ]);
    }
}

#[test]
fn about_values() {
    check_all(&[
        ("SELECT id, json_keys(of), json_keys(items) FROM t", "1 [k, la] []; 2 [] []; 3 NULL NULL; 4 NULL NULL; 5 [items, k] []"),
        ("SELECT json_keys(of, '$.k'), json_keys(of, 'nothing'), json_keys(of, '$.*') FROM t WHERE id = 5", "[k] NULL [[], [k]]"),
        ("SELECT DISTINCT unnest(json_keys(of)) AS k FROM t ORDER BY k", "items; k; la"),
        ("SELECT json_typeof(value) FROM json_array_elements('[1, 1.5, -2e3, \"x\", true, false, null, [], {}]')", "number; number; number; string; boolean; boolean; null; array; object"),
        ("SELECT id, json_typeof(items), json_array_length(items) FROM t", "1 array 3; 2 array 0; 3 NULL NULL; 4 NULL NULL; 5 array 4"),
        ("SELECT id, json_contains(items, '\"b\"'), json_contains(of, '{\"k\": 1}'), json_contains(tags, 'null'), json_contains(of, '\"la\"') FROM t", "1 true true true false; 2 false false false false; 3 NULL NULL NULL NULL; 4 NULL NULL NULL NULL; 5 false false false false"),
        ("SELECT json_contains('{\"a\": {\"b\": 1, \"c\": [1, 2]}}', '{\"c\": [2]}'), json_contains('[1, 1]', '[1, 1, 1]'), json_contains('[1]', '[1, 2]'), json_contains('[[1]]', '[1]'), json_contains('[]', '[]'), json_contains('5', '{}')", "true true false true true false"),
        ("SELECT json_contains('{\"a\": 1.0}', '1'), json_contains('{\"a\": \"\\u0061%_\"}', '\"a%_\"'), json_contains('[1e0]', '1.0'), json_contains('[-0, 17]', '0'), json_contains('[10]', '1'), json_contains('[\"ab\"]', '\"a\"')", "false true true true false false"),
        ("SELECT json_value(of, '$.k'), json_value(of, '$.items'), json_value(items, '$[2].sku') FROM t WHERE id = 5", "NULL NULL c"),
    ]);
}

#[test]
fn making() {
    check_all(&[
        ("SELECT to_json(5), to_json(1.50), to_json('a\"b\\c\n'), to_json(true), to_json(NULL), to_json(DATE '2024-01-01'), to_json(TIMESTAMP '2024-01-01 10:00:00.5'), to_json(TIME '10:00')", "5 1.50 \"a\\\"b\\\\c\\n\" true NULL \"2024-01-01\" \"2024-01-01 10:00:00.5\" \"10:00:00\""),
        ("SELECT to_json(1e300), to_json(1.0::DOUBLE), to_json(0.1::REAL), to_json(-0.0::DOUBLE), to_json('nan'::DOUBLE), to_json('-inf'::REAL)", "1e+300 1.0 0.1 -0.0 null null"),
        ("SELECT to_json([1, NULL, 3]), to_json(['a', NULL, 'b\"']), to_json([[1], []]), to_json([]::INT[]), to_json([DATE '2024-01-01'])", "[1,null,3] [\"a\",null,\"b\\\"\"] [[1],[]] [] [\"2024-01-01\"]"),
        ("SELECT to_json(TIME_NS '10:00:00.123456789'), to_json('2024-01-01 10:00:00+00'::TIMESTAMPTZ), (SELECT to_json(sum(x)) FROM (VALUES (99999999999999999.9::DECIMAL(18, 1))) t(x), range(100))", "\"10:00:00.123456789\" \"2024-01-01 10:00:00+00\" 9999999999999999990.0"),
        ("SELECT to_json(INTERVAL '1 day'), to_json('[1, 2]'), to_json('[1, 2]'::JSON)", "\"1 day\" \"[1, 2]\" [1, 2]"),
        ("SELECT json_object('a', 1, 'b', 'x', 'c', NULL), json_object(), json_object('a', 1, 'a', 2), json_build_object(5, [1.5])", "{\"a\":1,\"b\":\"x\",\"c\":null} {} {\"a\":1,\"a\":2} {\"5\":[1.5]}"),
        ("SELECT json_array(1, 'x', NULL, [1]), json_array(), json_build_array(true)", "[1,\"x\",null,[1]] [] [true]"),
        ("SELECT json_object('id', id, 'tags', tags, 'sku', items->'$[0].sku', 'of', json_object('n', id * 2)) FROM t WHERE id IN (1, 3)", "{\"id\":1,\"tags\":[\"x\", \"y\\\"z\", null],\"sku\":\"a\",\"of\":{\"n\":2}}; {\"id\":3,\"tags\":null,\"sku\":null,\"of\":{\"n\":6}}"),
        ("SELECT json_group_array(id), json_agg(id ORDER BY id DESC), json_group_array(id) FILTER (WHERE id > 3), json_group_array(id) FILTER (WHERE id > 5) FROM t", "[1,2,3,4,5] [5,4,3,2,1] [4,5] NULL"),
        ("SELECT json_group_array(tags->>0), json_group_array(tags->0), json_group_array(DISTINCT id % 2) FROM t", "[\"x\",null,null,null,\"x\"] [\"x\",null,null,null,\"x\"] [1,0]"),
        ("SELECT json_group_object('k' || id, id * 1.5), json_object_agg(id, NULL) FROM t WHERE id < 3", "{\"k1\":1.5,\"k2\":3.0} {\"1\":null,\"2\":null}"),
        ("SELECT id % 2 AS odd, json_group_array(json_object('id', id, 'n', json_array_length(items)) ORDER BY id) FROM t GROUP BY odd ORDER BY odd", "0 [{\"id\":2,\"n\":0},{\"id\":4,\"n\":null}]; 1 [{\"id\":1,\"n\":3},{\"id\":3,\"n\":null},{\"id\":5,\"n\":4}]"),
        // As in standard SQL, and whole rows.
        ("SELECT json_object('a': 1, 'b': NULL, 'c' VALUE 'x'), json_object('a': id NULL ON NULL) FROM t WHERE id = 2", "{\"a\":1,\"b\":null,\"c\":\"x\"} {\"a\":2}"),
        ("SELECT to_json({'a': 1, 'b': {'c': 'x'}}), json_group_array({'a': 1}), json_object('x', {'y': 2})", "{\"a\":1,\"b\":{\"c\":\"x\"}} [{\"a\":1}] {\"x\":{\"y\":2}}"),
        ("SELECT row_to_json(x), to_json(x) FROM (SELECT id, id > 1 AS more FROM t WHERE id < 3) x", "{\"id\":1,\"more\":false} {\"id\":1,\"more\":false}; {\"id\":2,\"more\":true} {\"id\":2,\"more\":true}"),
        ("SELECT json_agg(x ORDER BY id DESC) FROM (SELECT id, NULL AS n FROM t WHERE id < 3) x", "[{\"id\":2,\"n\":null},{\"id\":1,\"n\":null}]"),
        ("SELECT a.id, (SELECT json_agg(b) FROM (SELECT id, id // 2 AS half FROM t) b WHERE b.half = a.id) FROM t a WHERE a.id < 4", "1 [{\"id\":2,\"half\":1},{\"id\":3,\"half\":1}]; 2 [{\"id\":4,\"half\":2},{\"id\":5,\"half\":2}]; 3 NULL"),
        // A column comes first.
        ("SELECT to_json(id) FROM (SELECT id FROM t WHERE id = 1) id", "1"),
        // What's made can be read again.
        ("SELECT json_object('a\"\\', e)->>'$.\"a\\\"\\\\\"' = e FROM t, json_array_elements_text(tags) AS e WHERE e IS NOT NULL", "true; true; true"),
        ("SELECT json_valid(json_group_array(of)), json_group_array(of)::JSON->4->>'$.k.k' FROM t", "true 2"),
    ]);
    check_errors_of(&engines()[1], &[
        ("SELECT json_object('a')", "the last key has no value"),
        ("SELECT json_object(NULL, 1)", "the key of a value in JSON can't be null"),
        ("SELECT json_group_object(tags->>0, id) FROM t", "the key of a value in JSON can't be null"),
        ("SELECT json_group_object(id) FROM t", "it needs a key and a value"),
    ]);
}

/// What only PostgreSQL has. All of these have the same result there.
#[test]
fn operators_of_postgres() {
    let constants = [
        ("'[1, [2, 3], {\"a\": 5, \"b\": [1.0]}]'::JSON @> '[[2]]'", "true"),
        ("'[1, [2, 3]]'::JSON @> '2'", "false"),
        ("'[1, 2]'::JSON @> '2'", "true"),
        ("'[1, 2]'::JSON @> '1.0'", "true"),
        ("'{\"a\": {\"b\": 1, \"c\": 2}}'::JSON @> '{\"a\": {\"b\": 1}}'", "true"),
        ("'{\"a\": {\"b\": 1}}'::JSON @> '{\"b\": 1}'", "false"),
        ("'[[1, 2]]'::JSON @> '[1]'", "false"),
        ("'\"x\"'::JSON @> '\"x\"'", "true"),
        ("'\"x\"'::JSON @> '[\"x\"]'", "false"),
        ("'[]'::JSON @> '[]'", "true"),
        ("'{\"a\": 1}'::JSON @> '{}'", "true"),
        ("'[1]'::JSON @> '{}'", "false"),
        ("'[{\"a\": 1, \"b\": 2}]'::JSON @> '[{\"b\": 2}]'", "true"),
        ("'2'::JSON <@ '[1, 2]'", "true"),
        ("NULL::JSON @> '1'", "NULL"),
        ("'{\"a\": 1, \"b\": null}'::JSON ? 'b'", "true"),
        ("'[\"a\", 1]'::JSON ? 'a'", "true"),
        ("'[\"a\", 1]'::JSON ? '1'", "false"),
        ("'\"a\"'::JSON ? 'a'", "true"),
        ("'{\"a\": {\"c\": 1}}'::JSON ? 'c'", "false"),
        ("'5'::JSON ? '5'", "false"),
        ("'{\"a\": 1}'::JSON ?| ARRAY['x', 'a']", "true"),
        ("'{\"a\": 1}'::JSON ?& ARRAY['x', 'a']", "false"),
        ("'{\"a\": 1, \"x\": 2}'::JSON ?& '{x,a}'", "true"),
        ("NULL::JSON ? 'a'", "NULL"),
        ("'{\"a\": 1}'::JSON ?& '{}'", "true"),
        ("'{\"a\": 1}'::JSON ?| '{}'", "false"),
        ("'{\"a\": {\"b\": 1}}'::JSON->'a' ? 'b' = true AND 1 = 1", "true"),
        ("'{\"a\": 1}' IS JSON", "true"),
        ("'{a}' IS JSON", "false"),
        ("'[1]' IS JSON ARRAY", "true"),
        ("'5' IS JSON SCALAR", "true"),
        ("'null' IS JSON SCALAR", "true"),
        ("'{}' IS JSON OBJECT", "true"),
        ("'x' IS JSON OBJECT", "false"),
        ("'x' IS NOT JSON", "true"),
        ("NULL IS JSON", "NULL"),
        ("'[1]' IS NOT JSON OBJECT", "true"),
        ("'5' IS JSON VALUE WITHOUT UNIQUE KEYS", "true"),
        ("json_path_query_first('{\"a\": [1, 2]}', '$.a[*]')", "1"),
        ("json_path_query_first('{\"a\": [1, 2]}', '$.x')", "NULL"),
        ("json_path_query_array(NULL, '$.x')", "NULL"),
        ("json_path_exists('{\"a\": [1, 2]}', '$.a[*]')", "true"),
        ("json_path_exists('{\"a\": [1, 2]}', '$.a[*] ? (@ > 2)')", "false"),
        ("'{\"a\": [1, 2]}'::JSON @? '$.a[*] ? (@ > 1)'", "true"),
        ("'{\"a\": [1, 2]}'::JSON @? '$.a[*] ? (@ > 1)' = false", "false"),
        ("'{\"a\": [1, 2]}'::JSON @@ '$.a[*] > 1'", "true"),
        ("'{\"a\": [1, 2]}'::JSON @@ '$.a[*] > 2 || $.b == 1'", "false"),
        ("'[]'::JSON @@ '$ == 1'", "false"),
        ("'{\"a\": \"x\"}'::JSON @@ '$.a > 2'", "NULL"),
        ("NULL::JSON @@ '$.a > 2'", "NULL"),
        ("json_path_match('{\"a\": {\"b\": 7}}', 'exists($.a ? (@.b == 7))')", "true"),
        ("json_path_query_first('{\"a\": [{\"n\": 5, \"s\": \"x\"}, {\"n\": 6, \"s\": \"y\"}]}', '$.a[*] ? (@.n > 5).s')", "\"y\""),
        // Here, `$` is the value of the column, and not what the first path leads to.
        ("json_path_query_first('{\"a\": {\"b\": [1, 2], \"m\": 1}, \"m\": 0}'::JSON->'a', '$.b[*] ? (@ > $.m)')", "2"),
    ];
    // Without spaces, as we write it.
    let written = [
        ("json_path_query_array('{\"a\": [1, 2]}', '$.a[*]')", "[1,2]"),
        ("json_path_query_array('{\"a\": [1,2]}', '$.a')", "[[1,2]]"),
        ("json_path_query_array('{\"a\": [1, 2]}', '$.x')", "[]"),
    ];
    let engine = engine();
    for (sql, expected) in constants.into_iter().chain(written) {
        assert_eq!(rows(&engine, &format!("SELECT {sql}")).unwrap_or_else(|error| panic!("{sql}: {error}")).1, [expected], "{sql}");
    }
    check_all(&[
        ("SELECT id FROM t WHERE items @> '[{\"sku\": \"b\"}]'", "1"),
        ("SELECT id FROM t WHERE of @> '{\"k\": 1}' OR tags @> '\"x\"'", "1; 5"),
        ("SELECT id, tags ? 'x', of ? 'la', of ?| ARRAY['items', 'la'], of ?& ARRAY['items', 'k'] FROM t", "1 true true true false; 2 false false false false; 3 NULL NULL NULL NULL; 4 NULL NULL NULL NULL; 5 true false true true"),
        ("SELECT id, items IS JSON ARRAY, of IS JSON ARRAY FROM t", "1 true false; 2 true false; 3 NULL NULL; 4 NULL NULL; 5 true false"),
        ("SELECT id, s FROM t, json_path_query(items, '$[*].sku') AS s", "1 \"a\"; 1 \"b\"; 1 null; 5 \"c\""),
        ("SELECT id, s FROM t, json_path_query(items, '$[*] ? (@.sku == \"b\" || @.n == 4).n') AS s", "1 \"3\"; 5 4"),
        ("SELECT id FROM t WHERE items @? '$[*] ? (@.n == $[0].n)'", "1"),
        ("SELECT id, items @? '$[*] ? (@.n == $[0].n)', items @? '$[*] ? (@.n == 4)', of @@ '$.k == 1' FROM t", "1 true false true; 2 false false false; 3 NULL NULL NULL; 4 NULL NULL NULL; 5 false true NULL"),
        ("SELECT id FROM t WHERE tags @@ '$ like_regex \"^y\"' OR of @@ '$.k.k == 2'", "1; 5"),
        ("SELECT json_path_query(items, '$[0].sku') FROM t", "\"a\""),
        // A path of DuckDB. For `->`, it's a key, as in PostgreSQL.
        ("SELECT json_extract('{\"a\": [5, {\"b/c\": 6}]}', '/a/1/b~1c'), json_extract_string('{\"a\": [5]}', '/a/0'), json_exists('{\"a\": 1}', '/a'), '{\"/a\": 1}'::JSON->'/a', '{\"a\": 1}'::JSON->'/a'", "6 5 true 1 NULL"),
    ]);
    check_errors_of(&engine, &[
        ("SELECT json_path_exists('[1]', '$[*] ? (@.size() > 1)')", "methods such as `size()` aren't supported"),
        ("SELECT '[1]'::JSON @@ '$[*]'", "there's no comparison"),
        ("SELECT '[1]'::JSON @> x FROM (VALUES ('1')) t(x)", "it can only look for a constant"),
        ("SELECT [1, 2] @> '1'", "it's about INTEGER[] and not JSON"),
        ("SELECT '[1]'::JSON ? x FROM (VALUES ('1')) t(x)", "it can only look for constants"),
        ("SELECT '{\"a\": 1}' IS JSON WITH UNIQUE KEYS", "not supported"),
    ]);
}

/// Operators and functions that change values. Apart from spaces, the results are the ones of PostgreSQL or DuckDB.
#[test]
fn changing() {
    let of_postgres = [
        ("'{\"a\": 1, \"b\": 2}'::JSON || '{\"b\": 3, \"c\": 4}'::JSON", "{\"a\":1,\"b\":3,\"c\":4}"),
        ("'{\"a\": 1}'::JSON || '{\"b\": [2, 3]}'", "{\"a\":1,\"b\":[2,3]}"),
        ("'[1, 2]'::JSON || '5'::JSON", "[1,2,5]"),
        ("'[1, 2]'::JSON || NULL::JSON", "NULL"),
        ("'{\"a\": 1, \"b\": 2}'::JSON - 'a'", "{\"b\":2}"),
        ("'{\"a\": 1, \"b\": 2, \"c\": 3}'::JSON - 'a' - 'c'", "{\"b\":2}"),
        ("'{\"a\": 1, \"b\": 2, \"c\": 3}'::JSON - ARRAY['a', 'x', 'c']", "{\"b\":2}"),
        ("'[\"a\", \"b\", \"a\"]'::JSON - 'a'", "[\"b\"]"),
        ("'[\"a\", \"b\", \"c\"]'::JSON - 1", "[\"a\",\"c\"]"),
        ("'[\"a\", \"b\", \"c\"]'::JSON - (-1)", "[\"a\",\"b\"]"),
        ("'[\"a\"]'::JSON - NULL", "NULL"),
        ("'{\"a\": {\"b\": [1, 2, 3]}}'::JSON #- '{a,b,1}'", "{\"a\":{\"b\":[1,3]}}"),
        ("'{\"a\": {\"b\": 1, \"1\": 2}}'::JSON #- ARRAY['a', '1']", "{\"a\":{\"b\":1}}"),
        ("'{\"a\": {\"b\": 1}}'::JSON #- '{a,b}' || '{\"c\": 2}'", "{\"a\":{},\"c\":2}"),
        ("json_set('{\"a\": 1}', '{a}', '2')", "{\"a\":2}"),
        ("json_set('{\"a\": 1}', '{b}', '\"x\"', false)", "{\"a\":1}"),
        ("json_set('{\"a\": 1}', '{b}', to_json('x'::TEXT), true)", "{\"a\":1,\"b\":\"x\"}"),
        ("json_set('{\"a\": 1}', '{a}', NULL)", "NULL"),
        ("json_set('{\"a\": [1, 2]}', ARRAY['a', '-1'], json_build_object('n', 1 + 1))", "{\"a\":[1,{\"n\":2}]}"),
        ("json_insert('{\"a\": [0, 1]}', '{a,1}', '\"new\"')", "{\"a\":[0,\"new\",1]}"),
        ("json_insert('{\"a\": [0, 1]}', '{a,1}', '\"new\"', true)", "{\"a\":[0,1,\"new\"]}"),
        ("json_strip_nulls('{\"a\": null, \"b\": [null, {\"c\": null}]}')", "{\"b\":[null,{}]}"),
        ("length(json_pretty('{\"a\": [1]}'))", "30"),
    ];
    let of_duckdb = [
        ("json_set('{\"a\": 1}', '$.b.c', '5'::JSON)", "{\"a\":1,\"b\":{\"c\":5}}"),
        ("json_set('[1, 2]', '$[#]', '5'::JSON)", "[1,2,5]"),
        ("json_set('[1, 2]', '$[#-1]', '5'::JSON)", "[1,5]"),
        ("json_set('{\"a\": 1}', '/a', to_json('text'))", "{\"a\":\"text\"}"),
        ("json_set('{\"a\": 1}', 'a', '7'::JSON)", "{\"a\":7}"),
        ("json_set('{\"a\": 1}', '$', '7'::JSON)", "7"),
        ("json_insert('{\"a\": 1}', '$.a', '5'::JSON)", "{\"a\":1}"),
        ("json_insert('{\"a\":1}', '$', '5'::JSON)", "{\"a\":1}"),
        ("json_replace('{\"a\": 1}', '$.b', '5'::JSON)", "{\"a\":1}"),
        ("json_remove('{\"a\": 1, \"b\": [1, 2]}', '$.b[0]')", "{\"a\":1,\"b\":[2]}"),
        ("json_remove('{\"a\": 1}', '$')", "NULL"),
        ("json_merge_patch('{\"a\": {\"x\": 1}, \"b\": 2}', '{\"a\": {\"y\": 2}, \"b\": null}')", "{\"a\":{\"x\":1,\"y\":2}}"),
        ("json_merge_patch('{\"a\": 1}', '{\"b\": 2}', '{\"c\": 3}')", "{\"a\":1,\"b\":2,\"c\":3}"),
        ("json_merge_patch(NULL, '{\"a\": 1}')", "{\"a\":1}"),
        ("json_merge_patch('{\"a\": 1}', NULL)", "NULL"),
        ("json_pretty('{\"a\": 1}')", "{\n    \"a\": 1\n}"),
    ];
    // DuckDB only takes values in JSON, and a single one.
    let only_here = [
        ("json_set('{\"a\": 1}', '$.a', 5, '$.b', 1.5)", "{\"a\":5,\"b\":1.5}"),
        ("json_remove('{\"a\": 1, \"b\": 2, \"c\": 3}', '$.a', '$.b')", "{\"c\":3}"),
        // Each path says how it works.
        ("json_set('{\"a\": [1, 2]}', '{a,0}', 5, '$.b.c', 6, '{d,e}', 7)", "{\"a\":[5,2],\"b\":{\"c\":6}}"),
        ("json_insert('[1, 2]', '{1}', 5, '$[0]', 6)", "[1,5,2]"),
        ("json_replace('{\"a\": 1}', '{a}', 5, ARRAY['b'], 6)", "{\"a\":5}"),
        // That's a text, as in DuckDB. PostgreSQL has an error for it.
        ("'[1, 2]'::JSON || ' and more'", "[1, 2] and more"),
        ("'JSON: ' || '[1, 2]'::JSON", "JSON: [1, 2]"),
    ];
    let engine = engine();
    for (sql, expected) in of_postgres.into_iter().chain(of_duckdb).chain(only_here) {
        assert_eq!(rows(&engine, &format!("SELECT {sql}")).unwrap_or_else(|error| panic!("{sql}: {error}")).1, [expected], "{sql}");
    }
    check_all(&[
        ("SELECT id, of - 'k' FROM t", "1 {\"l\\u0061\":[true]}; 2 {}; 3 NULL; 4 NULL; 5 {\"items\":[{\"sku\":\"e\"}]}"),
        ("SELECT id, of - ('l' || 'a') || json_build_object('id', id) FROM t WHERE id < 4", "1 {\"k\":1,\"id\":1}; 2 {\"id\":2}; 3 NULL"),
        ("SELECT id, (items || tags) - 0 FROM t WHERE id <> 1", "2 []; 3 NULL; 4 NULL; 5 [[8],{\"n\":4,\"sku\":\"c\"},\"d\",\"x\"]"),
        ("SELECT id, json_set(of, ARRAY['k'], to_json(id * 10))->>'k' AS k FROM t ORDER BY k DESC", "5 50; 2 20; 1 10; 3 NULL; 4 NULL"),
        ("SELECT id, items - (id - 1)::INT FROM t WHERE id = 5", "5 [7,[8],{\"n\":4,\"sku\":\"c\"},\"d\"]"),
        ("SELECT json_merge_patch(of, json_object('id', id)) FROM t WHERE id > 1", "{\"id\":2}; {\"id\":3}; {\"id\":4}; {\"items\":[{\"sku\":\"e\"}],\"k\":{\"k\":2},\"id\":5}"),
        ("SELECT id FROM t WHERE json_remove(of, '$.k') = '{}'::JSON", "2"),
    ]);
    check_errors_of(&engine, &[
        ("SELECT '5'::JSON - 'a'", "is neither an object nor an array"),
        ("SELECT '{\"a\": 1}'::JSON - 1", "to JSON[]"),
        ("SELECT '5'::JSON #- '{a}'", "is neither an object nor an array"),
        ("SELECT '[]'::JSON #- 'a'", "isn't a path such as"),
        ("SELECT json_set('5', '{a}', '1')", "is neither an object nor an array"),
        ("SELECT json_set('{}', '{a}', 'x')", "`x` isn't JSON"),
        ("SELECT json_set('[1]', '$[*]', 5)", "can lead to several values"),
        ("SELECT json_set('{}', k, '1') FROM (VALUES ('$.a')) t(k)", "a path is a constant or a list of texts, and not VARCHAR"),
        ("SELECT '[1]'::JSON - 1.5", "neither a key nor a place"),
        ("SELECT '[1]'::JSON + 1", "calculating with JSON"),
    ]);
}

/// PostgreSQL's other type compares values, and not how they're written. So everything that would make one is an error that says what there is.
#[test]
fn no_jsonb() {
    check_errors_of(&engines()[1], &[
        ("SELECT '1'::JSONB", "there's no type `JSONB`, only `JSON`, which compares values by how they're written"),
        ("SELECT CAST(items AS JSONB[]) FROM t", "there's no type `JSONB`"),
        ("SELECT TRY_CAST('1' AS JSONB)", "there's no type `JSONB`"),
        ("SELECT * FROM json_to_recordset('[{\"a\": 1}]') AS x(a JSONB)", "there's no type `JSONB`"),
        ("SELECT Jsonb_Agg(id) FROM t", "there's no `jsonb_agg`, only `json_agg`, because there's no type `JSONB`"),
        ("SELECT to_jsonb(id) FROM t", "only `to_json`"),
        ("SELECT id FROM t WHERE jsonb_typeof(items) = 'array'", "only `json_typeof`"),
        ("SELECT jsonb_object_agg(id, id) OVER () FROM t", "only `json_object_agg`"),
        ("SELECT * FROM jsonb_array_elements('[1]')", "only `json_array_elements`"),
        ("SELECT id FROM t, jsonb_to_recordset(items) AS x(sku TEXT)", "only `json_to_recordset`"),
        ("WITH a AS (SELECT (SELECT jsonb_set(of, '{k}', '1')) FROM t) SELECT * FROM a", "only `json_set`"),
    ]);
}

/// Arrays with names and types for the fields of their items.
#[test]
fn as_tables() {
    check_all(&[
        ("SELECT * FROM json_to_recordset('[{\"a\": 1, \"b\": \"x\", \"c\": [1, 2], \"d\": {\"e\":1}}, {\"a\": \"2\", \"B\": 1}, {}]') AS x(a INT, b TEXT, c JSON, d TEXT)", "1 x [1, 2] {\"e\":1}; 2 NULL NULL NULL; NULL NULL NULL NULL"),
        ("SELECT * FROM json_to_record('{\"a\": 1, \"b\": null}') AS x(a INT, b TEXT, c DATE)", "1 NULL NULL"),
        ("SELECT id, x.sku, x.n + 1 FROM t, json_to_recordset(items) AS x(sku TEXT, n INT) WHERE id < 5", "1 a 3; 1 b 4; 1 NULL NULL"),
        ("SELECT t.id, x.* FROM t LEFT JOIN json_to_recordset(t.items) AS x(sku TEXT, n INT) ON true WHERE t.id < 5", "1 a 2; 1 b 3; 1 NULL NULL; 2 NULL NULL; 3 NULL NULL; 4 NULL NULL"),
        ("SELECT id, x.k, x.items FROM t, json_to_record(of) AS x(k JSON, items JSON[]) WHERE id IN (3, 5)", "3 NULL NULL; 5 {\"k\": 2} [{\"sku\": \"e\"}]"),
        (
            "SELECT * FROM JSON_TABLE('{\"o\": 7, \"i\": [{\"a\": 1, \"b\": [1]}, {\"a\": \"x\", \"b\": \"t\"}]}'::JSON, '$.i[*]' COLUMNS (nr FOR ORDINALITY, a INT PATH '$.a', b TEXT PATH '$.b', has BOOLEAN EXISTS PATH '$.b[0]', c JSON PATH '$.b')) t",
            "1 1 NULL true [1]; 2 NULL t false \"t\"",
        ),
        ("SELECT * FROM JSON_TABLE('{\"i\": [1, 2]}'::JSON, '$.i' COLUMNS (c JSON PATH '$')) t", "[1, 2]"),
        ("SELECT count(*) FROM JSON_TABLE('{\"i\": [1, 2]}'::JSON, '$.x' COLUMNS (c JSON PATH '$')) t", "0"),
        ("SELECT id, sku, n FROM t, JSON_TABLE(items, '$[*]' COLUMNS (sku TEXT PATH '$.sku', n INT PATH '$.n' NULL ON EMPTY NULL ON ERROR)) AS j WHERE n > 2", "1 b 3; 5 c 4"),
        ("SELECT id, nr, sku FROM t LEFT JOIN JSON_TABLE(items, '$[*]' COLUMNS (nr FOR ORDINALITY, sku TEXT PATH '$.sku')) AS j ON true WHERE id < 4", "1 1 a; 1 2 b; 1 3 NULL; 2 NULL NULL; 3 NULL NULL"),
        // Several in one query.
        ("SELECT a.x, b.y FROM json_to_recordset('[{\"x\": 1}, {\"x\": 2}]') AS a(x INT), json_to_recordset('[{\"y\": 2}, {\"y\": 3}]') AS b(y INT) WHERE a.x = b.y", "2 2"),
    ]);
    check_errors_of(&engines()[1], &[
        ("SELECT * FROM json_to_recordset('[{\"a\": \"x\"}]') AS x(a INT)", "cannot convert 'x' to INTEGER"),
        ("SELECT * FROM json_to_recordset('[{\"a\": 1}]') AS x", "json_to_recordset"),
        ("SELECT * FROM JSON_TABLE('[1]', '$[*]' COLUMNS (a INT PATH '$' ERROR ON ERROR)) t", "not supported"),
    ]);
}

/// Subqueries that only calculate something for each value of a list are the same as `unnest` itself. That's faster, but must not change anything else.
#[test]
fn lateral_subqueries() {
    let same = [
        ("SELECT id, x.s, x.n FROM t, LATERAL (SELECT i->>'sku' AS s, (i->>'n')::INT AS n FROM unnest(t.items) AS u(i)) x WHERE id < 5", "1 a 2; 1 b 3; 1 NULL NULL", true),
        ("SELECT id, x.s FROM t CROSS JOIN LATERAL (SELECT i->>'sku' AS s FROM unnest(items) AS u(i) WHERE (i->>'n')::INT > 2) x WHERE id < 5", "1 b", true),
        ("SELECT id, x.s FROM t JOIN LATERAL (SELECT i->>'sku' AS s FROM unnest(items) AS u(i)) x ON x.s <> 'a' WHERE id < 5", "1 b", true),
        ("SELECT id, x.* FROM t, LATERAL (SELECT *, id * 2 AS twice FROM unnest(t.tags) WITH ORDINALITY AS u(e, nr)) x", "1 \"x\" 1 2; 1 \"y\\\"z\" 2 2; 1 null 3 2; 5 \"x\" 1 10", true),
        ("SELECT id, x.s FROM t LEFT JOIN LATERAL (SELECT i->>'sku' AS s FROM unnest(items) AS u(i)) x ON true WHERE id IN (1, 2)", "1 a; 1 b; 1 NULL; 2 NULL", true),
        ("SELECT id, x.c FROM t LEFT JOIN LATERAL (SELECT (SELECT 1) AS c FROM unnest(items) AS u(i)) x ON true WHERE id IN (2, 5)", "2 NULL; 5 1; 5 1; 5 1; 5 1", false),
        // These have to stay null without a value.
        ("SELECT id, x.c, x.s FROM t LEFT JOIN LATERAL (SELECT 1 AS c, coalesce(i->>'sku', '?') AS s FROM unnest(items) AS u(i)) x ON true WHERE id IN (1, 2)", "1 1 a; 1 1 b; 1 1 ?; 2 NULL NULL", false),
        ("SELECT id, x.s FROM t LEFT JOIN LATERAL (SELECT i->>'sku' AS s FROM unnest(items) AS u(i) WHERE i->>'sku' = 'a') x ON true WHERE id IN (1, 2)", "1 a; 2 NULL", false),
        // A function of the list.
        ("SELECT id, x.c FROM t, LATERAL (SELECT count(*) AS c FROM unnest(items) AS u(i)) x WHERE id < 4", "1 3; 2 0; 3 0", true),
        // Something is in the way.
        ("SELECT id, x.i FROM t, LATERAL (SELECT i FROM unnest(items) AS u(i) LIMIT 1) x WHERE id = 1", "1 {\"sku\": \"a\", \"n\": 2}", false),
        ("SELECT t.id, x.id FROM t, LATERAL (SELECT id FROM unnest(t.tags) AS u(id)) x WHERE t.id = 5", "5 \"x\"", false),
        ("SELECT u.id, x.e FROM t u, LATERAL (SELECT u.e FROM unnest(u.tags) AS u(e)) x WHERE u.id = 5", "5 \"x\"", false),
    ];
    for engine in engines_with(true) {
        for (sql, expected, is_merged) in same {
            let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let found: Vec<String> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect();
            let sorted = |mut rows: Vec<String>| { rows.sort(); rows };
            assert_eq!(sorted(found), sorted(expected.split("; ").map(String::from).collect()), "{sql}");
            let joins = result.record.iter().filter(|note| [" ⋈ ", " left "].iter().any(|join| note.text.contains(join))).count();
            assert_eq!(joins == 0, is_merged, "{sql}: {:?}", result.record);
        }
    }
}

/// Every string is the same after writing and reading it, and DuckDB writes it in the same way, apart from the case of letters in escapes.
#[test]
fn strings_with_all_bytes() {
    let mut random = Random(5);
    let texts: Vec<String> = (0..3000).map(|i| {
        let plain = "0123456789 some text without anything special";
        let mut text: String = plain[..random.below(plain.len())].into();
        text.push(char::from_u32(i % 0x300).unwrap());
        text + &plain[..random.below(20)] + random.pick(&["", "\"", "\\", "\n", "\u{1f}"])
    }).collect();
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("s".into(), MemoryColumn::text(&texts.iter().map(Some).collect::<Vec<_>>()))]));
    let count = |sql: &str| rows(&engine, sql).unwrap().1.join(" ");
    assert_eq!(count("SELECT count(*) FROM t WHERE to_json(s)->>'$' = s AND json_valid(to_json(s)::VARCHAR)"), "3000");
    assert_eq!(count("SELECT count(*) FROM t WHERE json_object(s, s)->>'$.*' = [s]"), "3000");
    assert_eq!(count("SELECT count(*) FROM (SELECT unnest(json_group_array(s)) AS j, unnest(array_agg(s)) AS s FROM t) WHERE j->>'$' = s"), "3000");
}

fn path_to_several(random: &mut Random) -> String {
    let step = |random: &mut Random| match random.below(8) {
        0 => format!("[{}]", random.below(5) as i64 - 2),
        1 => format!(".\"{}\"", random.pick(&KEYS)),
        2 => format!(".{}", random.pick(&["a", "b", "list"])),
        3 | 4 => "[*]".into(),
        5 | 6 => ".*".into(),
        _ => format!("..{}", random.pick(&["a", "list", "*"])),
    };
    let mut steps: String = (0..1 + random.below(3)).map(|_| step(random)).collect();
    if !steps.contains(['*']) && !steps.contains("..") {
        steps += "[*]";
    }
    // DuckDB doesn't know a `*` in the middle after `..`.
    if steps.contains("..*") { "$..*".into() } else { format!("$.list{steps}") }
}

/// The same as in DuckDB.
#[test]
fn random_arrays() {
    for seed in [1, 2, 3] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("json-arrays-{seed}"));
        let data = Data::new(if seed == 1 { 3000 } else { 400 }, &mut random);
        let mut queries: Vec<String> = [
            "SELECT id, json_keys(n), json_keys(m), json_keys(n, 'a') FROM t",
            "SELECT t.id, j.key, j.value FROM t, json_each(t.n) AS j",
            "SELECT t.id, j.key, j.value FROM t, json_each(t.n, '$.list') AS j WHERE json_type(t.n, '$.list') = 'ARRAY'",
            "SELECT j.key, count(*), count(j.value->>'$'), min(j.value) FROM t, json_each(t.n) AS j GROUP BY j.key",
            "SELECT id, json_object('id', id, 'n', n->'a', 's', (n->>'b'), 'm', m), json_array(id, m, (n->>'a'), id / 4) FROM t",
            "SELECT id % 50, json_group_array(m), json_group_array(id) FROM t WHERE m IS NOT NULL GROUP BY 1",
            "SELECT id % 50, json_group_object(id::VARCHAR, m) FROM t WHERE m IS NOT NULL GROUP BY 1",
            "SELECT id, json_contains(n, '1'), json_contains(n, '\"x\"'), json_contains(n, '\"say \\\"hi\\\"\"'), json_contains(m, '[null]'), json_contains(n, '{\"a\":true}'), json_contains(n, '12.5') FROM t",
            "SELECT id, to_json((n->>'b')), to_json([id, NULL, id * 2]), to_json([(n->>'a'), 'x']) FROM t",
        ].map(String::from).into();
        for _ in 0..12 {
            let [a, b] = [(); 2].map(|()| path_to_several(&mut random));
            queries.extend([
                format!("SELECT id, (n->'{a}'), (n->>'{b}'), (m->'$[*]') FROM t"),
                format!("SELECT id, unnest(n->'{a}') FROM t"),
                format!("SELECT id, unnest(n->>'{a}') AS e FROM t WHERE id % 3 = 0"),
                format!("SELECT e, count(*), min(id) FROM (SELECT id, unnest(n->>'{b}') AS e FROM t) GROUP BY e"),
                format!("SELECT id, len(n->'{a}') FROM t WHERE len(n->'{b}') > 1"),
                format!("SELECT id, json_type(n, '{a}'), json_array_length(n, '{b}') FROM t"),
                format!("SELECT id, (e->>'a'), (e->'b') FROM (SELECT id, unnest(n->'{a}') AS e FROM t)"),
                format!("SELECT id, json_extract(n, ['a', '$.b', '$.list[0]']), (n->>'{a}')[1] FROM t"),
            ]);
        }
        // Changed values are only compared in parts, because DuckDB writes some numbers and strings in another way. `NULL` is also the name of a type.
        for _ in 0..8 {
            let path = random.pick(&["$.a", "$.b", "$.list", "$.list[0]", "$.list[-1]", "$.list[#]", "$.list[1].a", "$.a.b", "$.new", "$.new.list[0].deep", "$[0]"]);
            let place = path.replace("[#]", "[-1]");
            let object = "CASE WHEN json_type(n) = 'OBJECT' THEN n ELSE '{}'::JSON END";
            queries.extend([
                format!("SELECT id, (json_set(n, '{path}', to_json(id))->>'{place}'), json_keys(json_set(n, '{path}', '[7]'::JSON)), json_array_length(json_set(n, '{path}', '[7]'::JSON), '$.list') FROM t"),
                format!("SELECT id, (json_insert(n, '{path}', 'true'::JSON)->>'{place}') = 'true', json_exists(json_replace(n, '{path}', 'null'::JSON), '{place}') FROM t"),
                format!("SELECT id, json_keys(json_remove(n, '{place}')), json_array_length(json_remove(n, '{place}'), '$.list'), json_exists(json_remove(n, '{place}'), '{place}') FROM t"),
                // If a value isn't an object, DuckDB copies the other one with its nulls.
                format!("SELECT id, 'a ' || json_type(json_merge_patch({object}, m)), 'a ' || json_type(json_merge_patch({object}, m), '{place}'), 'a ' || json_type(json_strip_nulls(n), '{place}') FROM t"),
                format!("SELECT id, json_array_length(json_merge_patch('{{\"list\": 1, \"a\": {{\"b\": 2}}}}', n), '$.list'), 'a ' || json_type(json_merge_patch('{{\"list\": 1, \"a\": {{\"b\": 2}}}}', n), '{place}') FROM t"),
            ]);
        }
        let expected = expected(&data.setup(&directory), &queries);
        for (number, (name, open)) in data.tables(&directory).into_iter().enumerate() {
            let filtering = [Filtering::Adaptive, Filtering::First, Filtering::Together][(number + seed as usize) % 3];
            let mut engine = lines::engine_with(9999, filtering);
            let table = open(&engine);
            engine.add("t", table);
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query}, from {name} with {filtering:?}"), engine.query(query), expected);
            }
        }
    }
}

/// Most items are objects with the same fields, but in any order, and some have none. `k` is always a number.
fn random_item(random: &mut Random) -> String {
    if random.below(12) == 0 {
        return value(1, random);
    }
    let sku = match random.below(8) {
        0 => "null".into(),
        1 => "\"quotes \\\" and \\\\\"".into(),
        2 => format!("\"a longer text with a number {}\"", random.below(1000)),
        _ => format!("\"sku-{}\"", random.below(50)),
    };
    let n = if random.below(6) == 0 { value(2, random) } else { (random.below(300) as i64 - 100).to_string() };
    let list = format!("[{}]", (0..random.below(4)).map(|i| format!("{{\"n\":{i},\"sku\":\"inner\"}}")).collect::<Vec<_>>().join(","));
    let mut fields = vec![format!("\"k\":{}", random.below(100))];
    for (field, rarely) in [(format!("\"sku\":{sku}"), 8), (format!("\"n\":{n}"), 8), (format!("\"list\":{list}"), 2), ("\"é\":{\"k\":\"not this\"}".into(), 3)] {
        if random.below(rarely) > 0 {
            fields.push(field);
        }
    }
    fields.sort_by_key(|_| random.next());
    format!("{{{}}}", fields.join(","))
}

/// Arrays of items, each of which is only read once, however many of its fields are needed. That's compared with DuckDB as well.
#[test]
fn random_items() {
    for seed in [1, 2, 3] {
        let mut random = Random(seed);
        let directory = Directory::new(&format!("json-items-{seed}"));
        let rows = if seed == 1 { 3000 } else { 300 };
        let items = |random: &mut Random, row: usize| {
            // Some go on in the next batch, and in the one after that.
            let count = if row % 199 == 5 { random.below(6000) } else { random.below(6) };
            format!("[{}]", (0..count).map(|_| random_item(random)).collect::<Vec<_>>().join(","))
        };
        let data = Data::of((0..rows).map(|row| {
            let [plain, inside] = [row, row + 1].map(|row| items(&mut random, row));
            let object = match random.below(6) {
                0 => "{}".into(),
                1 => "{\"items\":null}".into(),
                _ => format!("{{\"o\":1,\"items\":{inside},\"sku\":\"outer\"}}"),
            };
            [(random.below(9) > 0).then_some(plain), (random.below(9) > 0).then_some(object)]
        }).collect());
        let mut queries = vec![];
        for list in ["n::JSON[]", "n->'$[*]'", "(m->'items')::JSON[]", "m->'$.items[*]'"] {
            let from = format!("FROM (SELECT id, unnest({list}) AS i FROM t)");
            // DuckDB's cast makes a null in JSON one in SQL.
            let item = if list.ends_with("[]") { "coalesce(i, 'null'::JSON)" } else { "i" };
            let [least, most, n] = [(100, 0), (100, 0), (300, 100)].map(|(most, less)| random.below(most) as i64 - less);
            queries.extend([
                format!("SELECT id, (i->>'sku'), TRY_CAST(i->>'k' AS INT), TRY_CAST(i->>'n' AS INT) {from}"),
                format!("SELECT id, {item}, (i->>'sku'), (i->'n') {from}"),
                format!("SELECT count(*), count({item}), min(id) {from}"),
                format!("SELECT (i->>'sku') AS s, count(*), sum(TRY_CAST(i->>'k' AS INT)) {from} GROUP BY s"),
                // What isn't needed for the first condition may be calculated later.
                format!("SELECT id, (i->>'sku'), (i->'list') {from} WHERE TRY_CAST(i->>'k' AS INT) > {least}"),
                format!("SELECT id, (i->>'sku'), (i->>'n') {from} WHERE TRY_CAST(i->>'k' AS INT) = {least}"),
                format!("SELECT id, {item} {from} WHERE TRY_CAST(i->>'k' AS INT) < {most} AND TRY_CAST(i->>'n' AS INT) > {n}"),
                format!("SELECT id, (i->>'n') {from} WHERE (i->>'sku') = 'sku-7' OR (i->>'sku') IS NULL AND id % 3 = 0"),
                // Paths that go further, and functions that don't start with a key.
                format!("SELECT id, (i->'$.é.k'), (i->>'$.list[1].n'), (i->>'$.list[-1].sku'), 'a ' || json_type({item}), json_array_length(i, '$.list') {from}"),
                format!("SELECT id, k, (e->>'n') FROM (SELECT id, (i->>'k') AS k, unnest(i->'$.list[*]') AS e {from})"),
                // For long arrays, DuckDB needs too much memory for these.
                format!("SELECT s.id, nr, (i->>'k') FROM (SELECT * FROM t WHERE id % 199 NOT IN (4, 5)) s, unnest({list}) WITH ORDINALITY AS u(i, nr) WHERE nr % 2 = 1"),
                format!("SELECT s.id, (i->>'k'), (i->>'sku') FROM (SELECT * FROM t WHERE id % 199 NOT IN (4, 5)) s LEFT JOIN unnest({list}) AS u(i) ON true"),
            ]);
        }
        for list in ["n->>'$[*].sku'", "n->'$[*].n'", "m->>'$.items[*].sku'", "m->'$.items[*].é.k'", "m->>'$.items[*].list[*].n'"] {
            queries.extend([format!("SELECT id, unnest({list}) AS e FROM t"), format!("SELECT e, count(*), min(id) FROM (SELECT id, unnest({list}) AS e FROM t) GROUP BY e")]);
        }
        // DuckDB has no conditions in paths, so these are written in another way there. Unlike in SQL, a comparison without a value is false.
        let mut in_duckdb = queries.clone();
        for _ in 0..12 {
            let mut check = |depth: usize| random_condition(depth, &mut random);
            let (path, sql) = check(2);
            // An array before a condition stands for its values, as in PostgreSQL. After `[*]`, that's one of the items.
            let values_of = "CASE WHEN json_type(i) = 'ARRAY' THEN json_extract(i, '$[*]') ELSE [i] END";
            let of_items = |list: &str| format!("flatten(list_transform({list}, lambda i: {values_of}))");
            // Without `[*]`, it's about the value itself if that isn't an array.
            let is_array = "json_type(m, '$.items') = 'ARRAY'";
            for (list, path_to, by_duckdb, rows) in [("n", "$[*]", "json_extract(n, '$[*]')", "true"), ("m", "$.items[*]", "json_extract(m, '$.items[*]')", "true"), ("m", "$.items", "json_extract(m, '$.items[*]')", is_array)] {
                let values = if path_to.ends_with("[*]") { of_items(by_duckdb) } else { by_duckdb.into() };
                let found = format!("list_filter({values}, lambda i: {sql})");
                queries.extend([
                    format!("SELECT id, json_path_exists({list}, '{path_to} ? ({path})') FROM t WHERE {rows}"),
                    format!("SELECT id, len(json_extract({list}, '{path_to} ? ({path})')), json_extract({list}, '{path_to} ? ({path})')[1] FROM t WHERE {rows}"),
                    format!("SELECT id, unnest(json_extract_string({list}, '{path_to} ? ({path}).k')) AS k FROM t WHERE {rows}"),
                ]);
                in_duckdb.extend([
                    format!("SELECT id, len({found}) > 0 FROM t WHERE {rows}"),
                    format!("SELECT id, len({found}), {found}[1] FROM t WHERE {rows}"),
                    format!("SELECT id, k FROM (SELECT id, unnest(list_transform({found}, lambda i: (i->>'k'))) AS k FROM t WHERE {rows}) WHERE k IS NOT NULL"),
                ]);
            }
        }
        let expected = expected(&data.setup(&directory), &in_duckdb);
        for (number, (name, open)) in data.tables(&directory).into_iter().enumerate() {
            let filtering = [Filtering::Adaptive, Filtering::First, Filtering::Together][(number + seed as usize) % 3];
            let mut engine = lines::engine_with(9999, filtering);
            let table = open(&engine);
            engine.add("t", table);
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{query}, from {name} with {filtering:?}"), engine.query(query), expected);
            }
        }
    }
}

/// A condition in a path about the items of [`random_item`], and the same in SQL for an item `i`.
fn random_condition(depth: usize, random: &mut Random) -> (String, String) {
    if depth > 0 && random.below(3) > 0 {
        let [(a, a_sql), (b, b_sql)] = [(); 2].map(|()| random_condition(depth - 1, random));
        return match random.below(4) {
            0 => (format!("!({a})"), format!("NOT ({a_sql})")),
            1 => (format!("({a} || {b})"), format!("({a_sql} OR {b_sql})")),
            _ => (format!("{a} && {b}"), format!("({a_sql} AND {b_sql})")),
        };
    }
    let op = *random.pick(&["=", "<>", "<", "<=", ">", ">="]);
    let in_path = if op == "=" { "==" } else { op };
    match random.below(5) {
        0 | 1 => {
            let number = *random.pick(&["0", "7", "50", "49.5", "99"]);
            (format!("@.k {in_path} {number}"), format!("coalesce(TRY_CAST(i->>'k' AS DOUBLE) {op} {number}, false)"))
        }
        2 => {
            let text = *random.pick(&["sku-7", "sku-30", "", "a longer text with a number 500"]);
            // Null isn't the same as any text.
            let null = if op == "<>" { "json_type(i->'sku') = 'NULL'" } else { "false" };
            (format!("@.sku {in_path} \"{text}\""), format!("coalesce((i->>'sku') {op} '{text}', {null}, false)"))
        }
        3 => ("@.sku starts with \"sku-1\"".into(), "CASE WHEN json_type(i->'sku') = 'NULL' THEN NULL ELSE coalesce(starts_with(i->>'sku', 'sku-1'), false) END".into()),
        _ => ("exists(@.list)".into(), "json_exists(i, '$.list')".into()),
    }
}

/// Arrays that are much longer than a batch, and texts that are longer than anything else.
#[test]
fn large_arrays() {
    let mut random = Random(4);
    let long: Vec<String> = (0..20_000).map(|i| if i % 3 == 0 { format!("{{\"n\":{i},\"s\":\"{}\"}}", "x".repeat(random.below(40))) } else { value(1, &mut random) }).collect();
    let text = format!("[{}]", long.join(","));
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("j".into(), MemoryColumn::text_as(Type::Json, &[Some("[]"), Some(&text), None, Some("[{\"n\": 5}]")]))]));
    let numbers = (0..20_000).step_by(3).sum::<i64>() + 5;
    let one = |sql: &str| rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1.join("; ");
    assert_eq!(one("SELECT count(*), sum((e->>'n')::INT) FROM t, unnest(j) AS u(e)"), format!("20001 {numbers}"));
    assert_eq!(one("SELECT count(*), sum(nr), max(nr) FROM t, unnest(j) WITH ORDINALITY AS u(e, nr)"), "20001 200010001 20000");
    assert_eq!(one("SELECT sum(n) FROM (SELECT unnest((j->'$[*].n')::BIGINT[]) AS n FROM t)"), numbers.to_string());
    assert_eq!(one("SELECT len(j->'$[*]') FROM t"), "0; 20000; NULL; 1");
    assert_eq!(one("SELECT md5(json_group_array(e)::VARCHAR) = (SELECT md5(j::VARCHAR) FROM t WHERE json_array_length(j) > 1) FROM t, unnest(j) AS u(e) WHERE json_array_length(j) > 1"), "true");
    assert_eq!(one("SELECT count(*), max(key::INT) FROM t, json_each(j)"), "20001 19999");
}
