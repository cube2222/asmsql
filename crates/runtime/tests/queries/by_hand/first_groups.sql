-- Groups with a `LIMIT` and an order by their keys, where the rows of all others are skipped

SELECT o_orderdate, count(*), sum(o_totalprice) FROM orders GROUP BY o_orderdate ORDER BY o_orderdate DESC LIMIT 7
;
SELECT l_orderkey, count(*), sum(l_quantity), count(DISTINCT l_suppkey) FROM lineitem GROUP BY l_orderkey ORDER BY l_orderkey LIMIT 10 OFFSET 1000
;
SELECT c_name, count(o_orderkey), max(o_orderdate) FROM customer LEFT JOIN orders ON o_custkey = c_custkey GROUP BY c_name ORDER BY c_name DESC LIMIT 20
;
SELECT date_trunc('month', l_shipdate) AS month, l_shipmode, count(*) AS n FROM lineitem JOIN orders ON o_orderkey = l_orderkey WHERE o_orderpriority = '1-URGENT' GROUP BY month, l_shipmode ORDER BY month, n DESC, l_shipmode LIMIT 9
;
SELECT count(*), sum(k) FROM (SELECT l_orderkey AS k, l_partkey, count(*) FROM lineitem GROUP BY l_orderkey, l_partkey ORDER BY k DESC, l_partkey LIMIT 5000)
;
SELECT count(*) FROM (SELECT o_custkey, o_clerk, count(*) FROM orders GROUP BY o_custkey, o_clerk LIMIT 100)
