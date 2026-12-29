-- `PIVOT`, `UNPIVOT`, and `VALUES` that use the tables before them

PIVOT orders ON o_orderstatus USING sum(o_totalprice) AS total, max(o_orderdate) AS last GROUP BY o_orderpriority ORDER BY o_orderpriority
;
PIVOT (SELECT *, year(l_shipdate) AS year FROM lineitem) ON l_shipmode, l_returnflag USING sum(l_quantity) GROUP BY l_linestatus, year
;
FROM (PIVOT (SELECT l_suppkey, l_shipmode, l_extendedprice * (1 - l_discount) AS revenue FROM lineitem) ON l_shipmode USING sum(revenue) GROUP BY l_suppkey) SELECT count(*), sum("AIR"), max("SHIP" - "MAIL"), sum("REG AIR" / "TRUCK") WHERE "RAIL" > 100000
;
SELECT * FROM (SELECT c_mktsegment, n_name, c_acctbal FROM customer JOIN nation ON n_nationkey = c_nationkey) PIVOT (avg(c_acctbal) FOR c_mktsegment IN ('BUILDING' AS building, 'MACHINERY' AS machinery)) AS p ORDER BY n_name
;
WITH months AS (SELECT o_clerk, month(o_orderdate) AS month, o_totalprice FROM orders WHERE o_orderdate < DATE '1993-01-01') SELECT count(*), sum("1"), sum("7"), sum("12"), count("2") FROM months PIVOT (sum(o_totalprice) FOR month IN (1, 2, 7, 12) GROUP BY o_clerk)
;
SELECT name, count(*), sum(value), min(p_partkey) FROM (UNPIVOT (SELECT p_partkey, p_size::DOUBLE AS size, p_retailprice::DOUBLE AS price, CASE WHEN p_size > 25 THEN p_partkey::DOUBLE END AS odd FROM part) ON size, price, odd INTO NAME name VALUE value) GROUP BY name
;
SELECT kind, date_trunc('month', day) AS month, count(*), max(l_comment) FROM (SELECT l_comment, l_shipdate AS shipped, l_commitdate AS promised, l_receiptdate AS received FROM lineitem WHERE l_orderkey % 5 = 0) UNPIVOT (day FOR kind IN (shipped, promised, received)) GROUP BY ALL
;
SELECT kind, value % 100 AS part, count(*) FROM orders, LATERAL (VALUES ('customer', o_custkey), ('order', o_orderkey), ('priority', o_shippriority)) AS v (kind, value) WHERE o_orderdate > DATE '1998-01-01' GROUP BY kind, part
;
SELECT v.name, sum(v.price), count(*), count(DISTINCT v.price) FROM part JOIN LATERAL (VALUES (p_brand, p_retailprice), (p_container, p_retailprice / 2)) AS v (name, price) ON v.price > 800 GROUP BY v.name
