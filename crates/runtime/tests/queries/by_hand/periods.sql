-- Joins with two inequalities, such as periods that overlap. A part is on its way from `l_shipdate` to `l_receiptdate`.
-- Parts of the same supplier that were on their way to the same warehouse at the same time.
SELECT count(*), sum(a.l_quantity), max(b.l_receiptdate) FROM lineitem AS a JOIN lineitem AS b ON a.l_suppkey = b.l_suppkey AND a.l_partkey = b.l_partkey AND a.l_shipdate <= b.l_receiptdate AND b.l_shipdate <= a.l_receiptdate AND a.l_orderkey < b.l_orderkey
;
-- Without a key: which parts were on their way during some busy days.
WITH days AS (SELECT l_shipdate AS day, min(l_receiptdate) AS until FROM lineitem GROUP BY l_shipdate HAVING count(*) > 2650)
SELECT day, count(*), sum(l_extendedprice) FROM days JOIN lineitem ON l_shipdate <= until AND l_receiptdate > day GROUP BY day
;
WITH days AS (SELECT l_shipdate AS day, min(l_receiptdate) AS until FROM lineitem GROUP BY l_shipdate HAVING count(*) > 2650)
SELECT count(*), sum(l_quantity) FROM lineitem WHERE EXISTS (SELECT * FROM days WHERE l_shipdate <= until AND l_receiptdate > day)
;
WITH days AS (SELECT l_shipdate AS day, min(l_receiptdate) AS until FROM lineitem GROUP BY l_shipdate HAVING count(*) > 2650)
SELECT day FROM days WHERE NOT EXISTS (SELECT * FROM lineitem WHERE l_shipdate <= until AND l_receiptdate > day AND l_quantity = 50 AND l_discount = 0.1 AND l_shipmode = 'AIR' AND l_tax = 0)
;
-- What a customer's last order was at some time. The last period of each customer has no end.
WITH last_orders AS (SELECT o_custkey, o_orderkey, o_totalprice, o_orderdate AS valid_from, lead(o_orderdate) OVER (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey) AS valid_to FROM orders)
SELECT c_custkey, day, o_orderkey, o_totalprice FROM customer CROSS JOIN (VALUES (DATE '1994-01-01'), (DATE '1998-08-02')) AS days (day) JOIN last_orders ON o_custkey = c_custkey AND valid_from <= day AND (valid_to IS NULL OR day < valid_to) WHERE c_custkey < 20000
;
WITH last_orders AS (SELECT o_custkey, o_orderkey, o_totalprice, o_orderdate AS valid_from, lead(o_orderdate) OVER (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey) AS valid_to FROM orders)
SELECT c_custkey, o_orderkey, o_totalprice FROM customer LEFT JOIN last_orders ON o_custkey = c_custkey AND DATE '1995-06-01' + CAST(c_custkey % 300 AS INTEGER) BETWEEN valid_from AND coalesce(valid_to - 1, DATE '9999-12-31') WHERE c_nationkey = 3
;
-- Customers with a larger balance, but cheaper orders.
WITH totals AS (SELECT c_custkey, c_acctbal, sum(o_totalprice) AS total FROM customer JOIN orders ON o_custkey = c_custkey WHERE c_mktsegment = 'BUILDING' AND c_nationkey < 5 GROUP BY c_custkey, c_acctbal)
SELECT a.c_custkey, count(*), max(b.total) FROM totals AS a JOIN totals AS b ON a.c_acctbal > b.c_acctbal AND a.total < b.total GROUP BY a.c_custkey ORDER BY 2 DESC, 1 LIMIT 50
