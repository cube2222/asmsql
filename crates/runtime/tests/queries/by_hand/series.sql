-- `generate_series` and `range`: filling gaps, and rows for each day between two dates

SELECT day, count(o_orderkey) AS orders, coalesce(sum(o_totalprice), 0) AS price FROM generate_series(DATE '1995-12-20', DATE '1996-01-10', INTERVAL '1 day') t(day) LEFT JOIN orders ON o_orderdate = day AND o_orderpriority = '1-URGENT' AND o_clerk < 'Clerk#000000020' GROUP BY day ORDER BY day
;
WITH months AS (SELECT date_trunc('month', o_orderdate) AS month, sum(o_totalprice) AS price FROM orders WHERE o_custkey = 370 GROUP BY month) SELECT s.month, price, sum(price) OVER (ORDER BY s.month) AS so_far FROM generate_series(TIMESTAMP '1992-01-01', TIMESTAMP '1998-08-01', INTERVAL '1 month') s(month) LEFT JOIN months ON months.month = s.month ORDER BY s.month
;
SELECT day, count(*) AS on_the_way, sum(l_quantity) FROM lineitem, generate_series(l_shipdate, l_receiptdate, INTERVAL '1 day') t(day) GROUP BY day ORDER BY on_the_way DESC, day LIMIT 20
;
SELECT o_custkey, month, (SELECT count(*) FROM orders o WHERE o.o_custkey = c.o_custkey AND date_trunc('month', o.o_orderdate) = month) AS orders FROM (SELECT o_custkey, min(o_orderdate) AS first, max(o_orderdate) AS last FROM orders WHERE o_custkey < 20 GROUP BY o_custkey) c, generate_series(date_trunc('month', first), last, INTERVAL '3 months') t(month)
;
SELECT low, low + 50000 AS high, count(o_orderkey) FROM range(0, 700000, 50000) t(low) LEFT JOIN orders ON floor(o_totalprice / 50000)::BIGINT * 50000 = low GROUP BY low ORDER BY low
;
SELECT o_orderkey, o_orderdate FROM orders WHERE o_orderkey IN (SELECT * FROM range(1, 6000000, 99999)) ORDER BY o_orderkey
;
SELECT count(*) AS missing, min(key), max(key) FROM generate_series(1, (SELECT max(o_orderkey) FROM orders)) t(key) WHERE NOT EXISTS (SELECT * FROM orders WHERE o_orderkey = key)
;
SELECT o_orderkey, count(*), min(n), max(n) FROM orders, generate_series(1, o_shippriority + o_orderkey % 5) WITH ORDINALITY t(i, n) WHERE o_orderkey < 200 GROUP BY o_orderkey
;
SELECT c_custkey, range(1, c_nationkey, 7) AS numbers, len(generate_series(c_nationkey)) AS n FROM customer WHERE c_custkey <= 30
