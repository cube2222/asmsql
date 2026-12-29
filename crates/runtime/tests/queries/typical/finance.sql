-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.code, a.name, coalesce(sum(j.debit), 0) AS debit, coalesce(sum(j.credit), 0) AS credit, coalesce(sum(j.debit), 0) - coalesce(sum(j.credit), 0) AS balance FROM accounts a LEFT JOIN journal j ON j.account = a.code GROUP BY a.code, a.name ORDER BY a.code
-- code | name | debit | credit | balance
-- 1000 | Assets | 0.00 | 0.00 | 0.00
-- 1100 | Cash | 12600.49 | 2400.00 | 10200.49
-- 1200 | Receivables | 2500.50 | 2500.50 | 0.00
-- 2000 | Liabilities | 0.00 | 0.00 | 0.00
-- 2100 | Payables | 0.00 | 3000.00 | -3000.00
-- 3000 | Equity | 0.00 | 10000.00 | -10000.00
-- 4000 | Sales | 0.00 | 99.90 | -99.90
-- 4100 | Online sales | 0.00 | 2500.50 | -2500.50
-- 5000 | Rent | 2400.00 | 0.00 | 2400.00
-- 5100 | Wages | 3000.00 | 0.00 | 3000.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT entry, sum(debit) AS debit, sum(credit) AS credit, sum(coalesce(debit, 0) - coalesce(credit, 0)) AS off_by FROM journal GROUP BY entry HAVING sum(coalesce(debit, 0)) <> sum(coalesce(credit, 0))
-- entry | debit | credit | off_by
-- 7 | 99.99 | 99.90 | 0.09
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT booked, memo, debit, credit, sum(coalesce(debit, 0) - coalesce(credit, 0)) OVER (ORDER BY booked, id) AS balance FROM journal WHERE account = 1100 ORDER BY booked, id
-- booked | memo | debit | credit | balance
-- 2024-01-01 | opening | 10000.00 | NULL | 10000.00
-- 2024-01-15 | rent january | NULL | 1200.00 | 8800.00
-- 2024-02-10 | invoice 17 paid | 2500.50 | NULL | 11300.50
-- 2024-02-15 | rent february | NULL | 1200.00 | 10100.50
-- 2024-03-05 | cash sale | 99.99 | NULL | 10200.49
;
-- As in PostgreSQL and DataFusion
WITH RECURSIVE tree AS (
  SELECT code AS root, code FROM accounts UNION ALL SELECT t.root, a.code FROM tree t JOIN accounts a ON a.parent = t.code
)
SELECT a.code, lpad('', CASE WHEN a.parent IS NULL THEN 0 ELSE 2 END) || a.name AS name, sum(coalesce(j.debit, 0) - coalesce(j.credit, 0)) AS total FROM accounts a JOIN tree t ON t.root = a.code LEFT JOIN journal j ON j.account = t.code GROUP BY a.code, a.name, a.parent ORDER BY a.code
-- code | name | total
-- 1000 | Assets | 10200.49
-- 1100 |   Cash | 10200.49
-- 1200 |   Receivables | 0.00
-- 2000 | Liabilities | -3000.00
-- 2100 |   Payables | -3000.00
-- 3000 | Equity | -10000.00
-- 4000 | Sales | -2600.40
-- 4100 |   Online sales | -2500.50
-- 5000 | Rent | 2400.00
-- 5100 | Wages | 3000.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT kind, sum(CASE WHEN kind IN ('asset', 'expense') THEN coalesce(debit, 0) - coalesce(credit, 0) ELSE coalesce(credit, 0) - coalesce(debit, 0) END) AS amount FROM journal JOIN accounts ON accounts.code = journal.account GROUP BY kind ORDER BY kind
-- kind | amount
-- asset | 10200.49
-- equity | 10000.00
-- expense | 5400.00
-- income | 2600.40
-- liability | 3000.00
;
-- As in PostgreSQL
SELECT to_char(date_trunc('month', booked), 'YYYY-MM') AS month, sum(credit) FILTER (WHERE kind = 'income') AS income, sum(debit) FILTER (WHERE kind = 'expense') AS expenses, coalesce(sum(credit) FILTER (WHERE kind = 'income'), 0) - coalesce(sum(debit) FILTER (WHERE kind = 'expense'), 0) AS profit FROM journal j JOIN accounts a ON a.code = j.account GROUP BY 1 ORDER BY 1
-- month | income | expenses | profit
-- 2024-01 | 2500.50 | 1200.00 | 1300.50
-- 2024-02 | NULL | 4200.00 | -4200.00
-- 2024-03 | 99.90 | NULL | 99.90
;
-- As in PostgreSQL and DuckDB
SELECT coalesce(kind, 'total') AS kind, sum(debit) AS debit, sum(credit) AS credit FROM journal j JOIN accounts a ON a.code = j.account GROUP BY ROLLUP (kind) ORDER BY grouping(kind), kind
-- kind | debit | credit
-- asset | 15100.99 | 4900.50
-- equity | NULL | 10000.00
-- expense | 5400.00 | NULL
-- income | NULL | 2600.40
-- liability | NULL | 3000.00
-- total | 20500.99 | 20500.90
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT symbol, day, close, close - lag(close) OVER w AS change, round((close / lag(close) OVER w - 1) * 100, 2) AS pct FROM prices WINDOW w AS (PARTITION BY symbol ORDER BY day) ORDER BY symbol, day
-- symbol | day | close | change | pct
-- ACME | 2024-01-02 | 104.00 | NULL | NULL
-- ACME | 2024-01-03 | 101.00 | -3.00 | -2.88
-- ACME | 2024-01-04 | 109.50 | 8.50 | 8.42
-- ACME | 2024-01-05 | 103.00 | -6.50 | -5.94
-- ACME | 2024-01-08 | 107.25 | 4.25 | 4.13
-- ACME | 2024-01-09 | 107.25 | 0.00 | 0.0
-- BOLT | 2024-01-02 | 20.50 | NULL | NULL
-- BOLT | 2024-01-03 | 18.25 | -2.25 | -10.98
-- BOLT | 2024-01-05 | 19.00 | 0.75 | 4.11
-- BOLT | 2024-01-08 | 21.75 | 2.75 | 14.47
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT symbol, day, close, round(avg(close) OVER (PARTITION BY symbol ORDER BY day ROWS 2 PRECEDING), 2) AS sma_3, max(high) OVER (PARTITION BY symbol ORDER BY day ROWS UNBOUNDED PRECEDING) AS highest, close = max(close) OVER (PARTITION BY symbol) AS is_top FROM prices ORDER BY symbol, day
-- symbol | day | close | sma_3 | highest | is_top
-- ACME | 2024-01-02 | 104.00 | 104.0 | 105.00 | false
-- ACME | 2024-01-03 | 101.00 | 102.5 | 105.00 | false
-- ACME | 2024-01-04 | 109.50 | 104.83 | 110.00 | true
-- ACME | 2024-01-05 | 103.00 | 104.5 | 110.00 | false
-- ACME | 2024-01-08 | 107.25 | 106.58 | 110.00 | false
-- ACME | 2024-01-09 | 107.25 | 105.83 | 110.00 | false
-- BOLT | 2024-01-02 | 20.50 | 20.5 | 21.00 | false
-- BOLT | 2024-01-03 | 18.25 | 19.38 | 21.00 | false
-- BOLT | 2024-01-05 | 19.00 | 19.25 | 21.00 | false
-- BOLT | 2024-01-08 | 21.75 | 19.67 | 22.00 | true
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT symbol, date_trunc('week', day)::date AS week, first_value(open) OVER w AS open, max(high) OVER w AS high, min(low) OVER w AS low, last_value(close) OVER w AS close, sum(volume) OVER w AS volume FROM prices WINDOW w AS (PARTITION BY symbol, date_trunc('week', day) ORDER BY day ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) ORDER BY symbol, day
-- symbol | week | open | high | low | close | volume
-- ACME | 2024-01-01 | 100.00 | 110.00 | 99.00 | 103.00 | 8000
-- ACME | 2024-01-01 | 100.00 | 110.00 | 99.00 | 103.00 | 8000
-- ACME | 2024-01-01 | 100.00 | 110.00 | 99.00 | 103.00 | 8000
-- ACME | 2024-01-01 | 100.00 | 110.00 | 99.00 | 103.00 | 8000
-- ACME | 2024-01-08 | 103.50 | 108.00 | 103.00 | 107.25 | 2000
-- ACME | 2024-01-08 | 103.50 | 108.00 | 103.00 | 107.25 | 2000
-- BOLT | 2024-01-01 | 20.00 | 21.00 | 18.00 | 19.00 | 18000
-- BOLT | 2024-01-01 | 20.00 | 21.00 | 18.00 | 19.00 | 18000
-- BOLT | 2024-01-01 | 20.00 | 21.00 | 18.00 | 19.00 | 18000
-- BOLT | 2024-01-08 | 19.00 | 22.00 | 19.00 | 21.75 | 7000
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT symbol, date_trunc('week', day)::date AS week, (array_agg(open ORDER BY day))[1] AS open, max(high) AS high, min(low) AS low, (array_agg(close ORDER BY day DESC))[1] AS close, sum(volume) AS volume FROM prices GROUP BY 1, 2 ORDER BY 1, 2
-- symbol | week | open | high | low | close | volume
-- ACME | 2024-01-01 | 100.00 | 110.00 | 99.00 | 103.00 | 8000
-- ACME | 2024-01-08 | 103.50 | 108.00 | 103.00 | 107.25 | 2000
-- BOLT | 2024-01-01 | 20.00 | 21.00 | 18.00 | 19.00 | 18000
-- BOLT | 2024-01-08 | 19.00 | 22.00 | 19.00 | 21.75 | 7000
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT symbol, sum(close * volume) / sum(volume) AS vwap FROM prices GROUP BY symbol ORDER BY symbol
-- symbol | vwap
-- ACME | 105.6
-- BOLT | 19.8
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH peaks AS (SELECT symbol, day, close, max(close) OVER (PARTITION BY symbol ORDER BY day) AS peak FROM prices)
SELECT symbol, round(min(close / peak - 1) * 100, 2) AS max_drawdown FROM peaks GROUP BY symbol ORDER BY symbol
-- symbol | max_drawdown
-- ACME | -5.94
-- BOLT | -10.98
;
-- As in DuckDB
WITH returns AS (SELECT symbol, ln(close / lag(close) OVER (PARTITION BY symbol ORDER BY day)) AS r FROM prices)
SELECT symbol, round((stddev_samp(r) * sqrt(252))::numeric, 4) AS volatility FROM returns GROUP BY symbol ORDER BY symbol
-- symbol | volatility
-- ACME | 0.890
-- BOLT | 2.016
;
-- As in PostgreSQL and DuckDB
SELECT t.id, t.symbol, t.at_day, t.price, p.close, p.day AS price_day FROM trades t LEFT JOIN LATERAL (SELECT close, day FROM prices p WHERE p.symbol = t.symbol AND p.day <= t.at_day ORDER BY p.day DESC LIMIT 1) p ON true ORDER BY t.id
-- id | symbol | at_day | price | close | price_day
-- 1 | ACME | 2024-01-02 | 100.00 | 104.00 | 2024-01-02
-- 2 | ACME | 2024-01-04 | 108.00 | 109.50 | 2024-01-04
-- 3 | BOLT | 2024-01-03 | 19.00 | 18.25 | 2024-01-03
-- 4 | ACME | 2024-01-05 | 105.00 | 103.00 | 2024-01-05
-- 5 | BOLT | 2024-01-06 | 18.90 | 19.00 | 2024-01-05
-- 6 | ACME | 2024-01-09 | 107.00 | 107.25 | 2024-01-09
;
-- As in PostgreSQL and DuckDB
SELECT symbol, sum(CASE side WHEN 'buy' THEN quantity ELSE -quantity END) AS position, sum(CASE side WHEN 'buy' THEN -quantity * price ELSE quantity * price END) AS cash, sum(quantity * price) FILTER (WHERE side = 'buy') / sum(quantity) FILTER (WHERE side = 'buy') AS average_cost FROM trades GROUP BY symbol ORDER BY symbol
-- symbol | position | cash | average_cost
-- ACME | 0 | 49.00 | 102.66666666666667
-- BOLT | 60 | -1144.00 | 19.0
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH lots AS (
  SELECT id, symbol, at_day, price, quantity, sum(quantity) OVER (PARTITION BY symbol ORDER BY at_day, id) AS until, sum(quantity) OVER (PARTITION BY symbol ORDER BY at_day, id) - quantity AS since FROM trades WHERE side = 'buy'
), sold AS (
  SELECT id, symbol, at_day, price, quantity, sum(quantity) OVER (PARTITION BY symbol ORDER BY at_day, id) AS until, sum(quantity) OVER (PARTITION BY symbol ORDER BY at_day, id) - quantity AS since FROM trades WHERE side = 'sell'
)
SELECT s.id AS sale, l.id AS lot, least(s.until, l.until) - greatest(s.since, l.since) AS quantity, (least(s.until, l.until) - greatest(s.since, l.since)) * (s.price - l.price) AS gain
FROM sold s JOIN lots l ON l.symbol = s.symbol AND l.since < s.until AND l.until > s.since ORDER BY s.id, l.id
-- sale | lot | quantity | gain
-- 4 | 1 | 8 | 40.00
-- 5 | 3 | 40 | -4.00
-- 6 | 1 | 2 | 14.00
-- 6 | 2 | 5 | -5.00
;
-- As in PostgreSQL and DuckDB
SELECT i.id, i.total, i.currency, r.rate, round((i.total * r.rate)::numeric, 2) AS usd FROM (SELECT * FROM invoices WHERE currency <> 'USD') i JOIN rates r ON r.currency = i.currency AND r.day = (SELECT max(day) FROM rates WHERE currency = i.currency AND day <= i.issued) ORDER BY i.id
-- id | total | currency | rate | usd
-- 3 | 80.00 | EUR | 1.1 | 88.00
-- 4 | 95.50 | EUR | 1.08 | 103.14
-- 5 | 1000.00 | EUR | 1.08 | 1080.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT n AS month, round((1000 * power(1 + 0.05 / 12, n))::numeric, 2) AS balance FROM generate_series(0, 12, 3) AS s(n) ORDER BY n
-- month | balance
-- 0 | 1000.00
-- 3 | 1012.55
-- 6 | 1025.26
-- 9 | 1038.13
-- 12 | 1051.16
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH RECURSIVE loan AS (
  SELECT 1 AS n, 1000.0::float8 AS balance, 1000 * 0.01 / (1 - power(1.01, -4)) AS payment
  UNION ALL SELECT n + 1, balance * 1.01 - payment, payment FROM loan WHERE n < 4
)
SELECT n, round(balance::numeric, 2) AS balance, round((balance * 0.01)::numeric, 2) AS interest, round((payment - balance * 0.01)::numeric, 2) AS principal FROM loan ORDER BY n
-- n | balance | interest | principal
-- 1 | 1000.00 | 10.00 | 246.28
-- 2 | 753.72 | 7.54 | 248.74
-- 3 | 504.98 | 5.05 | 251.23
-- 4 | 253.74 | 2.54 | 253.74
