-- The latest row that isn't later than another one, written in all ways that we know. If several orders are from the same day, any of them can be the latest one, so these only
-- return what's the same for all of them.
SELECT a.o_orderkey, a.o_orderdate, b.o_orderdate AS before FROM orders AS a ASOF JOIN orders AS b ON a.o_custkey = b.o_custkey AND a.o_orderdate > b.o_orderdate WHERE a.o_orderkey < 5000
;
-- Without a match, the row stays.
SELECT a.o_orderkey, b.o_orderdate AS after FROM orders AS a ASOF LEFT JOIN orders AS b ON a.o_custkey = b.o_custkey AND a.o_orderdate < b.o_orderdate WHERE a.o_custkey < 1000
;
SELECT count(*), count(b.o_orderdate), sum(a.o_orderdate - b.o_orderdate) FROM orders AS a ASOF LEFT JOIN orders AS b ON a.o_custkey = b.o_custkey AND a.o_orderdate > b.o_orderdate
;
-- Only some rows can be the match.
SELECT a.o_orderkey, b.o_orderdate FROM orders AS a ASOF JOIN orders AS b ON a.o_custkey = b.o_custkey AND a.o_orderdate >= b.o_orderdate AND b.o_orderpriority = '1-URGENT' AND b.o_orderkey <> a.o_orderkey
WHERE a.o_orderstatus = 'P'
;
-- What the customer had ordered last when something was shipped.
SELECT l_shipmode, count(*), sum(l_shipdate - b.o_orderdate) FROM lineitem JOIN orders AS a ON a.o_orderkey = l_orderkey ASOF JOIN orders AS b ON b.o_custkey = a.o_custkey AND l_shipdate >= b.o_orderdate GROUP BY l_shipmode
;
-- Without any other key, for a few days.
SELECT day, o_orderdate FROM (VALUES (DATE '1992-01-01'), (DATE '1995-06-17'), (DATE '1998-08-02'), (DATE '1999-01-01'), (DATE '1990-01-01'), (NULL)) AS days (day) ASOF LEFT JOIN orders ON day >= o_orderdate
;
-- By a timestamp and a date.
SELECT t, o_orderdate FROM (VALUES (TIMESTAMP '1995-06-17 12:30:00'), (TIMESTAMP '1998-08-01 23:59:59'), (TIMESTAMP '1998-08-02 00:00:00')) AS times (t) ASOF JOIN orders ON t > o_orderdate
;
-- The totals of a day, and the last day with more than that.
WITH days AS (SELECT o_orderdate AS day, count(*) AS n FROM orders WHERE o_orderpriority = '1-URGENT' GROUP BY o_orderdate)
SELECT a.day, a.n, b.day, b.n FROM days AS a ASOF LEFT JOIN days AS b ON a.day > b.day
;
WITH days AS (SELECT o_orderdate AS day, count(*) AS n FROM orders WHERE o_orderpriority = '1-URGENT' GROUP BY o_orderdate)
SELECT a.day, a.n, b.day, b.n FROM days AS a, LATERAL (SELECT * FROM days AS b WHERE b.day < a.day AND b.n > a.n ORDER BY b.day DESC LIMIT 1) AS b
;
-- As subqueries.
SELECT a.o_orderkey, b.o_orderdate FROM orders AS a, LATERAL (SELECT * FROM orders AS b WHERE b.o_custkey = a.o_custkey AND b.o_orderdate < a.o_orderdate ORDER BY b.o_orderdate DESC LIMIT 1) AS b WHERE a.o_orderkey < 5000
;
SELECT a.o_orderkey, b.days FROM orders AS a LEFT JOIN LATERAL (SELECT a.o_orderdate - b.o_orderdate AS days FROM orders AS b WHERE b.o_custkey = a.o_custkey AND b.o_orderdate < a.o_orderdate ORDER BY b.o_orderdate DESC LIMIT 1) AS b ON true WHERE a.o_orderkey < 5000
;
SELECT o_orderkey, (SELECT b.o_orderdate FROM orders AS b WHERE b.o_custkey = a.o_custkey AND b.o_orderdate < a.o_orderdate ORDER BY b.o_orderdate DESC LIMIT 1) AS before FROM orders AS a WHERE a.o_orderkey < 5000
;
SELECT o_orderkey, (SELECT max(o_orderdate) FROM orders AS b WHERE b.o_custkey = a.o_custkey AND b.o_orderdate < a.o_orderdate) AS before, (SELECT a.o_orderdate - min(b.o_orderdate) FROM orders AS b WHERE b.o_custkey = a.o_custkey AND b.o_orderdate > a.o_orderdate) AS after
FROM orders AS a WHERE a.o_orderkey < 5000
;
-- With more than one key in the order.
SELECT a.o_orderkey, b.o_orderkey FROM orders AS a, LATERAL (SELECT * FROM orders AS b WHERE b.o_custkey = a.o_custkey AND b.o_orderdate < a.o_orderdate ORDER BY b.o_orderdate DESC, b.o_orderkey LIMIT 1) AS b WHERE a.o_orderkey < 5000
;
-- Customers whose next order was more than five years later, and those with none.
SELECT c_name, a.o_orderdate, b.o_orderdate FROM customer JOIN orders AS a ON a.o_custkey = c_custkey ASOF JOIN orders AS b ON b.o_custkey = a.o_custkey AND b.o_orderdate > a.o_orderdate WHERE b.o_orderdate - a.o_orderdate > 1826
;
SELECT count(*) FROM orders AS a ASOF ANTI JOIN orders AS b ON b.o_custkey = a.o_custkey AND b.o_orderdate > a.o_orderdate
;
SELECT count(*), sum(a.o_custkey) FROM orders AS a ASOF SEMI JOIN orders AS b ON b.o_custkey = a.o_custkey AND b.o_orderdate > a.o_orderdate AND b.o_totalprice > 300000
;
-- The last order of each customer, and what's the last one before some day, with an order for equal rows.
SELECT c_custkey, (SELECT o_orderkey FROM orders WHERE o_custkey = c_custkey ORDER BY o_orderdate DESC, o_orderkey LIMIT 1) AS last FROM customer WHERE c_nationkey = 7
;
SELECT c_custkey, o.* FROM customer, LATERAL (SELECT o_orderkey, o_orderdate, o_comment FROM orders WHERE o_custkey = c_custkey AND o_orderdate < DATE '1995-01-01' ORDER BY o_totalprice DESC, o_orderkey LIMIT 1) AS o WHERE c_acctbal > 9000
;
-- Dates that are text, and texts of any kind.
WITH days AS (SELECT o_custkey, o_orderkey, CAST(o_orderdate AS VARCHAR) AS day FROM orders)
SELECT a.o_orderkey, a.day, b.day FROM days AS a ASOF LEFT JOIN days AS b ON a.o_custkey = b.o_custkey AND a.day > b.day WHERE a.o_orderkey < 5000
;
SELECT c_custkey, c_address, s_address, s_name FROM customer ASOF JOIN supplier ON c_nationkey = s_nationkey AND c_address >= s_address
;
WITH last_orders AS (SELECT o_custkey, o_orderkey, CAST(o_orderdate AS VARCHAR) AS valid_from, CAST(lead(o_orderdate) OVER (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey) AS VARCHAR) AS valid_to FROM orders)
SELECT count(*), sum(o_orderkey), min(valid_from), max(valid_to) FROM last_orders WHERE valid_from <= '1995-06-17' AND '1995-06-17' < valid_to
;
WITH last_orders AS (SELECT o_custkey, o_orderkey, CAST(o_orderdate AS VARCHAR) AS valid_from, CAST(lead(o_orderdate) OVER (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey) AS VARCHAR) AS valid_to FROM orders)
SELECT count(*), sum(b.o_orderkey) FROM orders AS a JOIN last_orders AS b ON a.o_custkey = b.o_custkey AND CAST(a.o_orderdate AS VARCHAR) >= valid_from AND CAST(a.o_orderdate AS VARCHAR) < valid_to
