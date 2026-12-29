-- Intervals with months, days and time as columns
SELECT o_orderkey, age(DATE '2000-01-31', o_orderdate) AS age, age(o_orderdate, DATE '1995-03-31') AS since, o_shippriority * INTERVAL '1 month' + INTERVAL '26 hours' AS more FROM orders WHERE o_orderkey < 3000
;
SELECT age(DATE '1998-12-31', o_orderdate) AS age, count(*), min(o_orderkey) FROM orders WHERE o_custkey < 300 GROUP BY o_orderdate ORDER BY o_orderdate
;
SELECT o_orderpriority, min(i), max(i), count(DISTINCT i) FROM (SELECT o_orderpriority, age(DATE '1998-12-31', o_orderdate) AS i FROM orders WHERE o_orderdate > DATE '1998-06-30') AS o GROUP BY o_orderpriority
;
-- How long after the last order of the same customer, which is only days, as the difference of two timestamps
SELECT o_orderkey, i, i * 2 + INTERVAL '90 minutes', -i, CASE WHEN i > INTERVAL '1 year' THEN INTERVAL '1 year' ELSE i END AS most FROM (SELECT o_orderkey, o_orderdate::TIMESTAMP - lag(o_orderdate::TIMESTAMP) OVER (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey) AS i FROM orders WHERE o_custkey < 1000) AS o
;
-- An interval from a table with a few of them
SELECT p.i, count(*), max(o_orderdate + p.i), min(o_orderdate - p.i) FROM orders JOIN (VALUES ('1-URGENT', INTERVAL '1 day'), ('2-HIGH', INTERVAL '36 hours'), ('3-MEDIUM', INTERVAL '1 month'), ('4-NOT SPECIFIED', INTERVAL '1 month 2 days 3 hours'), ('5-LOW', NULL)) AS p(name, i) ON o_orderpriority = p.name GROUP BY p.i
;
SELECT l_shipmode, i, count(*) FROM (SELECT l_shipmode, to_days(l_receiptdate - l_shipdate) AS i FROM lineitem WHERE l_orderkey < 20000 UNION ALL SELECT 'at most', to_hours(24 * (l_receiptdate - l_commitdate)) FROM lineitem WHERE l_orderkey < 1000 AND l_receiptdate > l_commitdate) AS l WHERE i <= INTERVAL '1 week' AND l_shipmode <> 'at most' GROUP BY l_shipmode, i
;
SELECT count(*) FROM lineitem AS l JOIN (SELECT DISTINCT to_hours(24 * l_linenumber) AS i FROM lineitem) AS n ON to_days(l_receiptdate - l_shipdate) = n.i WHERE l_orderkey < 100000
;
SELECT o_custkey, list(age(o_orderdate, DATE '1996-02-29') ORDER BY o_orderkey) FROM orders WHERE o_custkey < 200 GROUP BY o_custkey
;
SELECT o_orderdate, i, rank() OVER (ORDER BY i DESC) FROM (SELECT DISTINCT o_orderdate, age(DATE '1996-02-29', o_orderdate) AS i FROM orders) AS o ORDER BY i DESC, o_orderdate LIMIT 100
;
SELECT l_shipmode, max(l_shipdate + (l_linenumber || ' months')::INTERVAL), sum(l_linenumber) FROM lineitem WHERE (l_linenumber || CASE WHEN l_linenumber > 3 THEN ' days' ELSE ' weeks' END)::INTERVAL >= INTERVAL '7 days' GROUP BY l_shipmode
;
SELECT count(*), count(i), max(i), min(i) FROM (SELECT TRY_CAST(l_comment AS INTERVAL) AS i FROM lineitem UNION ALL SELECT CAST(o_orderkey || ' minutes ' || o_custkey || ' seconds' AS INTERVAL) FROM orders) AS t
