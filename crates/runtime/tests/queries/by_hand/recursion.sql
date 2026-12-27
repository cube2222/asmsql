-- `WITH RECURSIVE`

WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 100) SELECT count(*), sum(n), max(n) FROM r
;
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT n FROM r LIMIT 10
;
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n * 2 FROM r) SELECT n FROM r WHERE n > 100 LIMIT 3
;
WITH RECURSIVE f(a, b) AS (SELECT 0::BIGINT, 1::BIGINT UNION ALL SELECT b, a + b FROM f WHERE b < 100000) SELECT a FROM f ORDER BY a
;
WITH RECURSIVE e(a, b) AS (SELECT * FROM (VALUES (1, 2), (2, 3), (3, 1), (3, 4), (5, 6)) v), r(x) AS (SELECT 1 UNION SELECT b FROM r JOIN e ON x = a) SELECT x FROM r ORDER BY x
;
WITH RECURSIVE t(id, parent, name) AS (SELECT * FROM (VALUES (1, NULL, 'root'), (2, 1, 'a'), (3, 1, 'b'), (4, 2, 'c'), (5, 4, 'd')) v), r AS (SELECT id, name AS path, 0 AS depth FROM t WHERE parent IS NULL UNION ALL SELECT t.id, r.path || '/' || t.name, depth + 1 FROM t JOIN r ON t.parent = r.id) SELECT path, depth FROM r ORDER BY path
;
WITH RECURSIVE d AS (SELECT DATE '1995-01-01' AS day UNION ALL SELECT day + 1 FROM d WHERE day < DATE '1995-01-20') SELECT day, (SELECT count(*) FROM orders WHERE o_orderdate = day) AS n FROM d ORDER BY day
;
WITH RECURSIVE r AS (SELECT n_nationkey AS k, 0 AS l FROM nation WHERE n_nationkey < 3 UNION ALL SELECT (k * 7 + 1) % 25, l + 1 FROM r WHERE l < 6), s AS (SELECT k, max(l) AS m FROM r GROUP BY k) SELECT n_name, m, (SELECT count(*) FROM r) FROM s JOIN nation ON n_nationkey = k ORDER BY 1
;
WITH RECURSIVE a AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM a WHERE x < 5), b AS (SELECT x AS y FROM a WHERE x < 3 UNION ALL SELECT y + 10 FROM b WHERE y < 30) SELECT * FROM a JOIN b ON x = y % 10 ORDER BY x, y
;
WITH RECURSIVE r AS (SELECT c_custkey AS k, c_nationkey AS n, 0 AS l FROM customer WHERE c_custkey < 200 UNION ALL SELECT o_custkey + 1, n, l + 1 FROM r JOIN orders ON o_custkey = k WHERE l < 2) SELECT l, count(*), sum(k), count(DISTINCT n) FROM r GROUP BY l ORDER BY l
;
WITH RECURSIVE r(a) AS (SELECT o_custkey FROM orders WHERE o_orderkey < 100 UNION SELECT (a * 7 + 3) % 5000 FROM r) SELECT count(*), min(a), max(a), sum(a) FROM r
;
WITH RECURSIVE r(s, n) AS (SELECT 'x', 1 UNION ALL SELECT s || 'ab', n + 1 FROM r WHERE length(s) < 300) SELECT n, length(s), substring(s, 1, 9) FROM r ORDER BY n
;
WITH RECURSIVE r(x) AS (SELECT NULL::INTEGER UNION SELECT CASE WHEN x IS NULL THEN 0 WHEN x < 5 THEN x + 1 END FROM r) SELECT x FROM r ORDER BY x NULLS FIRST
;
WITH RECURSIVE r(x, y) AS (SELECT 0.0::DOUBLE, 'a' UNION SELECT -x, CASE WHEN y = 'a' THEN NULL ELSE 'a' END FROM r) SELECT count(*) FROM r
;
WITH RECURSIVE r AS (SELECT n_nationkey AS k, n_regionkey AS g, 0 AS l FROM nation UNION ALL SELECT r.k, n.n_regionkey, l + 1 FROM r LEFT JOIN nation AS n ON n.n_nationkey = r.k + r.l WHERE l < 5) SELECT k, count(g), sum(g) FROM r WHERE k > 10 GROUP BY k ORDER BY k
;
WITH RECURSIVE d AS (SELECT DATE '1992-01-01' AS day UNION ALL SELECT day + 1 FROM d WHERE day < DATE '1998-12-31') SELECT extract(year FROM day) AS y, count(*), count(o_orderkey) FROM d LEFT JOIN orders ON o_orderdate = day AND o_orderkey < 10000 GROUP BY 1 ORDER BY 1
;
WITH RECURSIVE r AS (SELECT 1 AS n, 1 AS f UNION ALL SELECT n + 1, (f * 31 + n) % 1000 FROM r WHERE n < 100000) SELECT count(*), sum(f), count(DISTINCT f) FROM r
