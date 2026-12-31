-- Grouping by the rows of a joined table, before a join, and medians

SELECT c_name, c_address, c_phone, sum(o_totalprice) AS s, count(*) FROM orders JOIN customer ON c_custkey = o_custkey GROUP BY c_name, c_address, c_phone ORDER BY s DESC, c_name LIMIT 20
;
SELECT c_mktsegment, c_comment, count(*), max(o_orderdate) FROM orders JOIN customer ON c_custkey = o_custkey GROUP BY c_mktsegment, c_comment
;
SELECT n_name, c_mktsegment, count(*), sum(l_extendedprice) FROM lineitem JOIN orders ON o_orderkey = l_orderkey JOIN customer ON c_custkey = o_custkey JOIN nation ON n_nationkey = c_nationkey GROUP BY n_name, c_mktsegment
;
SELECT p_brand, p_name, s_name, sum(l_quantity) AS q FROM lineitem JOIN part ON p_partkey = l_partkey JOIN supplier ON s_suppkey = l_suppkey WHERE p_size = 7 GROUP BY p_brand, p_name, s_name
;
SELECT c_name, count(o_orderkey), min(o_orderpriority) FROM orders RIGHT JOIN customer ON c_custkey = o_custkey AND o_totalprice > 400000 GROUP BY c_name
;
SELECT c_name, o_orderstatus, count(*) FROM orders LEFT JOIN (SELECT * FROM customer WHERE c_acctbal > 5000) AS c ON c_custkey = o_custkey GROUP BY c_name, o_orderstatus
;
SELECT x, count(*), sum(o_totalprice), count(DISTINCT o_clerk) FROM orders JOIN (SELECT c_custkey, substring(c_phone, 1, 2) || c_mktsegment AS x FROM customer) AS c ON c_custkey = o_custkey GROUP BY x HAVING count(*) > 10
;
-- DuckDB: median(o_totalprice) → median(o_totalprice::DOUBLE)
SELECT x, y, count(*), median(o_totalprice) FROM orders JOIN (SELECT c_custkey, CASE WHEN c_custkey % 5 = 0 THEN NULL ELSE c_mktsegment END AS x, CASE WHEN c_custkey % 7 = 0 THEN NULL ELSE c_nationkey END AS y FROM customer) AS c ON c_custkey = o_custkey GROUP BY x, y
;
SELECT c_name, c_nationkey, count(*) AS n, rank() OVER (PARTITION BY c_nationkey ORDER BY count(*) DESC, c_name) AS r FROM orders JOIN customer ON c_custkey = o_custkey GROUP BY c_name, c_nationkey QUALIFY r <= 3
;
SELECT c_mktsegment, c_name, count(*) FROM orders JOIN customer ON c_custkey = o_custkey WHERE c_custkey < 1000 GROUP BY ROLLUP (c_mktsegment, c_name)
;
SELECT s_name, s_address, u.kind, sum(u.q) FROM (SELECT l_suppkey AS s, l_quantity AS q, 'l' AS kind FROM lineitem UNION ALL SELECT ps_suppkey, ps_availqty, 'p' FROM partsupp) AS u JOIN supplier ON s_suppkey = u.s GROUP BY s_name, s_address, u.kind
;
SELECT count(*), sum(n), min(k), max(k) FROM (SELECT c_name || c_address AS k, sum(l_quantity) AS n FROM lineitem JOIN orders ON o_orderkey = l_orderkey JOIN customer ON c_custkey = o_custkey GROUP BY c_name, c_address, c_custkey) AS t
;
SELECT DISTINCT c_mktsegment, p_type FROM lineitem JOIN orders ON o_orderkey = l_orderkey JOIN customer ON c_custkey = o_custkey JOIN part ON p_partkey = l_partkey
;
SELECT a.p_brand, b.p_container, count(*) FROM part AS a JOIN part AS b ON a.p_size = b.p_size AND a.p_partkey = b.p_partkey + 1 GROUP BY a.p_brand, b.p_container
;
-- Keys whose columns have dictionaries, also if they're calculated
SELECT l_shipmode, l_returnflag, count(*), sum(l_quantity), avg(l_discount), max(l_receiptdate) FROM lineitem GROUP BY ALL
;
SELECT year(l_shipdate) AS y, upper(l_linestatus) AS status, count(*), max(l_extendedprice) FROM lineitem WHERE l_discount > 0.05 AND l_shipmode <> 'MAIL' GROUP BY ALL
;
SELECT l_suppkey, count(*) AS n, sum(l_extendedprice) AS price, min(l_commitdate) FROM lineitem WHERE l_shipinstruct IN ('NONE', 'COLLECT COD') GROUP BY l_suppkey HAVING count(*) > 350
;
SELECT o_orderstatus, count(DISTINCT o_clerk), sum(o_totalprice) FROM orders WHERE o_orderpriority LIKE '1%' GROUP BY o_orderstatus
;
SELECT l_shipinstruct, l_shipmode, count(*), stddev(l_quantity) FROM lineitem WHERE l_orderkey < 30000 OR l_orderkey > 5990000 GROUP BY ROLLUP (l_shipinstruct, l_shipmode)
