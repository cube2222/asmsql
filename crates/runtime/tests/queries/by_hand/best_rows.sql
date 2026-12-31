-- The best row of each group: `arg_max`, `first` and so on, the latest row for each customer, and `DISTINCT ON`

SELECT o_custkey, arg_max(o_orderkey, o_totalprice) AS largest, arg_min(o_clerk, o_totalprice), max(o_totalprice), count(*) FROM orders GROUP BY o_custkey
;
SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey) = 1
;
SELECT * FROM (SELECT *, row_number() OVER (PARTITION BY l_suppkey ORDER BY l_extendedprice DESC NULLS LAST, l_orderkey, l_linenumber) AS n FROM lineitem WHERE l_shipmode <> 'AIR') AS t WHERE n = 1 AND l_quantity < 50
;
SELECT DISTINCT ON (c_nationkey) c_nationkey, c_name, c_acctbal, c_comment FROM customer ORDER BY c_nationkey, c_acctbal DESC, c_custkey
;
SELECT DISTINCT ON (l_partkey % 1000, l_shipmode) l_partkey % 1000 AS p, l_shipmode, l_shipdate, l_comment FROM lineitem ORDER BY p, l_shipmode, l_shipdate DESC, l_orderkey, l_linenumber
;
SELECT n_name, o_orderkey, c_name, o_totalprice FROM (SELECT n_name, o_orderkey, c_name, o_totalprice, row_number() OVER (PARTITION BY n_nationkey ORDER BY o_totalprice DESC, o_orderkey) AS place FROM orders JOIN customer ON c_custkey = o_custkey JOIN nation ON n_nationkey = c_nationkey) AS t WHERE place = 1
;
SELECT o_orderpriority, count(*), avg(o_totalprice), count_if(l_returnflag = 'R'), bool_or(l_quantity = 50), bool_and(l_quantity > 0) FROM (SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey DESC) = 1) AS latest JOIN lineitem ON l_orderkey = o_orderkey GROUP BY o_orderpriority
;
SELECT c_custkey, c_name, (SELECT arg_max(o_orderkey, o_totalprice) FROM orders WHERE o_custkey = c_custkey) AS largest FROM customer WHERE c_custkey < 20000
;
SELECT n_name, arg_max(c_name, n), max(n) FROM (SELECT c_nationkey, c_name, count(*) * 100000 + c_custkey AS n FROM orders JOIN customer ON c_custkey = o_custkey GROUP BY c_custkey, c_nationkey, c_name) AS t JOIN nation ON n_nationkey = c_nationkey GROUP BY n_name
;
-- DuckDB: first(o_orderkey) → first(o_orderkey ORDER BY o_orderkey)
-- DuckDB: last(o_comment) → last(o_comment ORDER BY o_orderkey)
-- DuckDB: any_value(o_clerk) FILTER (WHERE o_orderstatus = 'P') → any_value(o_clerk ORDER BY o_orderkey) FILTER (WHERE o_orderstatus = 'P')
SELECT o_custkey % 5000 AS k, first(o_orderkey), last(o_comment), any_value(o_clerk) FILTER (WHERE o_orderstatus = 'P') FROM (SELECT * FROM orders ORDER BY o_orderkey) AS t GROUP BY k
;
SELECT o_orderpriority, extract(year FROM o_orderdate) AS y, arg_max(o_comment, o_totalprice), arg_min(o_orderdate, o_totalprice), count(DISTINCT o_custkey) FROM orders GROUP BY ROLLUP (o_orderpriority, y)
;
SELECT arg_max(l_comment, l_extendedprice * 1000000 + l_orderkey % 1000000), arg_min(l_shipdate, l_extendedprice * 1000000 + l_orderkey % 1000000), count(*) FROM lineitem
;
SELECT o_custkey, o_orderkey, first(o_orderkey) OVER w AS first, last(o_orderkey) OVER w AS last, arg_max(o_orderkey, o_totalprice) OVER (PARTITION BY o_custkey) AS largest FROM orders WHERE o_custkey < 1000 WINDOW w AS (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey ROWS 2 PRECEDING)
;
SELECT count(*), sum(o_totalprice) FROM orders WHERE o_orderkey IN (SELECT DISTINCT ON (o_custkey) o_orderkey FROM orders ORDER BY o_custkey, o_totalprice, o_orderkey)
;
SELECT s_name, p_name, ps_supplycost FROM (SELECT ps_partkey, ps_suppkey, ps_supplycost FROM partsupp QUALIFY row_number() OVER (PARTITION BY ps_partkey ORDER BY ps_supplycost, ps_suppkey) = 1) AS t JOIN part ON p_partkey = ps_partkey JOIN supplier ON s_suppkey = ps_suppkey WHERE p_size = 15 AND p_type LIKE '%BRASS'
;
-- Something else needs a text of the best rows after a function of it has left some of them out
SELECT o_custkey, o_orderkey, o_comment FROM (SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey) = 1) AS latest WHERE upper(o_comment) LIKE '%SPECIAL%'
;
SELECT latest.o_orderkey, latest.o_clerk, latest.o_comment, c_name FROM (SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_clerk ORDER BY o_totalprice DESC, o_orderkey) = 1) AS latest JOIN customer ON substring(c_name, 10) = lpad(substring(latest.o_clerk, 7), 9, '0') WHERE length(latest.o_comment) > 40
;
-- What people write around the latest row of each customer: conditions, `CASE`, joins and groups that need the same text in several ways
SELECT o_custkey, CASE WHEN o_orderstatus = 'F' THEN upper(o_orderpriority) ELSE o_orderpriority END AS priority, left(o_comment, 12) AS start, length(o_comment) FROM (SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey DESC) = 1) AS latest WHERE o_comment LIKE '%regular%' AND o_orderpriority <> '5-LOW'
;
SELECT c_custkey, c_name, latest.o_orderkey, latest.o_comment, lower(latest.o_orderpriority) FROM customer LEFT JOIN (SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey DESC) = 1) AS latest ON latest.o_custkey = c_custkey AND split_part(latest.o_orderpriority, '-', 1)::INT < 3 WHERE c_custkey < 20000 AND c_phone LIKE '1%'
;
SELECT split_part(o_orderpriority, '-', 2) AS priority, o_orderstatus, count(*), min(o_orderpriority), max(o_comment), sum(length(o_comment)) FROM (SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey DESC) = 1) AS latest WHERE substring(o_orderpriority, 1, 1) < '4' GROUP BY ALL
;
SELECT o_orderkey, o_comment, o_totalprice, upper(o_clerk) FROM (SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey DESC) = 1) AS latest WHERE trim(o_comment) LIKE 'c%' AND length(o_comment) % 2 = 0 ORDER BY o_totalprice DESC, o_orderkey LIMIT 25
;
SELECT o_orderkey, o_clerk, o_comment FROM (SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC, o_orderkey DESC) = 1) AS latest WHERE upper(o_clerk) IN (SELECT upper(o_clerk) FROM orders WHERE o_orderkey < 200) AND NOT EXISTS (SELECT * FROM nation WHERE n_nationkey = length(o_comment))
;
SELECT p_name, s_name, l_comment, l_shipinstruct FROM (SELECT DISTINCT ON (l_partkey) * FROM lineitem ORDER BY l_partkey, l_shipdate DESC, l_orderkey, l_linenumber) AS last JOIN part ON p_partkey = l_partkey AND lower(p_mfgr) = 'manufacturer#1' JOIN supplier ON s_suppkey = l_suppkey WHERE lower(l_shipinstruct) LIKE '%person' AND replace(l_comment, ' ', '') LIKE 'a%'
