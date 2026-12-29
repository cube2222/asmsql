-- Queries about maps, one in each line. If DuckDB needs another one, it's at the end.
--   In t, m is a MAP(VARCHAR, INTEGER) with nulls and up to four keys, s a MAP(INTEGER, STRUCT(x, y)), l a MAP(VARCHAR, INTEGER[]), d a MAP(VARCHAR, DOUBLE), and e a MAP(DATE, SMALLINT).
SELECT map {'a': 1, 'b': 2}, map {1: 'x', 2: NULL}, map {}, map([1, 2], ['a', 'b']), MAP {'k': [1, 2], 'l': NULL}
SELECT typeof(map {'a': 1}), typeof(map {1::SMALLINT: [1.5]}), typeof(map([DATE '2024-01-01'], [{'x': 1}]))
SELECT m['a'], m['z'], m['b'] + 1, m.a FROM (SELECT map {'a': 1, 'b': 2} AS m) t
SELECT x, m[x], m[x + 1], m[NULL] FROM (VALUES (1), (2), (3), (NULL)) v(x), (SELECT map {1: 'one', 2: 'two', 4: 'four'} AS m) t ORDER BY x
SELECT map_keys(m), map_values(m), map_entries(m), cardinality(m) FROM (VALUES (map {'a': 1, 'b': NULL}), (NULL), (map {})) t(m)
SELECT map_contains(m, 'a'), map_contains(m, 'q'), map_contains(m, NULL) FROM (VALUES (map {'a': 1}), (NULL)) t(m)
SELECT element_at(m, 'a'), element_at(m, 'q'), map_extract(m, 'a'), map_extract_value(m, 'a'), map_extract_value(m, 'q') FROM (VALUES (map {'a': 1}), (NULL)) t(m)
SELECT map_from_entries([{'k': 1, 'v': 'a'}, {'k': 2, 'v': 'b'}]), map_from_entries([(1, 'x'), (2, 'y')]), map_from_entries([])
SELECT map_concat(map {'a': 1, 'b': 2}, map {'b': 3, 'c': 4}), map_concat(map {'a': 1}, NULL), map_concat(map {'a': 1}, map {'b': 2}, map {'a': 9})
SELECT map {'a': 1, 'b': 2} = map {'a': 1, 'b': 2}, map {'a': 1, 'b': 2} = map {'b': 2, 'a': 1}, map {'a': 1} <> map {'a': 2}, map {'a': 1} = NULL, map {'a': NULL} = map {'a': NULL}
SELECT map {'a': 1} < map {'a': 2}, map {'a': 1} < map {'b': 0}, map {'a': 1} < map {'a': 1, 'b': 0}, map {} < map {'a': 1}
SELECT map {'c=d': 'it''s', 'x y': '', 'q': NULL, 'j': 'a,b', 'n': '{x}'}, map {'x': {'a': 1, 'b': 'z'}}, map {'d': DATE '2024-01-01'}, map {TIMESTAMP '2024-01-01 10:00:00': 1.50}
SELECT map {'a': 1}::VARCHAR, map {1: 2}::MAP(BIGINT, VARCHAR), map {'1': '2'}::MAP(INTEGER, INTEGER), {'a': 1, 'b': 2}::MAP(VARCHAR, INTEGER)
SELECT to_json(map {'a': 1, 'b': NULL}), to_json(map {1: 'x'}), to_json(map {'a': [1, 2]}), to_json(map {})
SELECT count(*), m FROM (VALUES (map {'a': 1}), (map {'a': 1}), (map {'a': 2}), (NULL), (map {})) t(m) GROUP BY m ORDER BY m
SELECT DISTINCT m FROM (VALUES (map {'a': 1}), (map {'a': 1}), (map {'a': 2}), (NULL)) t(m) ORDER BY m DESC
SELECT m FROM (VALUES (map {'b': 1}), (map {'a': 5}), (map {'a': 2, 'b': 1}), (NULL), (map {'a': NULL}), (map {})) t(m) ORDER BY m
SELECT min(m), max(m), count(m), count(DISTINCT m) FROM (VALUES (map {'b': 1}), (map {'a': 5}), (map {'a': 5}), (NULL)) t(m)
SELECT x, array_agg(m ORDER BY m) FROM (VALUES (1, map {'b': 1}), (1, map {'a': 5}), (2, NULL), (2, map {})) t(x, m) GROUP BY x ORDER BY x
SELECT first(m ORDER BY x), arg_max(m, x), any_value(m) FROM (VALUES (1, map {'b': 1}), (2, map {'a': 5}), (3, NULL)) t(x, m)
SELECT x, lag(m) OVER (ORDER BY x), first_value(m) OVER (ORDER BY x) FROM (VALUES (1, map {'b': 1}), (2, map {'a': 5}), (3, NULL)) t(x, m) ORDER BY x
SELECT CASE WHEN x > 1 THEN m ELSE map {'z': 0} END, coalesce(m, map {'none': -1}) FROM (VALUES (1, map {'b': 1}), (2, map {'a': 5}), (3, NULL)) t(x, m) ORDER BY x
SELECT unnest(map_keys(m)), unnest(map_values(m)) FROM (VALUES (map {'a': 1, 'b': 2}), (map {'c': 3})) t(m)
SELECT e.key, e.value FROM (SELECT unnest(map_entries(m)) AS e FROM (VALUES (map {'a': 1, 'b': 2}), (map {'c': 3})) t(m)) s ORDER BY 1
SELECT list_transform(map_entries(m), lambda e: e.key || '=' || e.value) FROM (VALUES (map {'a': 1, 'b': 2}), (map {'c': 3})) t(m)
SELECT map([x, x + 1], [x * 2, NULL]) AS m, map([x, x + 1], [x * 2, NULL])[x] FROM (VALUES (1), (5)) t(x)
SELECT map(NULL, [1]), map([1], NULL), map([1, 2], [3, 4])[2]
SELECT a.x, b.y FROM (VALUES (1, map {'a': 1}), (2, map {'b': 1})) a(x, m) JOIN (VALUES (7, map {'b': 1}), (8, map {'c': 1})) b(y, m) ON a.m = b.m
SELECT x FROM (VALUES (1, map {'a': 1}), (2, map {'b': 1})) a(x, m) WHERE m IN (map {'a': 1}, map {'q': 1})
SELECT m IS NULL, m IS NOT DISTINCT FROM NULL, m IS DISTINCT FROM map {'a': 1} FROM (VALUES (map {'a': 1}), (NULL)) t(m)
SELECT m FROM (SELECT map {'a': 1} AS m UNION ALL SELECT map {'b': 2.5}) t ORDER BY m
SELECT m FROM (SELECT map {'a': 1} AS m UNION SELECT map {'a': 1}) t
SELECT [map {'a': 1}, map {'b': 2}], [map {'a': 1}][1]['a'], {'m': map {'a': 1}}, {'m': map {'a': 1}}.m.a
SELECT map {'a': map {'b': 1}}['a']['b'], map {'a': {'b': 1}}['a'].b, map {'a': [1, 2]}['a'][2]
SELECT map {{'x': 1}: 'a', {'x': 2}: 'b'}[{'x': 2}], map {[1, 2]: 'a'}[[1, 2]]
SELECT sum(m['a']), sum(m['b']) FROM (SELECT map {'a': i, 'b': i * 2} AS m FROM range(100) t(i))
SELECT m['k3'], count(*) FROM (SELECT map(['k' || (i % 5), 'x'], [i % 3, 0]) AS m FROM range(100) t(i)) GROUP BY ALL ORDER BY ALL
SELECT '{"a": 1, "b": 2}'::JSON::MAP(VARCHAR, INTEGER), '{"1": "x"}'::JSON::MAP(INTEGER, VARCHAR), '{}'::JSON::MAP(VARCHAR, INTEGER)
SELECT TRY_CAST('{"a": "x", "b": 2}'::JSON AS MAP(VARCHAR, INTEGER))
SELECT map_contains_value(m, 1), map_contains_value(m, 5), map_contains_entry(m, 'a', 1), map_contains_entry(m, 'a', 2) FROM (VALUES (map {'a': 1}), (NULL)) t(m)
SELECT DISTINCT ON (m) m, x FROM (VALUES (map {'a': 1}, 1), (map {'a': 1}, 2), (map {'b': 1}, 3)) t(m, x) ORDER BY m, x
SELECT string_agg(m::VARCHAR, ';' ORDER BY x) FROM (VALUES (map {'a': 1}, 1), (map {'a': 1}, 2)) t(m, x)
SELECT m FROM (VALUES (map {1.5: true}), (map {2.25: false})) t(m) ORDER BY m
SELECT hash(map {'a': 1}) = hash(map {'a': 1}), hash(map {'a': 1}) = hash(map {'a': 2})
SELECT i, (SELECT m['x'] FROM (VALUES (map {'x': 5})) u(m) WHERE m['x'] > i) FROM range(7) t(i) WHERE i > 3 ORDER BY i
SELECT mode(m), last(m ORDER BY x) FROM (VALUES (map {'a': 1}, 1), (map {'a': 1}, 2), (map {'b': 1}, 3)) t(m, x)
SELECT u.k, u.v FROM (VALUES (map {'a': 1, 'b': 2}), (map {'c': 3})) t(m), unnest(map_keys(m), map_values(m)) AS u(k, v) ORDER BY k -- DuckDB: SELECT * FROM (VALUES ('a', 1), ('b', 2), ('c', 3)) t(k, v)
WITH t AS (SELECT i, map {'i': i, 'j': -i} AS m FROM range(5) r(i)) SELECT i, m['j'], m FROM t WHERE m['i'] % 2 = 0 ORDER BY i DESC
SELECT id, m, s, l, d, e FROM t
SELECT typeof(m), typeof(s), typeof(l), typeof(d), typeof(e) FROM t LIMIT 1
SELECT id, m['a'], m['e=f'], m['none'], m.b, s[1].x, s[2].y, l['k'], l['k'][1], l['l'], d['m'], d['n3'], e[DATE '2024-01-01'], e['2024-01-02'] FROM t
SELECT id, m[k] FROM (SELECT id, m, CASE id % 3 WHEN 0 THEN 'a' WHEN 1 THEN 'c d' END AS k FROM t) q
SELECT sum(m['a']), sum(m['b']), count(m['c d']), count(m), avg(d['m']) FROM t
SELECT m['a'], count(*), sum(m['b']) FROM t GROUP BY m['a'] ORDER BY 1
SELECT count(*) FROM t WHERE m['a'] = 5
SELECT id FROM t WHERE m['b'] > 90 OR map_contains(m, 'e=f') AND s[0].x > 100
SELECT cardinality(m), count(*) FROM t GROUP BY 1 ORDER BY 1
SELECT id, map_keys(m), map_values(m), map_entries(m), map_keys(s), map_values(s), map_values(l) FROM t WHERE id % 10 = 3
SELECT k, count(*) FROM (SELECT unnest(map_keys(m)) AS k FROM t) q GROUP BY k ORDER BY k
SELECT e.key, sum(e.value), count(*) FROM (SELECT unnest(map_entries(m)) AS e FROM t) q GROUP BY e.key ORDER BY 1
SELECT id, k, v FROM (SELECT id, unnest(map_keys(m)) AS k, unnest(map_values(m)) AS v FROM t) q WHERE v > 80
SELECT m, count(*) FROM t GROUP BY m
SELECT DISTINCT s FROM t WHERE id < 50
SELECT count(DISTINCT m), min(m), max(m), min(s), max(l) FROM t
SELECT id, m FROM t ORDER BY m, id LIMIT 40
SELECT id, m FROM t ORDER BY m DESC, id LIMIT 40
SELECT id, s FROM t ORDER BY s DESC, id LIMIT 40
SELECT a.id, b.id FROM t a JOIN t b ON a.m['a'] = b.m['b'] WHERE a.id < 100 AND b.id < 100
SELECT a.id, count(*) FROM t a JOIN t b ON a.m = b.m WHERE a.id < 60 GROUP BY a.id
SELECT a.id, b.m FROM t a LEFT JOIN t b ON a.id = b.id * 100
SELECT id, lag(m) OVER (ORDER BY id), first_value(m) OVER (PARTITION BY id % 4 ORDER BY id) FROM t WHERE id < 100
SELECT id % 5, array_agg(m ORDER BY id), any_value(s), arg_max(m, id) FROM t WHERE id < 40 GROUP BY 1
SELECT id, m FROM t WHERE m = map {'a': 9, 'b': 12} OR m = map {}
SELECT id, m::VARCHAR, to_json(m), to_json(s), m::MAP(VARCHAR, VARCHAR), s::VARCHAR FROM t WHERE id < 60
SELECT id, map_concat(m, map {'a': -1, 'new': id::INTEGER}) FROM t WHERE id < 60
SELECT id, CASE WHEN id % 2 = 0 THEN m ELSE map {'odd': 1} END, coalesce(m, map {}) FROM t WHERE id < 60
SELECT id, list_transform(map_keys(m), lambda k: k || m[k]) FROM t WHERE id < 60
SELECT id, map(map_values(e), map_keys(e)), map_from_entries(map_entries(m)) FROM t WHERE id BETWEEN 10 AND 60
SELECT id, (SELECT sum(v) FROM unnest(map_values(t.m)) u(v)) FROM t WHERE id < 60
SELECT id, m FROM t WHERE id > 1990 UNION ALL SELECT id, map {'x': 1} FROM t WHERE id < 5
SELECT m FROM t WHERE id < 30 UNION SELECT m FROM t WHERE id < 30
SELECT id, m IS NULL, m['a'] IS NULL, m IS DISTINCT FROM NULL FROM t
SELECT id FROM t WHERE id IN (SELECT m['a'] FROM t)
SELECT max(id) FROM t WHERE map_contains_value(m, 5) AND map_contains_entry(m, 'a', 5)
SELECT id, struct_pack(m := m, n := id) FROM t WHERE id < 30
SELECT id, [m, NULL], {'x': s}.x[id % 3] FROM t WHERE id < 30
SELECT TRY_CAST('{"a": 1}'::JSON AS MAP(INTEGER, INTEGER)), TRY_CAST(map {'a': 1, '2': 3} AS MAP(INTEGER, INTEGER)), TRY_CAST(map {'1': 1, ' 1': 3} AS MAP(INTEGER, INTEGER)), TRY_CAST('[1]'::JSON AS MAP(VARCHAR, INTEGER)), TRY_CAST(map {'a': 'x'} AS MAP(VARCHAR, INTEGER))
SELECT id, TRY_CAST(m AS MAP(INTEGER, INTEGER)), TRY_CAST(map([id::VARCHAR, 'k' || (id % 3)], [1, 2])::MAP(VARCHAR, INTEGER) AS MAP(INTEGER, INTEGER)), TRY_CAST(map([id % 3 + 0.4, 1.3], [1, 2]) AS MAP(INTEGER, INTEGER)) FROM t WHERE id < 50
