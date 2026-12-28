-- Queries that once were wrong or crashed

WITH t(id) AS (SELECT * FROM (VALUES (1), (2), (3)) v), o(x) AS (SELECT * FROM (VALUES (2), (7)) v) SELECT t.id FROM t LEFT JOIN o ON o.x = t.id WHERE greatest(o.x, 5) = 5 ORDER BY 1
;
WITH t(id) AS (SELECT * FROM (VALUES (1), (2), (3)) v), o(x) AS (SELECT * FROM (VALUES (2), (7)) v) SELECT id, (SELECT least(o.x, 5) FROM o WHERE o.x = t.id) AS g FROM t ORDER BY 1
;
WITH t(id) AS (SELECT * FROM (VALUES (1), (2), (3)) v), o(x, s) AS (SELECT * FROM (VALUES (2, 'b'), (7, 'c')) v) SELECT t.id, greatest(o.s, 'a'), least(o.x, t.id, 9) FROM t LEFT JOIN o ON o.x = t.id WHERE least(o.s, 'z') > 'a' ORDER BY 1
;
WITH t(k, x) AS (SELECT * FROM (VALUES (1, 5), (2, 6), (2, 7), (3, 8), (4, 9)) v), w AS (SELECT k, x FROM t WHERE x = 5 LIMIT 1) SELECT k FROM (SELECT DISTINCT k, x FROM w WHERE x < 9) AS d WHERE k * x = 4 UNION ALL SELECT max(x) FROM w
;
WITH t(k, x) AS (SELECT * FROM (VALUES (1, 5), (2, 6), (2, 7), (3, 8), (4, 9)) v), w AS (SELECT k, x FROM t WHERE x = 5 LIMIT 1) SELECT (SELECT max(x) FROM w), count(*) FROM (SELECT DISTINCT k, x FROM w WHERE x < 9) AS d WHERE 20 // x = 5
;
WITH w AS (SELECT max(o_custkey) AS k, count(*) AS n FROM orders WHERE o_totalprice > 500000) SELECT c_name, k * n FROM (SELECT DISTINCT k, n FROM w WHERE n > 1) AS d JOIN customer ON c_custkey = k WHERE k * n > 5 UNION ALL SELECT 'x', n FROM w
;
WITH t(id, k, x) AS (SELECT * FROM (VALUES (1, 1, 5), (2, 2, 6), (3, 2, 7), (4, 3, 8), (5, 4, 9)) v) SELECT k FROM (SELECT k, x, row_number() OVER (ORDER BY id) AS n FROM t WHERE x > 5) AS q WHERE k = 2 UNION ALL SELECT max(k) FROM t
;
SELECT k, count(*) FROM (SELECT o_custkey AS k FROM (SELECT o_custkey, rank() OVER (PARTITION BY o_custkey ORDER BY o_totalprice) AS r FROM orders WHERE o_totalprice > 300000) AS q WHERE o_custkey < 5000 UNION ALL SELECT c_custkey FROM customer WHERE c_nationkey = 3 AND c_custkey < 5000) AS u GROUP BY k ORDER BY k
;
SELECT count(*), sum(k) FROM (SELECT o_custkey AS k, x FROM (SELECT o_custkey, c_name AS x, row_number() OVER (ORDER BY o_orderkey) AS r FROM orders JOIN customer ON o_custkey = c_custkey WHERE o_totalprice > 300000) AS q WHERE x < 'Customer#000050000' UNION ALL SELECT s_suppkey, s_name FROM supplier) AS u
;
SELECT (SELECT count(*) FROM nation AS a JOIN nation AS b ON a.n_regionkey = b.n_regionkey WHERE (SELECT max(r_regionkey) FROM region WHERE r_regionkey < -99) IS NULL)
;
SELECT (SELECT count(*) FROM nation AS a JOIN nation AS b ON a.n_regionkey = b.n_regionkey WHERE CASE WHEN (SELECT max(r_regionkey) FROM region WHERE r_regionkey < -99) IS NULL THEN a.n_nationkey > 5 ELSE false END)
;
WITH a(k) AS (SELECT * FROM (VALUES (1), (5)) v OFFSET 1), b(k) AS (SELECT * FROM (VALUES (1), (8), (0)) v OFFSET 1) SELECT CASE WHEN k > 5 THEN (SELECT count(*) + p.k FROM a) ELSE 3 END AS x FROM b AS p WHERE k > 7 AND k < CASE WHEN k > 11 THEN (SELECT count(*) + p.k FROM a) ELSE 3 END
;
WITH a(k) AS (SELECT * FROM (VALUES (1), (5)) v OFFSET 1), b(k) AS (SELECT * FROM (VALUES (1), (8), (0)) v OFFSET 1) SELECT count(*), sum(x), min(x) FROM (SELECT CASE WHEN k > 5 THEN (SELECT count(*) + p.k FROM a) ELSE 3 END AS x FROM b AS p WHERE k > 7 AND k < CASE WHEN k > 11 THEN (SELECT count(*) + p.k FROM a) ELSE 3 END) AS q
;
WITH a(k) AS (SELECT * FROM (VALUES (1), (5)) v OFFSET 1), b(k) AS (SELECT * FROM (VALUES (1), (8), (0)) v OFFSET 1) SELECT x, k, count(*) FROM (SELECT k, CASE WHEN k > 5 THEN (SELECT count(*) + p.k FROM a) ELSE 3 END AS x FROM b AS p WHERE k > 7 AND k < CASE WHEN k > 11 THEN (SELECT count(*) + p.k FROM a) ELSE 3 END) AS q GROUP BY x, k ORDER BY x LIMIT 5
;
WITH offers AS (SELECT p_partkey, ps_supplycost, concat(p_name, ' (', s_name, ')') AS offer FROM part JOIN partsupp ON p_partkey = ps_partkey JOIN supplier ON ps_suppkey = s_suppkey), sales AS (SELECT o_orderkey, o_totalprice, concat(c_name, ' - ', o_orderkey) AS sale FROM customer JOIN orders ON c_custkey = o_custkey) SELECT count(*), count(DISTINCT p_partkey), min(offer), max(sale) FROM offers JOIN sales ON ps_supplycost > o_totalprice WHERE trim(offer) LIKE '%chocolate%01)'
;
SELECT count(*), count(n_name), max(t) FROM (SELECT s_acctbal AS x, s_nationkey AS k, s_name || '/' || coalesce(c_name, '-') AS t FROM supplier LEFT JOIN customer ON c_custkey = s_suppkey AND c_acctbal > 0) AS a JOIN region ON x > 1000 * r_regionkey LEFT JOIN nation ON n_nationkey = k AND n_regionkey = r_regionkey WHERE t LIKE '%7/%9'
;
SELECT count(*), max(t), count(r_name) FROM (SELECT s_acctbal AS x, s_name || '/' || n_name AS t FROM supplier JOIN nation ON s_nationkey = n_nationkey) AS a JOIN customer ON x > c_acctbal + 10000 FULL JOIN region ON r_regionkey = c_nationkey WHERE t LIKE '%7/%A' OR r_regionkey = 3
;
WITH t(d) AS (SELECT CAST(x AS DOUBLE) FROM (VALUES ('-25240886.583138626'), ('33898.85657903711'), ('0.12345678901234567')) v(x)) SELECT d, d = -25240886.583138626, d IN (33898.85657903711, -25240886.583138626), d >= 0.12345678901234567 AND d <= 0.12345678901234567 FROM t ORDER BY d
