-- As in PostgreSQL, DuckDB and DataFusion
SELECT ordered_at::date AS day, sum(amount) AS revenue, sum(sum(amount)) OVER (ORDER BY ordered_at::date) AS total FROM orders WHERE status = 'paid' GROUP BY ordered_at::date ORDER BY day
-- day | revenue | total
-- 2024-01-05 | 25.00 | 25.00
-- 2024-01-20 | 99.90 | 124.90
-- 2024-02-02 | 250.00 | 374.90
-- 2024-02-14 | 12.25 | 387.15
-- 2024-03-15 | 90.20 | 477.35
-- 2024-05-02 | 5.00 | 482.35
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, amount, sum(amount) OVER (ORDER BY ordered_at, id) AS running, sum(amount) OVER () AS everything, round(100 * sum(amount) OVER (ORDER BY ordered_at, id) / sum(amount) OVER (), 2) AS pct FROM orders WHERE amount IS NOT NULL ORDER BY ordered_at, id
-- id | amount | running | everything | pct
-- 101 | 25.00 | 25.00 | 577.85 | 4.33
-- 102 | 99.90 | 124.90 | 577.85 | 21.61
-- 103 | 15.50 | 140.40 | 577.85 | 24.3
-- 104 | 250.00 | 390.40 | 577.85 | 67.56
-- 105 | 12.25 | 402.65 | 577.85 | 69.68
-- 106 | 80.00 | 482.65 | 577.85 | 83.53
-- 107 | 45.10 | 527.75 | 577.85 | 91.33
-- 108 | 45.10 | 572.85 | 577.85 | 99.13
-- 110 | 5.00 | 577.85 | 577.85 | 100.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT date_trunc('month', ordered_at) AS month, sum(amount) AS revenue, lag(sum(amount)) OVER (ORDER BY date_trunc('month', ordered_at)) AS before,
  round((sum(amount) - lag(sum(amount)) OVER (ORDER BY date_trunc('month', ordered_at))) / lag(sum(amount)) OVER (ORDER BY date_trunc('month', ordered_at)) * 100, 2) AS growth
FROM orders GROUP BY 1 ORDER BY 1
-- month | revenue | before | growth
-- 2024-01-01 00:00:00 | 140.40 | NULL | NULL
-- 2024-02-01 00:00:00 | 262.25 | 140.40 | 86.79
-- 2024-03-01 00:00:00 | 170.20 | 262.25 | -35.1
-- 2024-05-01 00:00:00 | 5.00 | 170.20 | -97.06
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT user_id, ordered_at, amount, sum(amount) OVER (PARTITION BY user_id, extract(year FROM ordered_at) ORDER BY ordered_at) AS ytd FROM orders ORDER BY user_id, ordered_at
-- user_id | ordered_at | amount | ytd
-- 1 | 2024-01-05 10:00:00 | 25.00 | 25.00
-- 1 | 2024-01-20 11:30:00 | 99.90 | 124.90
-- 1 | 2024-03-15 09:00:00 | 45.10 | 170.00
-- 2 | 2024-01-31 23:59:00 | 15.50 | 15.50
-- 2 | 2024-02-02 08:00:00 | 250.00 | 265.50
-- 3 | 2024-02-14 12:00:00 | 12.25 | 12.25
-- 3 | 2024-03-01 12:00:00 | 80.00 | 92.25
-- 4 | 2024-03-15 10:00:00 | 45.10 | 45.10
-- 4 | 2024-05-01 00:00:00 | NULL | 45.10
-- 9 | 2024-05-02 18:45:00 | 5.00 | 5.00
;
-- As in PostgreSQL and DuckDB
SELECT id, amount, avg(amount) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS moving, avg(amount) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS centered FROM orders ORDER BY id
-- id | amount | moving | centered
-- 101 | 25.00 | 25.0 | 62.45
-- 102 | 99.90 | 62.45 | 46.8
-- 103 | 15.50 | 46.8 | 121.8
-- 104 | 250.00 | 121.8 | 92.58333333333333
-- 105 | 12.25 | 92.58333333333333 | 114.08333333333333
-- 106 | 80.00 | 114.08333333333333 | 45.78333333333333
-- 107 | 45.10 | 45.78333333333333 | 56.733333333333334
-- 108 | 45.10 | 56.733333333333334 | 45.1
-- 109 | NULL | 45.1 | 25.05
-- 110 | 5.00 | 25.05 | 5.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT ordered_at, amount, sum(amount) OVER (ORDER BY ordered_at RANGE BETWEEN INTERVAL '30 days' PRECEDING AND CURRENT ROW) AS last_30_days FROM orders ORDER BY ordered_at
-- ordered_at | amount | last_30_days
-- 2024-01-05 10:00:00 | 25.00 | 25.00
-- 2024-01-20 11:30:00 | 99.90 | 124.90
-- 2024-01-31 23:59:00 | 15.50 | 140.40
-- 2024-02-02 08:00:00 | 250.00 | 390.40
-- 2024-02-14 12:00:00 | 12.25 | 377.65
-- 2024-03-01 12:00:00 | 80.00 | 357.75
-- 2024-03-15 09:00:00 | 45.10 | 137.35
-- 2024-03-15 10:00:00 | 45.10 | 182.45
-- 2024-05-01 00:00:00 | NULL | NULL
-- 2024-05-02 18:45:00 | 5.00 | 5.00
;
-- As in PostgreSQL and DuckDB
WITH daily AS (SELECT ordered_at::date AS day, sum(amount) AS revenue FROM orders GROUP BY 1)
SELECT day, revenue, avg(revenue) OVER (ORDER BY day ROWS 6 PRECEDING) AS avg_7, CASE WHEN count(*) OVER (ORDER BY day ROWS 2 PRECEDING) = 3 THEN avg(revenue) OVER (ORDER BY day ROWS 2 PRECEDING) END AS avg_3 FROM daily ORDER BY day
-- day | revenue | avg_7 | avg_3
-- 2024-01-05 | 25.00 | 25.0 | NULL
-- 2024-01-20 | 99.90 | 62.45 | NULL
-- 2024-01-31 | 15.50 | 46.8 | 46.8
-- 2024-02-02 | 250.00 | 97.6 | 121.8
-- 2024-02-14 | 12.25 | 80.53 | 92.58333333333333
-- 2024-03-01 | 80.00 | 80.44166666666666 | 114.08333333333333
-- 2024-03-15 | 90.20 | 81.83571428571429 | 60.81666666666667
-- 2024-05-01 | NULL | 91.30833333333334 | 85.1
-- 2024-05-02 | 5.00 | 75.49166666666666 | 47.6
;
-- As in PostgreSQL and DuckDB
SELECT o1.id, o1.amount, (SELECT sum(o2.amount) FROM orders o2 WHERE o2.id <= o1.id) AS running FROM orders o1 ORDER BY o1.id
-- id | amount | running
-- 101 | 25.00 | 25.00
-- 102 | 99.90 | 124.90
-- 103 | 15.50 | 140.40
-- 104 | 250.00 | 390.40
-- 105 | 12.25 | 402.65
-- 106 | 80.00 | 482.65
-- 107 | 45.10 | 527.75
-- 108 | 45.10 | 572.85
-- 109 | NULL | 572.85
-- 110 | 5.00 | 577.85
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.id, sum(b.amount) AS running FROM orders a JOIN orders b ON b.ordered_at <= a.ordered_at GROUP BY a.id ORDER BY a.id
-- id | running
-- 101 | 25.00
-- 102 | 124.90
-- 103 | 140.40
-- 104 | 390.40
-- 105 | 402.65
-- 106 | 482.65
-- 107 | 527.75
-- 108 | 572.85
-- 109 | 572.85
-- 110 | 577.85
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH ranked AS (
  SELECT p.name, sum(i.quantity * i.price) AS revenue FROM items i JOIN products p ON p.id = i.product_id GROUP BY p.name
), shares AS (
  SELECT name, revenue, sum(revenue) OVER (ORDER BY revenue DESC, name) / sum(revenue) OVER () AS share FROM ranked
)
SELECT name, revenue, round(share, 4) AS share, CASE WHEN share <= 0.8 THEN 'A' WHEN share <= 0.95 THEN 'B' ELSE 'C' END AS class FROM shares ORDER BY revenue DESC, name
-- name | revenue | share | class
-- Desk Lamp | 345.00 | 0.6023 | A
-- Red Mug | 100.10 | 0.777 | A
-- Tea Towel | 80.00 | 0.9166 | B
-- Notebook A5 | 47.75 | 1.0 | C
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT user_id, started, mrr, sum(mrr) OVER (ORDER BY started, user_id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS total, max(mrr) OVER (PARTITION BY user_id) AS best FROM subscriptions ORDER BY started, user_id
-- user_id | started | mrr | total | best
-- 1 | 2024-01-01 | 10.00 | 10.00 | 20.00
-- 2 | 2024-01-15 | 10.00 | 20.00 | 15.00
-- 3 | 2024-02-01 | 30.00 | 50.00 | 30.00
-- 2 | 2024-02-05 | 15.00 | 65.00 | 15.00
-- 4 | 2024-02-20 | 10.00 | 75.00 | 10.00
-- 1 | 2024-03-01 | 20.00 | 95.00 | 20.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT day, delta, sum(delta) OVER (ORDER BY day) AS active FROM (
  SELECT day, sum(d) AS delta FROM (SELECT started AS day, 1 AS d FROM subscriptions UNION ALL SELECT ended, -1 FROM subscriptions WHERE ended IS NOT NULL) x GROUP BY day) y ORDER BY day
-- day | delta | active
-- 2024-01-01 | 1 | 1
-- 2024-01-15 | 1 | 2
-- 2024-02-01 | 1 | 3
-- 2024-02-05 | 1 | 4
-- 2024-02-10 | -1 | 3
-- 2024-02-20 | 1 | 4
-- 2024-02-25 | -1 | 3
-- 2024-03-01 | 0 | 3
-- 2024-04-01 | -1 | 2
