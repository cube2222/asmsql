-- Functions of dates, and intervals

SELECT date_diff('month', o_orderdate, DATE '1998-08-02') AS months, count(*), sum(o_totalprice) FROM orders GROUP BY months ORDER BY months
;
SELECT strftime(o_orderdate, '%Y-%m') AS month, count(*), avg(o_totalprice)::DECIMAL(18, 4) FROM orders GROUP BY month ORDER BY month
;
SELECT dayname(l_shipdate) AS day, monthname(l_shipdate) AS month, count(*), sum(l_quantity) FROM lineitem GROUP BY day, month
;
SELECT l_shipmode, avg(date_diff('day', l_shipdate, l_receiptdate)), max(date_sub('week', l_commitdate, l_receiptdate)), min(date_diff('quarter', l_receiptdate, l_commitdate)) FROM lineitem GROUP BY l_shipmode
;
-- DuckDB: date_diff('week', o_orderdate, l_shipdate) → (date_trunc('week', l_shipdate)::DATE - date_trunc('week', o_orderdate)::DATE) // 7
SELECT date_diff('week', o_orderdate, l_shipdate) AS weeks, count(*) FROM orders JOIN lineitem ON l_orderkey = o_orderkey WHERE o_orderpriority = '1-URGENT' GROUP BY weeks
;
SELECT count(*), min(l_shipdate), max(l_shipdate) FROM lineitem WHERE date_diff('day', l_shipdate, DATE '1998-12-01') < 30 AND l_shipdate + INTERVAL '3 days' >= l_receiptdate
;
SELECT o_orderkey, o_orderdate, last_day(o_orderdate), last_day(o_orderdate) - o_orderdate AS left_over, o_orderdate + o_shippriority * INTERVAL '1 month' = o_orderdate FROM orders WHERE o_orderkey % 5000 = 0
;
SELECT count(*) FROM orders WHERE o_orderdate = last_day(o_orderdate) AND dayname(o_orderdate) IN ('Saturday', 'Sunday')
;
SELECT extract(year FROM age(DATE '2000-01-31', o_orderdate)) AS years, extract(month FROM age(DATE '2000-01-31', o_orderdate)) AS months, count(*), max(extract(day FROM age(DATE '2000-01-31', o_orderdate))) FROM orders GROUP BY years, months
;
SELECT time_bucket(INTERVAL '10 days', o_orderdate) AS start, count(*), sum(o_totalprice) FROM orders WHERE o_orderdate >= DATE '1998-01-01' GROUP BY start ORDER BY start
;
SELECT o_custkey, max(gap), min(gap) FROM (SELECT o_custkey, o_orderdate::TIMESTAMP - lag(o_orderdate::TIMESTAMP) OVER (PARTITION BY o_custkey ORDER BY o_orderdate, o_orderkey) AS gap FROM orders) GROUP BY o_custkey HAVING max(gap) > INTERVAL '5 years'
;
SELECT strftime(l_shipdate, '%d.%m.%Y') || ' to ' || strftime(l_receiptdate, '%-d %b %y') AS shipped, l_receiptdate::TIMESTAMP - l_shipdate AS took FROM lineitem WHERE l_orderkey < 200
;
-- DuckDB: date_trunc('century', o_orderdate) → TIMESTAMP '1901-01-01'
SELECT date_trunc('century', o_orderdate) AS century, date_trunc('decade', o_orderdate) AS decade, extract(isoyear FROM o_orderdate) AS year, count(*) FROM orders GROUP BY century, decade, year
;
SELECT make_date(extract(year FROM o_orderdate) + 1, extract(month FROM o_orderdate), 1) AS later, count(*) FROM orders WHERE date_trunc('month', o_orderdate) = '1995-02-01' OR date_trunc('week', o_orderdate) = '1996-12-30' GROUP BY later
;
SELECT o_orderpriority, (o_orderdate + INTERVAL '1 month' * extract(day FROM o_orderdate))::DATE AS later, epoch(o_orderdate) FROM orders WHERE o_orderkey < 1000
;
SELECT count(*) FROM lineitem WHERE l_receiptdate::TIMESTAMP - l_shipdate::TIMESTAMP > INTERVAL '29 days' AND l_shipdate - INTERVAL '1 month' < l_commitdate
;
SELECT c_mktsegment, count(*) FILTER (WHERE date_sub('month', o_orderdate, DATE '1998-08-02') < 6), max(date_sub('year', o_orderdate, DATE '1998-08-02')) FROM customer JOIN orders ON o_custkey = c_custkey GROUP BY c_mktsegment
;
SELECT DISTINCT dayname(o_orderdate) AS day, monthname(o_orderdate) AS month FROM orders WHERE o_orderdate < '1992-03-01' ORDER BY day, month
;
SELECT dayname(o_orderdate) AS day, monthname(o_orderdate) AS month, grouping(dayname(o_orderdate)), count(*), max(o_totalprice) FROM orders WHERE o_orderdate < '1992-06-01' GROUP BY ROLLUP (day, month) HAVING count(*) > 100 ORDER BY day, month
;
SELECT upper(dayname(l_shipdate)) || '!' AS day, count(*) FROM lineitem GROUP BY dayname(l_shipdate) HAVING dayname(l_shipdate) <> 'Sunday' ORDER BY dayname(l_shipdate) DESC
;
SELECT o_orderdate, dayname(o_orderdate), monthname(o_orderdate) FROM orders WHERE dayname(o_orderdate) = 'Friday' AND monthname(o_orderdate) LIKE 'J%' AND o_orderkey < 20000
