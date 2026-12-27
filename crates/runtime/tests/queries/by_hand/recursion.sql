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
;
-- The digits of a number, until nothing is left of it.
WITH RECURSIVE r(k, rest, digits) AS (SELECT o_orderkey, o_orderkey, 0::BIGINT FROM orders WHERE o_orderkey % 1000 = 7 UNION ALL SELECT k, rest // 10, digits + rest % 10 FROM r WHERE rest > 0) SELECT max(digits), avg(digits), count(*) FROM r WHERE rest = 0
;
-- How long it takes until each number gets to 1.
WITH RECURSIVE r(start, n, steps) AS (SELECT c_custkey, c_custkey::BIGINT, 0 FROM customer WHERE c_custkey BETWEEN 1 AND 300 UNION ALL SELECT start, CASE WHEN n % 2 = 0 THEN n // 2 ELSE 3 * n + 1 END, steps + 1 FROM r WHERE n > 1) SELECT start, max(steps), max(n) FROM r GROUP BY start ORDER BY 2 DESC, start LIMIT 20
;
-- The words of a text, one in each round.
WITH RECURSIVE r(k, word, rest, n) AS (SELECT p_partkey, '', p_name || ' ', 0 FROM part WHERE p_partkey <= 2000 UNION ALL SELECT k, substring(rest, 1, position(' ' IN rest) - 1), substring(rest, position(' ' IN rest) + 1), n + 1 FROM r WHERE rest <> '') SELECT n, word, count(*) FROM r WHERE word <> '' GROUP BY n, word HAVING count(*) > 30 ORDER BY 1, 3 DESC, 2
;
-- A tree of regions, nations and suppliers, with totals for everything below each of them.
WITH RECURSIVE tree(id, up, balance) AS (SELECT 'r' || r_regionkey, NULL::VARCHAR, 0.00::DECIMAL(15, 2) FROM region UNION ALL SELECT 'n' || n_nationkey, 'r' || n_regionkey, 0.00 FROM nation UNION ALL SELECT 's' || s_suppkey, 'n' || s_nationkey, s_acctbal FROM supplier WHERE s_suppkey <= 500), r(above, id) AS (SELECT id, id FROM tree WHERE id NOT LIKE 's%' UNION ALL SELECT above, tree.id FROM r JOIN tree ON tree.up = r.id) SELECT above, count(*), sum(balance) FROM r JOIN tree USING (id) GROUP BY above ORDER BY above
;
-- Ranges that are used in a condition, and not as a key.
WITH RECURSIVE b(low) AS (SELECT 0 UNION ALL SELECT low + 50000 FROM b WHERE low < 500000) SELECT low, count(o_orderkey), min(o_totalprice) FROM b LEFT JOIN orders ON o_totalprice >= low AND o_totalprice < low + 50000 AND o_orderkey < 20000 GROUP BY low ORDER BY low
;
-- Months, also those without any orders.
WITH RECURSIVE m(month) AS (SELECT DATE '1998-01-01' UNION ALL SELECT (month + INTERVAL '1' MONTH)::DATE FROM m WHERE month < DATE '1999-06-01') SELECT month, (SELECT count(*) FROM orders WHERE date_trunc('month', o_orderdate) = month) AS orders FROM m ORDER BY month
;
-- A recursion that joins with another one in every round.
WITH RECURSIVE small(x) AS (SELECT 2 UNION ALL SELECT x + 1 FROM small WHERE x < 12), r(n) AS (SELECT 1::BIGINT UNION SELECT n * x FROM r JOIN small ON n * x <= 2000) SELECT count(*), sum(n), max(n), count(*) FILTER (WHERE n % 7 = 0) FROM r
;
-- Two rows before each one, not only the last.
WITH RECURSIVE r(i, a, b, c) AS (SELECT 1, 0, 0, 1 UNION ALL SELECT i + 1, b, c, (a + b + c) % 1000003 FROM r WHERE i < 60) SELECT i, a FROM r WHERE i % 5 = 0 ORDER BY i DESC
;
-- Several columns that have to be different together, some of them null.
WITH RECURSIVE r(k, s, f) AS (SELECT n_regionkey, NULL::VARCHAR, n_nationkey % 3 = 0 FROM nation UNION SELECT (k + 1) % 5, CASE WHEN f THEN s ELSE 'step ' || k END, NOT f FROM r) SELECT k, s, f, count(*) OVER (PARTITION BY k) FROM r ORDER BY k, s NULLS FIRST, f
;
-- Customers that are reached over the orders of the ones before, with everything that's known about them.
WITH RECURSIVE r(k, depth) AS (SELECT c_custkey, 0 FROM customer WHERE c_name = 'Customer#000000370' UNION SELECT o_orderkey % 150000, depth + 1 FROM r JOIN orders ON o_custkey = k WHERE depth < 3) SELECT depth, c_mktsegment, count(*), sum(c_acctbal) FROM r JOIN customer ON c_custkey = k GROUP BY ROLLUP (depth, c_mktsegment) ORDER BY 1 NULLS LAST, 2 NULLS LAST
;
-- A recursion in a subquery, once for each row around it.
SELECT r_name, (WITH RECURSIVE r(n) AS (SELECT r_regionkey UNION ALL SELECT n + 5 FROM r WHERE n + 5 < 25) SELECT string_agg(n_name, ', ' ORDER BY n_name) FROM r JOIN nation ON n_nationkey = n) FROM region ORDER BY 1
;
-- Rows that come from every round, but only the first ones of all of them are needed.
WITH RECURSIVE r(k, p, n) AS (SELECT l_orderkey, l_extendedprice, 0 FROM lineitem WHERE l_orderkey < 5000 UNION ALL SELECT k, (p * 0.9)::DECIMAL(15, 2), n + 1 FROM r WHERE n < 8) SELECT k, p, n FROM r ORDER BY p DESC, k, n LIMIT 15
