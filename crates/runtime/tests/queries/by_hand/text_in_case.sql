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
;
SELECT CASE l_linenumber WHEN 1 THEN 'first' WHEN 2 THEN 'second' WHEN 3 THEN 'third' WHEN 4 THEN 'fourth' WHEN 5 THEN 'fifth, which has a longer text' END AS place, count(*), sum(l_quantity) FROM lineitem GROUP BY place
;
SELECT sum(CASE l_linenumber WHEN 1 THEN 10 WHEN 2 THEN 25 WHEN 3 THEN 5 WHEN 4 THEN 0 ELSE 1 END * l_quantity), max(CASE l_linenumber WHEN 7 THEN 'x' WHEN 6 THEN 'y' WHEN 5 THEN 'z' WHEN 3 THEN 'w' ELSE l_shipmode END) FROM lineitem
;
SELECT CASE p_size WHEN 1 THEN 'one' WHEN 2 THEN 'two' WHEN 3 THEN 'three' WHEN 2 THEN 'never' WHEN 50 THEN 'fifty' ELSE 'many' END AS size, count(*), min(p_name) FROM part GROUP BY size
;
SELECT CASE nullif(p_size, 7) WHEN 1 THEN 'one' WHEN 2 THEN 'two' WHEN 3 THEN 'three' WHEN 4 THEN 'four' ELSE 'others and null' END || p_brand AS t, count(*) FROM part GROUP BY t
;
SELECT count(*) FROM orders WHERE CASE extract(month FROM o_orderdate) WHEN 1 THEN 31 WHEN 2 THEN 28 WHEN 3 THEN 31 WHEN 4 THEN 30 WHEN 5 THEN 31 WHEN 6 THEN 30 WHEN 7 THEN 31 WHEN 8 THEN 31 WHEN 9 THEN 30 WHEN 10 THEN 31 WHEN 11 THEN 30 WHEN 12 THEN 31 END = extract(day FROM o_orderdate)
