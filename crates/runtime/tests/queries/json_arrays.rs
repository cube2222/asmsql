//! JSON with several values: rows from arrays and objects, paths such as `$.items[*].sku`, and making JSON from other values.

use crate::{
    common::*,
    conveniences::{check_errors_of, rows},
    json_values::{Data, KEYS, value},
    lines,
};
use runtime::{Engine, Filtering, LineFormat, MemoryColumn, MemoryTable, Type};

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
    let names = ["items", "tags", "of"];
    let lines = EVENTS.iter().zip(1..).map(|(fields, id)| {
        let fields = names.iter().zip(fields).filter_map(|(name, field)| Some(format!(", \"{name}\": {}", (*field)?)));
        format!("{{\"id\": {id}{}}}\n", fields.collect::<String>())
    });
    // A null in a file is one in SQL.
    let column = |field: usize| MemoryColumn::text_as(Type::Json, &EVENTS.map(|fields| fields[field].filter(|text| *text != "null")));
    let memory = [("id".into(), MemoryColumn::int64(&[1, 2, 3, 4, 5]))].into_iter().chain((0..3).map(|field| (names[field].into(), column(field))));
    let [mut from_file, mut from_memory] = [(); 2].map(|()| engine());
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
        ("SELECT id, value->'sku' FROM t, jsonb_array_elements(items) WHERE id = 1", "1 \"a\"; 1 \"b\"; 1 null"),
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
        ("SELECT id, k FROM t, jsonb_object_keys(of) AS k", "1 k; 1 la; 5 items; 5 k"),
        ("SELECT id, key, value FROM t, json_each(of)", "1 k 1; 1 la [true]; 5 items [{\"sku\": \"e\"}]; 5 k {\"k\": 2}"),
        ("SELECT id, e.key, e.value FROM t LEFT JOIN jsonb_each(t.of) AS e ON true WHERE id < 5", "1 k 1; 1 la [true]; 2 NULL NULL; 3 NULL NULL; 4 NULL NULL"),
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
        ("SELECT json_extract_path(items, '0', 'sku'), jsonb_extract_path_text(items, '1', 'sku') FROM t WHERE id = 1", "\"a\" b"),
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
        ("SELECT id, jsonb_typeof(items), jsonb_array_length(items) FROM t", "1 array 3; 2 array 0; 3 NULL NULL; 4 NULL NULL; 5 array 4"),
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
        ("SELECT to_json(INTERVAL '1 day'), to_json('[1, 2]'), to_json('[1, 2]'::JSON)", "\"1 day\" \"[1, 2]\" [1, 2]"),
        ("SELECT json_object('a', 1, 'b', 'x', 'c', NULL), json_object(), json_object('a', 1, 'a', 2), json_build_object(5, [1.5])", "{\"a\":1,\"b\":\"x\",\"c\":null} {} {\"a\":1,\"a\":2} {\"5\":[1.5]}"),
        ("SELECT json_array(1, 'x', NULL, [1]), json_array(), json_build_array(true)", "[1,\"x\",null,[1]] [] [true]"),
        ("SELECT json_object('id', id, 'tags', tags, 'sku', items->'$[0].sku', 'of', json_object('n', id * 2)) FROM t WHERE id IN (1, 3)", "{\"id\":1,\"tags\":[\"x\", \"y\\\"z\", null],\"sku\":\"a\",\"of\":{\"n\":2}}; {\"id\":3,\"tags\":null,\"sku\":null,\"of\":{\"n\":6}}"),
        ("SELECT json_group_array(id), json_agg(id ORDER BY id DESC), json_group_array(id) FILTER (WHERE id > 3), json_group_array(id) FILTER (WHERE id > 5) FROM t", "[1,2,3,4,5] [5,4,3,2,1] [4,5] NULL"),
        ("SELECT json_group_array(tags->>0), json_group_array(tags->0), json_group_array(DISTINCT id % 2) FROM t", "[\"x\",null,null,null,\"x\"] [\"x\",null,null,null,\"x\"] [1,0]"),
        ("SELECT json_group_object('k' || id, id * 1.5), json_object_agg(id, NULL) FROM t WHERE id < 3", "{\"k1\":1.5,\"k2\":3.0} {\"1\":null,\"2\":null}"),
        ("SELECT id % 2 AS odd, json_group_array(json_object('id', id, 'n', json_array_length(items)) ORDER BY id) FROM t GROUP BY odd ORDER BY odd", "0 [{\"id\":2,\"n\":0},{\"id\":4,\"n\":null}]; 1 [{\"id\":1,\"n\":3},{\"id\":3,\"n\":null},{\"id\":5,\"n\":4}]"),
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
    assert_eq!(one("SELECT sum(n) FROM (SELECT unnest((j->'$[*].n')::BIGINT[]) AS n FROM t)"), numbers.to_string());
    assert_eq!(one("SELECT len(j->'$[*]') FROM t"), "0; 20000; NULL; 1");
    assert_eq!(one("SELECT md5(json_group_array(e)::VARCHAR) = (SELECT md5(j::VARCHAR) FROM t WHERE json_array_length(j) > 1) FROM t, unnest(j) AS u(e) WHERE json_array_length(j) > 1"), "true");
    assert_eq!(one("SELECT count(*), max(key::INT) FROM t, json_each(j)"), "20001 19999");
}
