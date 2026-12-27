-- `LIMIT`, the first rows of each group, and rows that are the same

SELECT DISTINCT o_orderpriority FROM orders JOIN lineitem ON l_orderkey = o_orderkey WHERE l_shipdate > l_commitdate ORDER BY 1
;
SELECT max(o_totalprice), min(c_name), count(DISTINCT c_nationkey) FROM customer LEFT JOIN orders ON o_custkey = c_custkey AND o_totalprice > 400000
;
SELECT max(n_name), min(r_name) FROM nation FULL JOIN region ON n_regionkey = r_regionkey AND n_nationkey > 20
;
SELECT max(n_name), min(r_name) FROM region LEFT JOIN nation ON n_nationkey > 30
;
SELECT max(r_name) FROM region LEFT JOIN nation ON n_nationkey > 30
;
WITH t AS (SELECT l_orderkey AS k, sum(l_quantity) AS q, count(*) AS n FROM lineitem GROUP BY l_orderkey) SELECT count(*), max(a.q), min(b.n) FROM t AS a JOIN t AS b ON a.k = b.k + 1 WHERE a.k < 50000 AND b.n > 3
;
WITH t AS (SELECT o_custkey AS k, max(o_totalprice) AS p FROM orders GROUP BY 1) SELECT (SELECT count(*) FROM t WHERE k < 1000), (SELECT max(p) FROM t WHERE k BETWEEN 2000 AND 3000), (SELECT min(p) FROM t WHERE p > 100000)
;
SELECT o_custkey, sum(o_totalprice) FROM orders GROUP BY o_custkey HAVING o_custkey < 20 AND count(*) > 5 ORDER BY 1
;
SELECT s, count(*), sum(k) FROM (SELECT 'a' AS s, o_orderkey AS k FROM orders UNION ALL SELECT 'b', l_orderkey FROM lineitem) WHERE s = 'b' OR k < 100 GROUP BY s ORDER BY s
;
SELECT id, rank() OVER (ORDER BY x, id DESC) AS k, row_number() OVER (ORDER BY x, id) AS r FROM (VALUES (1, 7), (2, 7), (3, 7), (4, 5)) AS t(id, x)
;
SELECT x, count(*) OVER (ORDER BY x RANGE BETWEEN 1 FOLLOWING AND 5 FOLLOWING), count(*) OVER (ORDER BY x RANGE BETWEEN 5 PRECEDING AND 1 PRECEDING), count(*) OVER (ORDER BY x DESC RANGE BETWEEN 2 FOLLOWING AND 3 FOLLOWING) FROM (VALUES (10), (9), (-7), (3), (NULL), (NULL), (4), (12), (12)) AS t(x)
