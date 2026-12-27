-- `UNION`, `INTERSECT` and `EXCEPT`, also with joins over them

SELECT n_name, u.kind, count(*), sum(u.amount), min(u.day), max(u.label) FROM (SELECT o_custkey AS cust, o_totalprice AS amount, o_orderdate AS day, 'order' AS kind, o_clerk AS label FROM orders UNION ALL SELECT c_custkey, c_acctbal * 2, NULL, 'balance', c_name FROM customer WHERE c_acctbal > 0) AS u JOIN customer ON c_custkey = u.cust JOIN nation ON n_nationkey = c_nationkey GROUP BY ROLLUP (n_name, u.kind)
;
SELECT s_name, count(*), sum(q) FROM (SELECT l_suppkey AS s, l_quantity AS q FROM lineitem WHERE l_shipdate < DATE '1992-06-01' UNION ALL SELECT ps_suppkey, ps_availqty FROM partsupp WHERE ps_availqty < 50 UNION ALL SELECT s_suppkey, NULL FROM supplier) AS u LEFT JOIN supplier ON s_suppkey = u.s AND s_acctbal > 5000 GROUP BY s_name
;
SELECT count(*), sum(u.k), count(u.t), max(u.t) FROM (SELECT p_partkey AS k, upper(p_name) AS t FROM part UNION ALL SELECT s_suppkey, s_name || '-' || s_nationkey FROM supplier) AS u JOIN part ON p_partkey = u.k WHERE p_size < 10 AND u.t LIKE '%E%'
;
SELECT r_name, x.what, sum(x.v), sum(sum(x.v)) OVER (PARTITION BY r_name) FROM region JOIN nation ON n_regionkey = r_regionkey JOIN (SELECT s_nationkey AS n, s_acctbal AS v, 's' AS what FROM supplier UNION ALL SELECT c_nationkey, c_acctbal, 'c' FROM customer) AS x ON x.n = n_nationkey GROUP BY r_name, x.what
;
SELECT count(*), sum(o_totalprice) FROM orders WHERE o_custkey IN (SELECT c_custkey FROM customer WHERE c_mktsegment = 'BUILDING' UNION ALL SELECT s_suppkey FROM supplier)
;
SELECT count(*), sum(o_totalprice) FROM orders WHERE o_custkey NOT IN (SELECT c_custkey FROM customer WHERE c_mktsegment <> 'BUILDING' UNION ALL SELECT s_suppkey FROM supplier)
;
SELECT c_mktsegment, count(*), sum((SELECT max(v) FROM (SELECT o_custkey AS k, o_totalprice AS v FROM orders UNION ALL SELECT s_suppkey, s_acctbal FROM supplier) AS u WHERE u.k = c_custkey)) FROM customer GROUP BY c_mktsegment
;
SELECT a.kind, b.kind, count(*) FROM (SELECT n_nationkey AS k, 'n' AS kind FROM nation UNION ALL SELECT r_regionkey, 'r' FROM region) AS a FULL JOIN (SELECT s_nationkey AS k, 's' AS kind FROM supplier UNION ALL SELECT p_size, 'p' FROM part) AS b ON a.k = b.k GROUP BY CUBE (a.kind, b.kind)
;
SELECT count(*), sum(d) FROM (SELECT l_orderkey AS k, l_extendedprice / l_quantity AS d FROM lineitem UNION ALL SELECT o_orderkey, o_totalprice / 7 FROM orders) AS u JOIN orders ON o_orderkey = u.k WHERE o_orderdate = DATE '1995-03-15'
;
-- DuckDB: median(u.p) → median(u.p::DOUBLE)
SELECT u.y, count(*), median(u.p), count(DISTINCT u.k) FROM (SELECT o_custkey AS k, extract(year FROM o_orderdate) AS y, o_totalprice AS p FROM orders UNION ALL SELECT c_custkey, 1990, c_acctbal FROM customer) AS u JOIN customer ON c_custkey = u.k JOIN nation ON n_nationkey = c_nationkey AND n_name IN ('CHINA', 'PERU') GROUP BY u.y
;
SELECT n_name, r_name, count(*) FROM nation, region, supplier, customer WHERE n_regionkey = r_regionkey AND s_nationkey = n_nationkey AND c_nationkey = n_nationkey AND r_name = 'NOWHERE' GROUP BY n_name, r_name
;
SELECT count(*), sum(k) FROM (SELECT u.k FROM (SELECT * FROM (SELECT p_partkey AS k, p_size AS s FROM part UNION ALL SELECT s_suppkey, s_nationkey FROM supplier) AS i WHERE s > 20 UNION ALL SELECT ps_partkey, ps_suppkey FROM partsupp) AS u JOIN supplier ON s_suppkey = u.s) AS z
;
WITH u AS (SELECT o_custkey AS k, o_totalprice AS v FROM orders UNION ALL SELECT s_suppkey, s_acctbal FROM supplier) SELECT count(*), sum(a.v - b.v) FROM u AS a JOIN u AS b ON a.k = b.k WHERE a.v > 300000 AND b.v < 5000
