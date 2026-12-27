-- The smallest and largest values, which can come from the footers of files

SELECT count(*) AS n FROM nation GROUP BY GROUPING SETS ((), ())
;
SELECT count(*) AS n, max(o_orderkey) FROM orders GROUP BY GROUPING SETS ((), (), ())
;
SELECT min(CAST(n_nationkey - 5 AS BOOLEAN)), max(CAST(n_nationkey AS BOOLEAN)), min(CAST(n_nationkey AS BOOLEAN)) FROM nation
;
SELECT min(CAST(l_orderkey AS VARCHAR)), max(CAST(l_orderkey AS VARCHAR)), max(CAST(l_shipdate AS VARCHAR)) FROM lineitem
;
SELECT min(CAST(l_quantity AS INTEGER)), max(CAST(l_shipdate AS TIMESTAMP)), max(CAST(l_orderkey AS DOUBLE)), min(CAST(l_discount AS INTEGER)) FROM lineitem
;
SELECT count(*), max(o_orderkey) FROM orders HAVING count(*) > 5
;
SELECT count(*) + max(o_orderkey) AS x, rank() OVER (ORDER BY count(*)) FROM orders WHERE o_orderkey >= 0 ORDER BY 1 LIMIT 3
;
SELECT (SELECT max(o_orderkey) FROM orders) - (SELECT count(*) FROM orders WHERE o_orderkey < 0), count(DISTINCT o_orderkey) FROM orders WHERE o_orderkey < 100
;
SELECT count(o_orderkey), min(o_orderkey) FROM orders WHERE o_orderkey IS NOT NULL AND o_orderkey <> 7
;
SELECT count(*), max(l_orderkey) FROM (SELECT * FROM lineitem LIMIT 100000) AS t
