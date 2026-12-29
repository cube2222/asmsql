-- As in PostgreSQL, DuckDB and DataFusion
SELECT i.id, i.customer, i.total, coalesce(sum(p.amount), 0) AS paid, i.total - coalesce(sum(p.amount), 0) AS open FROM invoices i LEFT JOIN payments p ON p.invoice_id = i.id GROUP BY i.id, i.customer, i.total ORDER BY i.id
-- id | customer | total | paid | open
-- 1 | Acme Ltd | 120.00 | 120.00 | 0.00
-- 2 | Acme Ltd | 120.00 | 120.00 | 0.00
-- 3 | Bolt SA | 80.00 | 80.00 | 0.00
-- 4 | Bolt SA | 95.50 | 50.00 | 45.50
-- 5 | Cog GmbH | 1000.00 | 900.00 | 100.00
-- 6 | Dynamo | 49.99 | 0.00 | 49.99
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT customer, sum(open) FILTER (WHERE late <= 0) AS not_due, sum(open) FILTER (WHERE late BETWEEN 1 AND 30) AS d30, sum(open) FILTER (WHERE late BETWEEN 31 AND 60) AS d60, sum(open) FILTER (WHERE late > 60) AS older FROM (
  SELECT i.customer, DATE '2024-04-15' - i.due AS late, i.total - coalesce((SELECT sum(amount) FROM payments WHERE invoice_id = i.id), 0) AS open FROM invoices i) t WHERE open > 0 GROUP BY customer ORDER BY customer
-- customer | not_due | d30 | d60 | older
-- Bolt SA | NULL | 45.50 | NULL | NULL
-- Cog GmbH | NULL | 100.00 | NULL | NULL
-- Dynamo | NULL | 49.99 | NULL | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT i.id, i.due, max(p.paid) AS last_payment, max(p.paid) - i.due AS days_late, CASE WHEN max(p.paid) IS NULL THEN 'open' WHEN sum(p.amount) < i.total THEN 'partial' WHEN max(p.paid) > i.due THEN 'late' ELSE 'on time' END AS state FROM invoices i LEFT JOIN payments p ON p.invoice_id = i.id GROUP BY i.id, i.due, i.total ORDER BY i.id
-- id | due | last_payment | days_late | state
-- 1 | 2024-01-31 | 2024-01-30 | -1 | on time
-- 2 | 2024-03-02 | 2024-03-20 | 18 | late
-- 3 | 2024-02-14 | 2024-02-10 | -4 | on time
-- 4 | 2024-03-16 | 2024-04-01 | 16 | partial
-- 5 | 2024-03-21 | 2024-03-02 | -19 | partial
-- 6 | 2024-03-31 | NULL | NULL | open
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT customer, avg(paid - issued) AS days_to_pay FROM invoices i JOIN (SELECT invoice_id, max(paid) AS paid FROM payments GROUP BY invoice_id) p ON p.invoice_id = i.id GROUP BY customer ORDER BY days_to_pay DESC, customer
-- customer | days_to_pay
-- Acme Ltd | 38.5
-- Bolt SA | 36.0
-- Cog GmbH | 11.0
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH monthly AS (SELECT customer, sum(calls) AS calls FROM usage_log WHERE day >= '2024-03-01' AND day < '2024-04-01' GROUP BY customer),
ranges AS (SELECT coalesce(lag(up_to) OVER (ORDER BY up_to NULLS LAST), 0) AS above, up_to, price FROM tiers)
SELECT customer, calls, sum(greatest(least(calls, coalesce(up_to, calls)) - above, 0) * price) AS charge FROM monthly CROSS JOIN ranges GROUP BY customer, calls ORDER BY customer
-- customer | calls | charge
-- Acme Ltd | 2600 | 16.0
-- Bolt SA | 15010 | 115.05
-- Dynamo | 0 | 0.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT customer, sum(calls) AS calls, max(storage_gb) AS peak, avg(storage_gb) AS average, sum(calls) = 0 AS is_idle FROM usage_log GROUP BY customer ORDER BY customer
-- customer | calls | peak | average | is_idle
-- Acme Ltd | 2600 | 2.0 | 1.6666666666666667 | false
-- Bolt SA | 15010 | 0.2 | 0.15000000000000002 | false
-- Dynamo | 0 | 0.0 | 0.0 | true
;
-- As in PostgreSQL
SELECT to_char(issued, 'YYYY-MM') AS month, currency, count(*) AS invoices, sum(total) AS total FROM invoices GROUP BY 1, 2 ORDER BY 1, 2
-- month | currency | invoices | total
-- 2024-01 | EUR | 1 | 80.00
-- 2024-01 | USD | 1 | 120.00
-- 2024-02 | EUR | 2 | 1095.50
-- 2024-02 | USD | 1 | 120.00
-- 2024-03 | USD | 1 | 49.99
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT customer, day, calls, sum(calls) OVER (PARTITION BY customer, date_trunc('month', day) ORDER BY day) AS so_far, sum(calls) OVER (PARTITION BY customer, date_trunc('month', day) ORDER BY day) > 1000 AS over_free FROM usage_log ORDER BY customer, day
-- customer | day | calls | so_far | over_free
-- Acme Ltd | 2024-03-01 | 900 | 900 | false
-- Acme Ltd | 2024-03-02 | 1200 | 2100 | true
-- Acme Ltd | 2024-03-15 | 500 | 2600 | true
-- Bolt SA | 2024-03-01 | 10 | 10 | false
-- Bolt SA | 2024-03-31 | 15000 | 15010 | true
-- Dynamo | 2024-03-10 | 0 | 0 | false
;
-- As in PostgreSQL
SELECT 'INV-' || to_char(issued, 'YYYYMM') || '-' || lpad(id::text, 4, '0') AS number, customer, to_char(total, 'FM999,999,990.00') || ' ' || currency AS amount, to_char(due, 'Mon DD, YYYY') AS due FROM invoices ORDER BY id
-- number | customer | amount | due
-- INV-202401-0001 | Acme Ltd | 120.00 USD | Jan 31, 2024
-- INV-202402-0002 | Acme Ltd | 120.00 USD | Mar 02, 2024
-- INV-202401-0003 | Bolt SA | 80.00 EUR | Feb 14, 2024
-- INV-202402-0004 | Bolt SA | 95.50 EUR | Mar 16, 2024
-- INV-202402-0005 | Cog GmbH | 1,000.00 EUR | Mar 21, 2024
-- INV-202403-0006 | Dynamo | 49.99 USD | Mar 31, 2024
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT user_id, started, ended, (coalesce(ended, DATE '2024-04-01') - greatest(started, DATE '2024-03-01')) AS days, round(mrr * (coalesce(ended, DATE '2024-04-01') - greatest(started, DATE '2024-03-01')) / 31, 2) AS prorated FROM subscriptions WHERE started < DATE '2024-04-01' AND (ended IS NULL OR ended > DATE '2024-03-01') ORDER BY user_id, started
-- user_id | started | ended | days | prorated
-- 1 | 2024-03-01 | NULL | 31 | 20.0
-- 2 | 2024-02-05 | 2024-04-01 | 31 | 15.0
-- 3 | 2024-02-01 | NULL | 31 | 30.0
;
-- As in PostgreSQL
WITH m AS (SELECT generate_series(DATE '2024-01-01', DATE '2024-04-01', INTERVAL '1 month')::date AS month),
state AS (SELECT m.month, s.user_id, sum(s.mrr) AS mrr FROM m JOIN subscriptions s ON s.started <= m.month AND (s.ended IS NULL OR s.ended > m.month) GROUP BY 1, 2)
SELECT coalesce(c.month, (p.month + INTERVAL '1 month')::date) AS month, sum(CASE WHEN p.user_id IS NULL THEN c.mrr ELSE 0 END) AS new, sum(CASE WHEN c.mrr > p.mrr THEN c.mrr - p.mrr ELSE 0 END) AS expansion, sum(CASE WHEN c.user_id IS NULL THEN -p.mrr ELSE 0 END) AS churn
FROM state c FULL JOIN state p ON p.user_id = c.user_id AND p.month = c.month - INTERVAL '1 month' GROUP BY 1 ORDER BY 1
-- month | new | expansion | churn
-- 2024-01-01 | 10.00 | 0.00 | 0.00
-- 2024-02-01 | 40.00 | 0.00 | 0.00
-- 2024-03-01 | 0.00 | 15.00 | 0.00
-- 2024-04-01 | 0.00 | 0.00 | -15.00
-- 2024-05-01 | 0.00 | 0.00 | -50.00
;
-- As in PostgreSQL and DuckDB
SELECT customer, total, sum(total) OVER (PARTITION BY currency ORDER BY total DESC, id) / sum(total) OVER (PARTITION BY currency) AS cumulative, currency FROM invoices ORDER BY currency, total DESC, id
-- customer | total | cumulative | currency
-- Cog GmbH | 1000.00 | 0.8507018290089323 | EUR
-- Bolt SA | 95.50 | 0.9319438536792854 | EUR
-- Bolt SA | 80.00 | 1.0 | EUR
-- Acme Ltd | 120.00 | 0.41380737266802303 | USD
-- Acme Ltd | 120.00 | 0.8276147453360461 | USD
-- Dynamo | 49.99 | 1.0 | USD
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT i.customer, count(DISTINCT date_trunc('month', i.issued)) AS months, min(i.issued) AS first, max(i.issued) AS last, sum(i.total) / count(DISTINCT date_trunc('month', i.issued)) AS per_month FROM invoices i GROUP BY i.customer HAVING count(*) >= 2 ORDER BY i.customer
-- customer | months | first | last | per_month
-- Acme Ltd | 2 | 2024-01-01 | 2024-02-01 | 120.0
-- Bolt SA | 2 | 2024-01-15 | 2024-02-15 | 87.75
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT p.id, p.amount, i.total FROM payments p JOIN invoices i ON i.id = p.invoice_id WHERE p.amount < 0 OR p.amount > i.total ORDER BY p.id
-- id | amount | total
-- 7 | -100.00 | 1000.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT customer, total, round(total * 0.23, 2) AS vat, round(total * 1.23, 2) AS gross, total + round(total * 0.23, 2) = round(total * 1.23, 2) AS adds_up FROM invoices ORDER BY id
-- customer | total | vat | gross | adds_up
-- Acme Ltd | 120.00 | 27.60 | 147.60 | true
-- Acme Ltd | 120.00 | 27.60 | 147.60 | true
-- Bolt SA | 80.00 | 18.40 | 98.40 | true
-- Bolt SA | 95.50 | 21.97 | 117.47 | true
-- Cog GmbH | 1000.00 | 230.00 | 1230.00 | true
-- Dynamo | 49.99 | 11.50 | 61.49 | true
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT DISTINCT customer FROM invoices i WHERE NOT EXISTS (SELECT 1 FROM usage_log u WHERE u.customer = i.customer) ORDER BY customer
-- customer
-- Cog GmbH
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT coalesce(i.customer, u.customer) AS customer, count(DISTINCT i.id) AS invoices, count(DISTINCT u.day) AS active_days FROM invoices i FULL OUTER JOIN usage_log u ON u.customer = i.customer GROUP BY 1 ORDER BY 1
-- customer | invoices | active_days
-- Acme Ltd | 2 | 3
-- Bolt SA | 2 | 2
-- Cog GmbH | 1 | 0
-- Dynamo | 1 | 1
