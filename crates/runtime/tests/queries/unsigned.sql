-- Queries about `t`, one in each line, whose columns are made in `integers.rs`:
--   u is a UBIGINT with numbers of all sizes and nulls, and small one with 30 bits. few only has 50 different ones.
--   w and tiny are a UINTEGER and a UTINYINT, b and n a BIGINT and an INTEGER, and f is a DOUBLE.
-- After `-- DuckDB:`, it's the same query for DuckDB, where that fails below 0 and above 2^64.
SELECT id, u, small, w, tiny, few FROM t ORDER BY id LIMIT 100
SELECT count(*), count(u), min(u), max(u), min(small), max(small), min(w), max(w), min(tiny), max(tiny) FROM t
SELECT sum(u), avg(u), sum(small), avg(small), sum(w), avg(w), sum(few) FROM t
SELECT n, sum(u), avg(u), min(u), max(u), count(DISTINCT u) FROM t GROUP BY n ORDER BY n
SELECT u, count(*), sum(id) FROM t GROUP BY u ORDER BY u LIMIT 50
SELECT u, count(*) FROM t GROUP BY u ORDER BY u DESC NULLS LAST, 2 LIMIT 50
SELECT few, count(*), sum(small), median(id) FROM t GROUP BY few ORDER BY few
SELECT count(*) FROM t WHERE u = 18446744073709551615
SELECT count(*) FROM t WHERE u > 9223372036854775807
SELECT count(*) FROM t WHERE u >= 9223372036854775808 AND u <> 9223372036854775809
SELECT count(*) FROM t WHERE u > -1
SELECT count(*) FROM t WHERE u < 0
SELECT count(*) FROM t WHERE u = 2.5
SELECT count(*) FROM t WHERE u < 2.5
SELECT count(*) FROM t WHERE 3 >= u
SELECT count(*) FROM t WHERE u BETWEEN 1 AND 18446744073709551611
SELECT count(*) FROM t WHERE u IN (1, 2, 18446744073709551615, 9223372036854775808)
SELECT count(*) FROM t WHERE u NOT IN (1, 2, 18446744073709551615)
SELECT count(*) FROM t WHERE u > 1e19
SELECT count(*) FROM t WHERE u > f
SELECT count(*) FROM t WHERE u = b
SELECT count(*) FROM t WHERE u < b
SELECT count(*) FROM t WHERE small >= b
SELECT id, u < b, u = b, u >= n, u IS DISTINCT FROM b FROM t ORDER BY id LIMIT 200
SELECT id, small + 1, small - 2000000000, small * 3, small + b % 1000, -small, small / 7 FROM t ORDER BY id LIMIT 100 -- DuckDB: SELECT id, small::HUGEINT + 1, small::HUGEINT - 2000000000, small * 3, small + b % 1000, -small::HUGEINT, small / 7 FROM t ORDER BY id LIMIT 100
SELECT id, u + 1, u - 5, u * 2, u + b, u - u, u - small FROM t ORDER BY id LIMIT 200 -- DuckDB: SELECT id, u::HUGEINT + 1, u::HUGEINT - 5, u::HUGEINT * 2, u::HUGEINT + b, 0 * u::HUGEINT, u::HUGEINT - small FROM t ORDER BY id LIMIT 200
SELECT id, u % 100, u % 7, u % 1024, u // 10, u // 1000000007, u // 2, u % 4611686018427387904, u // 4611686018427387904, u % 3000000000000000000 FROM t ORDER BY id LIMIT 200
SELECT u % 100, count(*) FROM t GROUP BY 1 ORDER BY 1
SELECT id, u & 1023, u | 1, xor(u, 5::UBIGINT), u & small, u >> 1, u >> 33, u >> 62, u >> 63, ~u, u & u, bit_count(u) FROM t ORDER BY id LIMIT 200
SELECT id, small << 1, small << 30, (u >> 40) << 40, 1::UBIGINT << 62, small << 0 FROM t ORDER BY id LIMIT 100
SELECT bit_and(u), bit_or(u), bit_xor(u), bit_and(small), bit_or(tiny) FROM t
SELECT n, bit_xor(u), bit_or(small) FROM t GROUP BY n ORDER BY n
SELECT id, u::VARCHAR, 'x' || u || 'y', length(u::VARCHAR), small::VARCHAR FROM t ORDER BY id LIMIT 200
SELECT id, u::DOUBLE, u::REAL, small::DOUBLE, u / 3, sqrt(u) FROM t ORDER BY id LIMIT 200
SELECT id, small::BIGINT, small::INTEGER, small::DECIMAL(18, 2), TRY_CAST(u AS BIGINT), TRY_CAST(u AS INTEGER), TRY_CAST(b AS UBIGINT), u::BOOLEAN FROM t ORDER BY id LIMIT 200
SELECT u::BIGINT FROM t
SELECT b::UBIGINT FROM t
SELECT id, u::VARCHAR::UBIGINT = u, small::VARCHAR::UBIGINT = small, f::UBIGINT, (u::VARCHAR || '.0')::DOUBLE FROM t ORDER BY id LIMIT 200
SELECT coalesce(u, 0), coalesce(u, 7::UBIGINT), greatest(u, 5), least(u, small) FROM t ORDER BY id LIMIT 100
SELECT id, coalesce(u, b), CASE WHEN n > 50 THEN u ELSE b END FROM t ORDER BY id LIMIT 200
SELECT u AS x FROM t WHERE n < 3 UNION SELECT small FROM t WHERE n < 5
SELECT count(*), sum(a.id) FROM t AS a JOIN t AS b ON a.u = b.u
SELECT count(*), sum(a.id) FROM t AS a JOIN t AS b ON a.u = b.b
SELECT count(*), sum(a.id) FROM t AS a JOIN t AS b ON a.small = b.b
SELECT count(*), sum(a.id) FROM t AS a LEFT JOIN t AS b ON a.w = b.small AND a.n = b.n
SELECT count(*) FROM t WHERE u IN (SELECT small FROM t UNION ALL SELECT u FROM t WHERE n = 3)
SELECT id, row_number() OVER (ORDER BY u, id), lag(u) OVER (ORDER BY id), sum(small) OVER (ORDER BY id), max(u) OVER (PARTITION BY n ORDER BY id) FROM t ORDER BY id LIMIT 200
SELECT array_agg(u ORDER BY id), string_agg(u::VARCHAR, ',' ORDER BY id) FROM t WHERE n = 7
SELECT id, [u, small], [u][1], list_contains([u, small], small) FROM t ORDER BY id LIMIT 50
SELECT max(u) - min(u) AS d FROM t -- DuckDB: SELECT max(u)::HUGEINT - min(u) AS d FROM t
SELECT arg_max(u, id), first(small ORDER BY id), mode(few) IN (SELECT few FROM t) FROM t
SELECT DISTINCT few FROM t ORDER BY few LIMIT 10
SELECT quantile_disc(u, 0.3), median(small), quantile_cont(small, 0.25) FROM t
SELECT median(u), quantile_cont(u, 0.25), quantile_cont(u, [0.1, 0.9]), percentile_cont(0.875) WITHIN GROUP (ORDER BY u DESC) FROM t
SELECT id % 50, median(u), quantile_cont(u, 0.6) FROM t GROUP BY id % 50
SELECT stddev(small), var_pop(tiny), corr(small, w) FROM t
SELECT 9223372036854775808, 18446744073709551615, 18446744073709551615 % 10, 18446744073709551615 - 1, 18446744073709551615 // 5
SELECT 18446744073709551615::UBIGINT + 1 AS x -- DuckDB: SELECT 18446744073709551616 AS x
SELECT 0::UBIGINT, '18446744073709551615'::UBIGINT, 1.5::UBIGINT, 1e19::UBIGINT, true::UBIGINT, NULL::UBIGINT, 0.4::DOUBLE::UBIGINT
SELECT (-1)::UBIGINT
SELECT '-1'::UBIGINT
SELECT (-5)::UBIGINT + 1
SELECT sum(b::UBIGINT) FROM t
SELECT b::UBIGINT::BIGINT FROM t
SELECT sum(b::UBIGINT), sum(b::UBIGINT % 7), max(b::UBIGINT - 5) FROM t WHERE b > 5 -- DuckDB: SELECT sum(b), sum(b % 7), max(b - 5) FROM t WHERE b > 5
SELECT 18446744073709551616::UBIGINT
SELECT 2e19::UBIGINT
SELECT '18446744073709551616'::UBIGINT
SELECT TRY_CAST('18446744073709551616' AS UBIGINT), TRY_CAST('-1' AS UBIGINT), TRY_CAST('x' AS UBIGINT), TRY_CAST(-1 AS UBIGINT), TRY_CAST(2e19 AS UBIGINT)
SELECT abs(u), round(u), floor(small), ceil(small), sign(small::BIGINT) FROM t ORDER BY id LIMIT 50
SELECT id, u FROM t WHERE u IS NOT NULL ORDER BY u DESC, id LIMIT 20
SELECT id, u FROM t ORDER BY u NULLS FIRST, id LIMIT 20 OFFSET 1800
SELECT w % 10 AS k, sum(w), sum(w::BIGINT * 2), count(*) FROM t WHERE w > 2147483648 GROUP BY k ORDER BY k
SELECT tiny, count(*), sum(tiny) FROM t GROUP BY tiny ORDER BY tiny
SELECT count(*) FROM t WHERE w = 4294967295 OR w > 4294000000
SELECT a.id, b.id FROM t AS a JOIN t AS b ON a.u < b.b AND a.n = b.n WHERE a.id < 300 AND b.id < 300
SELECT count(*) FROM t AS a LEFT JOIN t AS b ON b.b = a.small
SELECT id, b = u, b <= u, b > u, b >= u, b < u, b <> u, n = u, u <= n FROM t ORDER BY id LIMIT 1000
SELECT count(*) FROM t WHERE NOT (u <= b)
SELECT count(*) FROM t WHERE b IN (5::UBIGINT, 9223372036854775807::UBIGINT)
SELECT count(*) FROM t WHERE f IN (small, 18446744073709551615)
SELECT x FROM (VALUES (1), (18446744073709551615), (NULL)) AS t(x) ORDER BY x
SELECT x FROM (VALUES (-1), (18446744073709551615)) AS t(x) ORDER BY x
SELECT id, u << 0, tiny & 15, tiny | small FROM t ORDER BY id LIMIT 50
SELECT count(*) FROM t WHERE small >> 10 = 77
SELECT count(*) FROM t WHERE u + 1 > 9223372036854775807 -- DuckDB: SELECT count(*) FROM t WHERE u::HUGEINT + 1 > 9223372036854775807
SELECT count(*) FROM t WHERE small + 1 < 1000000
SELECT count(*) FROM t WHERE small * 2 = 100772900
SELECT (u % 1000)::INTEGER AS k, sum(small) FROM t GROUP BY k ORDER BY k LIMIT 30
SELECT ('{"a": 18446744073709551615}'::JSON->>'a')::UBIGINT, ('{"a": 12}'::JSON->'a')::UBIGINT
SELECT id, coalesce(b, 18446744073709551615), CASE WHEN n > 50 THEN b ELSE 18446744073709551615 END FROM t ORDER BY id LIMIT 200
SELECT x, x + 1 FROM (VALUES (1), (18446744073709551614), (NULL)) AS t(x) ORDER BY x
SELECT x, count(*) FROM (VALUES (-1), (18446744073709551615), (-1)) AS t(x) GROUP BY x ORDER BY x
SELECT 18446744073709551615 * 10, 9223372036854775807 + 1::UBIGINT, -18446744073709551615, 1 - 18446744073709551615 -- DuckDB: SELECT 184467440737095516150, 9223372036854775808, -18446744073709551615, 1 - 18446744073709551615::HUGEINT
SELECT 18446744073709551615 > 5, 5::UBIGINT = 5, 18446744073709551615 = 18446744073709551615, 18446744073709551615::DOUBLE
SELECT n, sum(u) > 1e20, sum(u) * 2, sum(small) + 1 FROM t GROUP BY n HAVING sum(u) > 0 ORDER BY sum(u) DESC LIMIT 20
SELECT count(*) FROM t AS a JOIN t AS b ON a.u = b.w
SELECT count(*) FROM t AS a WHERE EXISTS (SELECT 1 FROM t AS b WHERE b.b = a.u)
SELECT count(*) FROM t AS a WHERE a.b NOT IN (SELECT u FROM t WHERE u IS NOT NULL)
SELECT id, (SELECT max(u) FROM t AS b WHERE b.n = a.n) FROM t AS a ORDER BY id LIMIT 50
SELECT id, hash(u) = hash(u), hash(small) = hash(small::BIGINT) FROM t ORDER BY id LIMIT 20
SELECT regexp_replace(u::VARCHAR, '[0-9]{3}$', ''), u::VARCHAR LIKE '%7' FROM t ORDER BY id LIMIT 50
SELECT sum(DISTINCT u), avg(DISTINCT u), count(DISTINCT u), sum(DISTINCT small), avg(DISTINCT small) FROM t
SELECT n, sum(DISTINCT u), avg(DISTINCT u), sum(DISTINCT few), count(*) FROM t WHERE id > 30 GROUP BY n ORDER BY n
SELECT count(DISTINCT u) * 9000000000000000000::DECIMAL(38, 0), sum(DISTINCT u) - 1 FROM t
SELECT id, lower(to_hex(u)), to_binary(u), lower(to_hex(small)) || '-' || to_binary(tiny) FROM t ORDER BY id LIMIT 100
SELECT small AS x FROM t WHERE n = 1 UNION ALL SELECT b % 1000 FROM t WHERE n = 2
SELECT x, count(*) FROM (SELECT small AS x FROM t WHERE n < 5 UNION ALL SELECT b % 1000 FROM t WHERE n < 5) GROUP BY x
SELECT id, sum(u) OVER (ORDER BY id), avg(u) OVER (PARTITION BY n ORDER BY id ROWS 3 PRECEDING) FROM t ORDER BY id LIMIT 300
SELECT greatest(u, b), least(u, b), abs(-u) = u FROM t ORDER BY id LIMIT 200 -- DuckDB: SELECT greatest(u::HUGEINT, b), least(u::HUGEINT, b), u = u FROM t ORDER BY id LIMIT 200
SELECT round(u, -3), u::DECIMAL(38, 2), (u + 1)::VARCHAR FROM t ORDER BY id LIMIT 100 -- DuckDB: SELECT round(u::DECIMAL(38, 0), -3), u::DECIMAL(38, 2), (u::HUGEINT + 1)::VARCHAR FROM t ORDER BY id LIMIT 100
SELECT to_json(u), to_json([u]), json_object('small', small, 'u', u) FROM t ORDER BY id LIMIT 20
