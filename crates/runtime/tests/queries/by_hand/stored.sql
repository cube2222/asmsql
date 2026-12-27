-- Results that are used several times, or passed on to the next query

WITH t AS (SELECT o_custkey AS k FROM orders WHERE o_totalprice > 300000) SELECT count(*) FROM (SELECT k FROM t INTERSECT SELECT k FROM t)
;
WITH t AS (SELECT o_custkey AS k, max(o_totalprice) AS p FROM orders GROUP BY 1) SELECT count(*), (SELECT count(*) FROM t) FROM (SELECT k FROM t WHERE p > 400000 INTERSECT SELECT k FROM t)
;
WITH t AS (SELECT o_custkey AS k, count(*) AS n FROM orders GROUP BY 1), s AS (SELECT c_custkey AS k FROM customer WHERE c_nationkey = 3) SELECT count(*), (SELECT sum(n) FROM t) FROM (SELECT k FROM s INTERSECT SELECT k FROM t)
;
WITH t AS (SELECT o_custkey AS k, count(*) AS n FROM orders GROUP BY 1), s AS (SELECT c_custkey AS k FROM customer WHERE c_nationkey = 3) SELECT count(*) FROM (SELECT k FROM s EXCEPT SELECT k FROM t)
;
WITH t AS (SELECT o_custkey AS k, count(*) AS n FROM orders GROUP BY 1), s AS (SELECT c_custkey AS k FROM customer WHERE c_nationkey = 3 AND c_acctbal > 9000) SELECT a.k, a.n, (SELECT max(n) FROM t) AS m FROM t AS a JOIN (SELECT k FROM s INTERSECT SELECT k FROM t WHERE n > 5) AS b ON a.k = b.k ORDER BY a.k
;
WITH t AS (SELECT l_partkey AS k, sum(l_quantity) AS q FROM lineitem GROUP BY 1) SELECT count(*), sum(q) FROM t WHERE k IN (SELECT p_partkey FROM part WHERE p_size = 7 INTERSECT SELECT k FROM t WHERE q > 700 EXCEPT SELECT k FROM t WHERE q > 900)
;
WITH t AS (SELECT l_partkey AS k, sum(l_quantity) AS q FROM lineitem GROUP BY 1) (SELECT k FROM t WHERE k < 40 INTERSECT SELECT k FROM t) UNION ALL (SELECT k FROM t WHERE k BETWEEN 100 AND 120 EXCEPT SELECT k FROM t WHERE q > 700) ORDER BY 1
;
SELECT l_orderkey, l_linestatus, count(*), sum(l_quantity), max(l_partkey) FROM lineitem GROUP BY GROUPING SETS ((l_orderkey), (l_linestatus))
;
SELECT g, count(*), sum(n), sum(q), max(q), sum(k) FROM (SELECT grouping(l_orderkey, l_linestatus) AS g, l_orderkey AS k, count(*) AS n, sum(l_quantity) AS q FROM lineitem GROUP BY GROUPING SETS ((l_orderkey), (l_linestatus))) AS t GROUP BY g
;
SELECT g, count(*), sum(n), sum(q), min(c), max(c) FROM (SELECT grouping(l_orderkey, l_returnflag, l_linestatus) AS g, count(*) AS n, sum(l_extendedprice) AS q, min(l_comment) AS c FROM lineitem GROUP BY GROUPING SETS ((l_orderkey, l_returnflag), (l_returnflag, l_linestatus), (l_orderkey, l_linestatus))) AS t GROUP BY g
;
SELECT count(*), sum(m), sum(n), sum(q), max(p) FROM (SELECT l_orderkey, median(l_linenumber) AS m, count(*) AS n, sum(l_quantity) AS q, max(l_partkey) AS p FROM lineitem GROUP BY l_orderkey) AS t
;
SELECT count(*), sum(m), sum(x), sum(n), min(c) FROM (SELECT l_orderkey // 2 AS k, median(l_partkey) AS m, median(l_suppkey) AS x, count(*) AS n, min(l_shipinstruct) AS c FROM lineitem GROUP BY k) AS t
;
SELECT g, count(*), sum(m), sum(n), sum(d) FROM (SELECT grouping(l_orderkey, l_shipmode) AS g, median(l_linenumber) AS m, count(*) AS n, count(DISTINCT l_suppkey) AS d FROM lineitem GROUP BY GROUPING SETS ((l_orderkey), (l_shipmode))) AS t GROUP BY g
;
SELECT g, count(*), sum(n), sum(q), min(s), max(s) FROM (SELECT grouping(k, j) AS g, count(*) AS n, sum(q) AS q, max(s) AS s FROM (SELECT 'order ' || l_orderkey AS k, l_shipmode AS j, l_quantity AS q, l_comment AS s FROM lineitem) AS x GROUP BY GROUPING SETS ((k), (j), ())) AS t GROUP BY g
;
SELECT g, count(*), sum(n), sum(p) FROM (SELECT grouping(a, b) AS g, count(*) AS n, sum(l_partkey) AS p FROM (SELECT l_orderkey // 3 AS a, l_orderkey // 5 + 1 AS b, l_partkey FROM lineitem) AS x GROUP BY GROUPING SETS ((a), (b))) AS t GROUP BY g
;
SELECT g, count(*), sum(n), sum(p) FROM (SELECT grouping(a, b) AS g, count(*) AS n, sum(o_totalprice) AS p FROM (SELECT o_orderkey // 100 AS a, o_orderdate AS b, o_totalprice FROM orders) AS x GROUP BY GROUPING SETS ((a), (b), ())) AS t GROUP BY g
;
SELECT g, count(*), sum(n), sum(v), sum(z) FROM (SELECT grouping(a, b) AS g, count(*) AS n, sum(v) AS v, max(v) AS z FROM (SELECT r // 6 AS a, CASE WHEN r % 1000 < 3 THEN NULL ELSE r // 50 END AS b, r % 77 AS v FROM (SELECT l_orderkey * 8 + l_linenumber AS r FROM lineitem) AS y) AS x GROUP BY GROUPING SETS ((a), (b))) AS t GROUP BY g
;
SELECT count(*), min(l_orderkey), max(l_orderkey), count(l_comment) FROM lineitem
;
SELECT count(*), min(o_orderdate), max(o_orderdate), max(o_totalprice), min(o_custkey) FROM orders WHERE o_orderkey > 1000000
;
SELECT count(*), max(l_shipdate), min(l_quantity) FROM lineitem WHERE l_orderkey BETWEEN 100 AND 5000000
;
SELECT max(c_name), min(c_name), count(c_acctbal) FROM customer
;
SELECT count(*), max(p_retailprice) FROM part WHERE p_partkey > 900000
;
SELECT count(*), sum(ps_supplycost * l_quantity) FROM lineitem JOIN partsupp ON ps_partkey = l_partkey AND ps_suppkey = l_suppkey
;
SELECT count(*), sum(o_totalprice) FROM lineitem JOIN orders ON o_orderkey = l_orderkey AND o_custkey = l_partkey % 150000 + 1
;
SELECT count(*), count(b.o_orderkey), max(b.o_totalprice) FROM orders AS a LEFT JOIN orders AS b ON a.o_orderkey = b.o_orderkey AND a.o_custkey = b.o_custkey + a.o_shippriority AND a.o_orderdate = b.o_orderdate
;
SELECT count(*) FROM (SELECT l_orderkey, l_linenumber, l_partkey FROM lineitem WHERE l_shipmode = 'AIR' INTERSECT SELECT l_orderkey, l_linenumber, l_partkey FROM lineitem WHERE l_quantity < 10) AS t
;
SELECT count(*), sum(length(t)) FROM (SELECT string_agg(s_name, ',' ORDER BY s_acctbal DESC, s_suppkey) OVER (PARTITION BY n_regionkey) AS t, rank() OVER (ORDER BY s_phone, s_suppkey) AS r FROM supplier JOIN nation ON n_nationkey = s_nationkey) AS x WHERE r < 100
;
SELECT s_suppkey, string_agg(a, ',' ORDER BY z, s_suppkey) OVER (PARTITION BY k), count(*) OVER (PARTITION BY k), sum(s_suppkey) OVER (PARTITION BY z) FROM (SELECT s_suppkey, s_nationkey % 3 AS k, left(s_name, 3) || s_suppkey % 10 AS a, n_regionkey AS z FROM supplier JOIN nation ON n_nationkey = s_nationkey WHERE s_suppkey < 200) AS t
;
SELECT DISTINCT count(*) AS n FROM nation GROUP BY GROUPING SETS ((), ())
;
SELECT DISTINCT count(*) AS n, sum(n_regionkey) FROM nation GROUP BY GROUPING SETS ((), (), ())
;
SELECT count(*) AS n FROM nation GROUP BY GROUPING SETS ((), ())
;
SELECT k, count(*) AS n FROM (SELECT n_regionkey AS k FROM nation UNION ALL SELECT r_regionkey FROM region) AS u GROUP BY ROLLUP (k) UNION ALL SELECT s_nationkey, count(*) FROM supplier GROUP BY s_nationkey
;
SELECT k, sum(n) FROM (SELECT k, j, count(*) AS n FROM (SELECT n_regionkey AS k, n_nationkey % 3 AS j FROM nation UNION SELECT r_regionkey, 7 FROM region) AS u GROUP BY CUBE (k, j) UNION ALL SELECT s_nationkey, 1, count(*) FROM supplier GROUP BY s_nationkey) AS t GROUP BY k
;
SELECT k, count(*) AS n FROM (SELECT n_regionkey AS k FROM nation UNION ALL SELECT r_regionkey FROM region) AS u GROUP BY ROLLUP (k) UNION SELECT NULL, 30
