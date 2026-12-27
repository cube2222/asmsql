-- `ROLLUP`, `CUBE` and `GROUPING SETS`

SELECT l_returnflag, l_linestatus, l_shipmode, sum(l_quantity), sum(l_extendedprice * (1 - l_discount)), avg(l_discount), count(*) FROM lineitem GROUP BY ROLLUP (l_returnflag, l_linestatus, l_shipmode)
;
-- DuckDB: median(o_totalprice) → median(o_totalprice::DOUBLE)
SELECT o_orderpriority, date_trunc('month', o_orderdate) AS m, o_orderstatus, count(DISTINCT o_custkey), median(o_totalprice), max(o_clerk) FROM orders GROUP BY CUBE (o_orderpriority, date_trunc('month', o_orderdate), o_orderstatus)
;
SELECT g, count(*), sum(q), max(n), sum(d) FROM (SELECT grouping(l_partkey, l_suppkey, l_shipdate) AS g, sum(l_quantity) AS q, count(*) AS n, count(DISTINCT l_orderkey) AS d FROM lineitem GROUP BY CUBE (l_partkey, l_suppkey, l_shipdate)) AS t GROUP BY g
;
SELECT c_mktsegment, n_name, r_name, count(*), sum(o_totalprice) FROM orders JOIN customer ON c_custkey = o_custkey JOIN nation ON n_nationkey = c_nationkey JOIN region ON r_regionkey = n_regionkey GROUP BY GROUPING SETS ((r_name, n_name), (r_name), (c_mktsegment, r_name), ()) HAVING count(*) > 1000
;
SELECT * FROM (SELECT l_shipmode, l_returnflag, sum(l_tax) AS t, grouping(l_shipmode) AS g FROM lineitem GROUP BY CUBE (l_shipmode, l_returnflag)) AS x WHERE l_shipmode = 'AIR' OR g = 1
;
SELECT o_custkey % 7 AS k, o_orderstatus, sum(o_totalprice), rank() OVER () FROM orders GROUP BY ROLLUP (k, o_orderstatus)
;
SELECT o_custkey % 7 AS k, o_orderstatus, sum(o_totalprice), sum(sum(o_totalprice)) OVER (PARTITION BY grouping(k), grouping(o_orderstatus)) FROM orders GROUP BY ROLLUP (k, o_orderstatus)
;
SELECT p_brand, p_size, stddev(p_retailprice), min(p_name), max(p_type), count(DISTINCT p_container) FROM part WHERE p_size < 0 GROUP BY ROLLUP (p_brand, p_size)
;
SELECT p_brand, p_size, p_container, p_partkey, count(*) AS n, max(p_name) AS m FROM part GROUP BY ROLLUP (p_brand, p_size, p_container, p_partkey) ORDER BY n DESC, p_brand, p_size, p_container, p_partkey, m LIMIT 5000
