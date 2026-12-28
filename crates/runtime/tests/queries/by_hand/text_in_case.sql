-- Text that's put together within a CASE, where something in it can't be calculated for other rows. Such a row must not make the query fail.

SELECT CASE WHEN l_quantity < 50 THEN 'n' || (9223372036854775807 - 49 + CAST(l_quantity AS BIGINT)) ELSE 'most' END AS t, count(*) FROM lineitem GROUP BY 1 ORDER BY 1
;
SELECT CASE WHEN o_orderkey % 2 = 0 THEN 'half: ' || (o_orderkey * 4611686018427387 // 1000000) ELSE 'odd' END AS t, count(*) FROM orders WHERE o_orderkey < 500 GROUP BY 1 ORDER BY 1
;
-- Several results that are put together become a single text. The financial year starts in July.
SELECT CASE month(o_orderdate) WHEN 1 THEN 'January ' || year(o_orderdate) WHEN 2 THEN 'February ' || year(o_orderdate) WHEN 3 THEN 'March ' || year(o_orderdate) WHEN 4 THEN 'April ' || year(o_orderdate) WHEN 5 THEN 'May ' || year(o_orderdate)
    WHEN 6 THEN 'June ' || year(o_orderdate) WHEN 7 THEN 'July of ' || (year(o_orderdate) + 1) WHEN 8 THEN 'August of ' || (year(o_orderdate) + 1) WHEN 9 THEN 'September of ' || (year(o_orderdate) + 1) WHEN 10 THEN 'October of ' || (year(o_orderdate) + 1)
    WHEN 11 THEN 'November of ' || (year(o_orderdate) + 1) ELSE 'December of ' || (year(o_orderdate) + 1) END AS t, count(*), min(o_orderkey) FROM orders GROUP BY t ORDER BY t
;
-- They don't have the same parts, and one of them is always null.
SELECT o_orderkey, CASE o_orderstatus WHEN 'F' THEN 'finished, ' || (o_custkey * 2) WHEN 'O' THEN 'open since ' || o_orderdate || ', for ' || o_totalprice || ' and ' || (o_custkey + 1) || '!' WHEN 'P' THEN NULL END AS t FROM orders WHERE o_orderkey < 3000 ORDER BY o_orderkey
;
-- Nested ones without an `ELSE`, where the first line can't be calculated.
SELECT CASE WHEN l_linenumber > 1 THEN CASE WHEN l_quantity > 25 THEN 'many: ' || (100 // (l_linenumber - 1)) WHEN l_discount > 0.05 THEN l_shipmode || ' ' || (l_linenumber * 10) ELSE l_shipmode END WHEN l_returnflag = 'R' THEN 'first, ' || (l_linenumber + 7) END AS t, count(*)
FROM lineitem GROUP BY t ORDER BY t
;
SELECT n_name, CASE WHEN c_custkey IS NULL THEN 'nobody' WHEN c_acctbal < 0 THEN c_name || ' owes ' || (0 - c_acctbal) WHEN c_custkey % 3 = 0 THEN 'customer ' || (c_custkey + 1) || ' of ' || n_name END AS t
FROM nation LEFT JOIN customer ON c_nationkey = n_nationkey AND c_custkey < 200 AND c_acctbal < 3000 ORDER BY n_name, t
;
-- As a condition, and in a function.
SELECT count(*), max(upper(CASE WHEN l_linenumber < 3 THEN 'a' || (l_linenumber + 1) WHEN l_linenumber < 5 THEN l_shipmode || (l_linenumber - 1) ELSE l_shipinstruct END)) FROM lineitem
WHERE CASE WHEN l_linenumber < 3 THEN 'a' || (l_linenumber + 1) WHEN l_linenumber < 5 THEN l_shipmode || (l_linenumber - 1) ELSE l_shipinstruct END IN ('a2', 'RAIL3', 'NONE')
