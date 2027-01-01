-- Several groupings by the same key that are joined, as for a dashboard. The result of one may filter the others, which is only sometimes worth it.

WITH o AS (SELECT date_trunc('month', o_orderdate) AS m, count(*) AS orders, sum(o_totalprice) AS total FROM orders GROUP BY m),
    l AS (SELECT date_trunc('month', l_shipdate) AS m, sum(l_quantity) AS shipped FROM lineitem GROUP BY m),
    r AS (SELECT date_trunc('month', l_receiptdate) AS m, count(*) AS returned FROM lineitem WHERE l_returnflag = 'R' GROUP BY m)
SELECT o.m, orders, total, shipped, returned FROM o LEFT JOIN l ON o.m = l.m LEFT JOIN r ON o.m = r.m ORDER BY o.m
;
WITH o AS (SELECT date_trunc('week', o_orderdate) AS w, count(*) AS orders FROM orders WHERE o_orderdate >= DATE '1998-06-01' GROUP BY w),
    l AS (SELECT date_trunc('week', l_shipdate) AS w, sum(l_quantity) AS shipped, max(l_comment) AS comment FROM lineitem WHERE l_shipmode <> 'AIR' GROUP BY w)
SELECT o.w, orders, shipped, comment FROM o JOIN l ON o.w = l.w ORDER BY o.w
;
SELECT coalesce(a.s, b.s) AS segment, a.customers, b.orders, c.total FROM (SELECT c_mktsegment AS s, count(*) AS customers FROM customer GROUP BY s) AS a
FULL JOIN (SELECT c_mktsegment AS s, count(*) AS orders FROM orders JOIN customer ON c_custkey = o_custkey GROUP BY s) AS b ON a.s = b.s
LEFT JOIN (SELECT c_mktsegment AS s, sum(c_acctbal) AS total FROM customer WHERE c_acctbal > 0 GROUP BY s) AS c ON a.s = c.s ORDER BY 1
;
SELECT a.k, a.n, b.q, c.d FROM (SELECT l_shipmode AS k, count(*) AS n FROM lineitem WHERE l_shipmode < 'M' GROUP BY k) AS a LEFT JOIN (SELECT l_shipmode AS k, sum(l_quantity) AS q FROM lineitem GROUP BY k) AS b ON a.k = b.k
LEFT JOIN (SELECT l_shipmode AS k, avg(l_discount) AS d FROM lineitem WHERE l_quantity > 10 GROUP BY k) AS c ON a.k = c.k ORDER BY a.k
;
SELECT a.m, a.n, b.q FROM (SELECT strftime(l_shipdate, '%Y-%m') AS m, count(*) AS n FROM lineitem WHERE l_returnflag = 'N' GROUP BY m) AS a LEFT JOIN (SELECT strftime(l_shipdate, '%Y-%m') AS m, sum(l_quantity) AS q FROM lineitem GROUP BY m) AS b ON a.m = b.m ORDER BY a.m
;
SELECT a.k, n, q, s FROM (SELECT l_suppkey AS k, count(*) AS n FROM lineitem WHERE l_suppkey % 50 = 7 GROUP BY k) AS a LEFT JOIN (SELECT l_suppkey AS k, sum(l_quantity) AS q, sum(l_extendedprice * (1 - l_discount)) AS s FROM lineitem GROUP BY k) AS b ON a.k = b.k ORDER BY a.k
;
SELECT a.k, n, p, c FROM (SELECT o_custkey AS k, count(*) AS n FROM orders WHERE o_totalprice > 450000 GROUP BY k) AS a LEFT JOIN (SELECT o_custkey AS k, sum(o_totalprice) AS p, max(o_comment) AS c FROM orders GROUP BY k) AS b ON a.k = b.k ORDER BY a.k
;
SELECT a.y, a.n, b.q, b.y IS NULL FROM (SELECT year(o_orderdate) + 3 AS y, count(*) AS n FROM orders GROUP BY y) AS a LEFT JOIN (SELECT year(l_shipdate) AS y, sum(l_quantity) AS q FROM lineitem GROUP BY y) AS b ON a.y = b.y ORDER BY a.y
