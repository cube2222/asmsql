-- Window functions

SELECT * FROM (SELECT o_custkey, o_orderkey, o_totalprice, row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey) AS rn FROM orders) AS t WHERE rn = 1
;
SELECT o_custkey, o_orderkey FROM orders QUALIFY rank() OVER (PARTITION BY o_custkey ORDER BY o_totalprice DESC, o_orderkey) <= 2 AND o_custkey % 10 = 3
;
SELECT n_name, o_orderpriority, s, rank() OVER (PARTITION BY g ORDER BY s DESC, n_name) AS r FROM (SELECT n_name, o_orderpriority, grouping(n_name, o_orderpriority) AS g, sum(o_totalprice) AS s FROM orders JOIN customer ON c_custkey = o_custkey JOIN nation ON n_nationkey = c_nationkey GROUP BY ROLLUP (n_name, o_orderpriority)) AS t
;
SELECT n_name, count(*) AS n, sum(count(*)) OVER (ORDER BY n_name) AS running, count(*) * 100 / sum(count(*)) OVER () AS share, lag(count(*), 1, 0) OVER (ORDER BY n_name) AS before FROM customer JOIN nation ON n_nationkey = c_nationkey GROUP BY n_name
;
SELECT o_orderdate, sum(p), sum(m), max(x) FROM (SELECT o_orderdate, o_totalprice AS p, sum(o_totalprice) OVER (ORDER BY o_orderdate, o_orderkey ROWS BETWEEN 6 PRECEDING AND CURRENT ROW) AS m, max(o_totalprice) OVER (ORDER BY o_orderdate, o_orderkey ROWS BETWEEN 100 PRECEDING AND 5 FOLLOWING) AS x FROM orders) AS t GROUP BY o_orderdate
;
SELECT d, c, sum(c) OVER (ORDER BY d RANGE BETWEEN INTERVAL '7' DAY PRECEDING AND CURRENT ROW) AS week, min(c) OVER (ORDER BY d RANGE BETWEEN INTERVAL '1' MONTH PRECEDING AND INTERVAL '3' DAY FOLLOWING) AS least, avg(c) OVER (ORDER BY d ROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING EXCLUDE CURRENT ROW) AS around FROM (SELECT o_orderdate AS d, count(*) AS c FROM orders WHERE o_orderpriority = '1-URGENT' GROUP BY o_orderdate) AS t
;
SELECT p_partkey, ntile(7) OVER w, percent_rank() OVER w, cume_dist() OVER w, dense_rank() OVER (PARTITION BY p_brand ORDER BY p_size), nth_value(p_name, 3) OVER w, first_value(p_name) OVER w, last_value(p_name) OVER (w ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM part WINDOW w AS (PARTITION BY p_brand ORDER BY p_retailprice, p_partkey)
;
SELECT s_suppkey, lag(v IGNORE NULLS) OVER (ORDER BY s_suppkey), lead(v, 2 IGNORE NULLS) OVER (ORDER BY s_suppkey), last_value(v IGNORE NULLS) OVER (ORDER BY s_suppkey), count(v) OVER (ORDER BY s_suppkey ROWS 10 PRECEDING) FROM (SELECT s_suppkey, CASE WHEN s_suppkey % 3 = 0 THEN s_acctbal END AS v FROM supplier) AS t
;
SELECT k, kind, amount, sum(amount) OVER (PARTITION BY k ORDER BY kind, amount ROWS UNBOUNDED PRECEDING) FROM (SELECT o_custkey AS k, 'o' AS kind, o_totalprice AS amount FROM orders WHERE o_custkey < 3000 UNION ALL SELECT c_custkey, 'c', c_acctbal FROM customer WHERE c_custkey < 3000) AS u
;
SELECT c_mktsegment, count(*), sum(r) FROM (SELECT c_mktsegment, c_custkey, rank() OVER (PARTITION BY c_nationkey ORDER BY c_acctbal DESC) AS r FROM customer) AS t JOIN (SELECT o_custkey, count(*) AS n FROM orders GROUP BY o_custkey) AS o ON o_custkey = c_custkey WHERE r <= 100 AND n > 5 GROUP BY c_mktsegment
;
SELECT DISTINCT p_brand, count(*) OVER (PARTITION BY p_brand), max(p_retailprice) OVER (PARTITION BY p_brand, p_container) FROM part WHERE p_size < 5
;
SELECT c_custkey, (SELECT max(r) FROM (SELECT o_totalprice, row_number() OVER (ORDER BY o_totalprice, o_orderkey) AS r FROM orders WHERE o_custkey = c_custkey) AS x WHERE o_totalprice < 100000) FROM customer WHERE c_custkey < 5000
;
SELECT l_shipmode, l_orderkey, l_linenumber, sum(l_quantity) OVER (PARTITION BY l_shipmode ORDER BY l_orderkey, l_linenumber GROUPS BETWEEN 2 PRECEDING AND 1 FOLLOWING EXCLUDE TIES) AS q FROM lineitem WHERE l_orderkey < 200000
;
SELECT count(*), sum(q), max(r), sum(d) FROM (SELECT sum(l_quantity) OVER (PARTITION BY l_suppkey ORDER BY l_shipdate, l_orderkey, l_linenumber) AS q, row_number() OVER (ORDER BY l_extendedprice, l_orderkey, l_linenumber) AS r, dense_rank() OVER (PARTITION BY l_shipmode ORDER BY l_partkey) AS d FROM lineitem) AS t
;
-- DuckDB: median(o_totalprice) → median(o_totalprice::DOUBLE)
SELECT o_orderstatus, stddev(z), max(m) FROM (SELECT o_orderstatus, o_custkey, stddev(o_totalprice) OVER (PARTITION BY o_custkey ORDER BY o_orderkey) AS z, median(o_totalprice) OVER (PARTITION BY o_orderstatus) AS m FROM orders) AS t GROUP BY o_orderstatus
;
SELECT x, last_value(x) OVER (ORDER BY x), sum(x) OVER (ORDER BY x DESC NULLS LAST RANGE BETWEEN 1 PRECEDING AND 2 FOLLOWING), rank() OVER (ORDER BY x NULLS FIRST) FROM (VALUES (1), (2), (2), (NULL), (5), (NULL), (7)) AS t(x)
;
SELECT count(*) FROM (SELECT o_orderkey FROM orders QUALIFY row_number() OVER (PARTITION BY o_clerk ORDER BY o_orderkey) = 1 UNION ALL SELECT c_custkey FROM customer QUALIFY row_number() OVER (PARTITION BY c_nationkey ORDER BY c_custkey) <= 3) AS u
;
SELECT a, stddev(CASE WHEN a = 1 THEN b ELSE 5000000007 END) FROM (VALUES (1, 5000000010), (1, NULL), (2, 3), (2, 4)) AS t(a, b) GROUP BY a
;
SELECT o_custkey, o_orderkey, string_agg(o_orderstatus, ' > ') OVER w AS last_three, array_agg(o_orderkey) OVER (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS around, sum(o_totalprice) OVER w FROM orders WHERE o_custkey < 2000 WINDOW w AS (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)
;
SELECT max(length(names)), sum(length(names)), count(DISTINCT names) FROM (SELECT string_agg(c_name, ', ') OVER (PARTITION BY c_nationkey ORDER BY c_acctbal, c_custkey ROWS 20 PRECEDING) AS names FROM customer) AS t
;
-- The usual price of the last 100 orders, how far off each one is, and how many customers these were.
SELECT o_orderkey, o_totalprice, median(o_totalprice::DOUBLE) OVER w AS usual, o_totalprice / median(o_totalprice::DOUBLE) OVER w AS times, count(DISTINCT o_custkey) OVER w AS customers
FROM orders WHERE o_orderdate < DATE '1992-03-01' WINDOW w AS (ORDER BY o_orderdate, o_orderkey ROWS 99 PRECEDING) ORDER BY times DESC, o_orderkey LIMIT 20
;
-- How many different customers and clerks there were in the 30 days up to each day, and since the start.
SELECT o_orderdate, count(DISTINCT o_custkey) OVER (ORDER BY o_orderdate RANGE INTERVAL 30 DAY PRECEDING) AS month, count(DISTINCT o_clerk) OVER (ORDER BY o_orderdate) AS clerks
FROM orders WHERE o_custkey % 50 = 1 QUALIFY row_number() OVER (PARTITION BY o_orderdate ORDER BY o_orderkey) = 1 ORDER BY o_orderdate
;
-- The spread of the last quantities for each part.
SELECT l_partkey, l_orderkey, l_linenumber, quantile_disc(l_quantity, 0.1) OVER w, quantile_disc(l_quantity, 0.9) OVER w, median(l_shipdate) OVER w
FROM lineitem WHERE l_partkey < 200 WINDOW w AS (PARTITION BY l_partkey ORDER BY l_shipdate, l_orderkey, l_linenumber ROWS BETWEEN 5 PRECEDING AND 5 FOLLOWING EXCLUDE CURRENT ROW)
