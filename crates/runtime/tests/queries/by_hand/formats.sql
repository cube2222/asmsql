-- Reading and writing dates and times in many formats

-- DuckDB: to_char(o_orderdate, 'YYYY-"Q"Q') → strftime(o_orderdate, '%Y-Q') || quarter(o_orderdate)
SELECT to_char(o_orderdate, 'YYYY-"Q"Q') AS quarter, count(*), sum(o_totalprice) FROM orders GROUP BY quarter ORDER BY quarter
;
-- DuckDB: to_char(o_orderdate, 'FMDay, DD FMMonth YYYY') → strftime(o_orderdate, '%A, %d %B %Y')
SELECT o_orderkey, to_char(o_orderdate, 'FMDay, DD FMMonth YYYY') AS day FROM orders WHERE o_orderkey < 1000
;
-- The dates of a log, which then are a key again.
SELECT strptime(line, '%d/%b/%Y:%H:%M:%S %z')::DATE AS day, count(*), min(line), max(line)
FROM (SELECT strftime(o_orderdate, '%d/%b/%Y:') || strftime(TIMESTAMP '2000-01-01' + o_orderkey * INTERVAL '7 seconds', '%H:%M:%S') || ' +0000' AS line FROM orders WHERE o_orderdate >= DATE '1998-06-01')
GROUP BY day
;
-- Several formats in one column, and some rows with none of them.
SELECT o_orderpriority, count(*), count(day), min(day), max(day), count(*) FILTER (WHERE day <> o_orderdate)
FROM (
    SELECT o_orderpriority, o_orderdate, try_strptime(CASE o_orderkey % 4 WHEN 0 THEN strftime(o_orderdate, '%-m/%-d/%Y') WHEN 1 THEN o_orderdate::VARCHAR WHEN 2 THEN strftime(o_orderdate, '%b %-d, %Y') ELSE o_orderstatus END, ['%Y-%m-%d', '%m/%d/%Y', '%b %d, %Y']) AS day
    FROM orders
)
GROUP BY o_orderpriority
;
-- DuckDB: to_date(text, 'YYYYMMDD') → strptime(text, '%Y%m%d')::DATE
SELECT l_shipmode, max(l_receiptdate - to_date(text, 'YYYYMMDD')) AS most, sum(to_date(text, 'YYYYMMDD') - l_commitdate) AS late FROM (SELECT *, strftime(l_shipdate, '%Y%m%d') AS text FROM lineitem) GROUP BY l_shipmode
;
-- Only the first of the two conditions makes sure that the format fits.
SELECT count(*), max(strptime(text, '%Y-%m')) FROM (SELECT CASE WHEN o_orderkey % 3 = 0 THEN 'unknown' ELSE strftime(o_orderdate, '%Y-%m') END AS text FROM orders) WHERE text <> 'unknown' AND strptime(text, '%Y-%m') < TIMESTAMP '1997-01-01'
;
-- The second condition is only needed where the first one is true, and the calculation in it could fail.
SELECT count(*), min(t), max(t) FROM (SELECT strftime(CASE WHEN o_custkey % 7 > 0 THEN o_orderdate + o_custkey * INTERVAL '7 hours' END, '%H:%M') AS t FROM orders) AS o WHERE t IS NOT NULL AND t >= '12:00'
