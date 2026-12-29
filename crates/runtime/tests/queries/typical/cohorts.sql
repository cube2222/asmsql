-- As in PostgreSQL, DuckDB and DataFusion
SELECT date_trunc('month', signed_up) AS cohort, count(*) AS users FROM users GROUP BY 1 ORDER BY 1
-- cohort | users
-- 2024-01-01 00:00:00 | 2
-- 2024-02-01 00:00:00 | 3
-- 2024-03-01 00:00:00 | 2
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH firsts AS (SELECT user_id, date_trunc('month', min(ordered_at)) AS cohort FROM orders WHERE status = 'paid' GROUP BY user_id)
SELECT f.cohort, date_trunc('month', o.ordered_at) AS month, count(DISTINCT o.user_id) AS active
FROM firsts f JOIN orders o USING (user_id) WHERE o.status = 'paid' GROUP BY 1, 2 ORDER BY 1, 2
-- cohort | month | active
-- 2024-01-01 00:00:00 | 2024-01-01 00:00:00 | 1
-- 2024-01-01 00:00:00 | 2024-03-01 00:00:00 | 1
-- 2024-02-01 00:00:00 | 2024-02-01 00:00:00 | 2
-- 2024-03-01 00:00:00 | 2024-03-01 00:00:00 | 1
-- 2024-05-01 00:00:00 | 2024-05-01 00:00:00 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH cohorts AS (
  SELECT id AS user_id, date_trunc('month', signed_up)::date AS cohort FROM users
), activity AS (
  SELECT DISTINCT user_id, date_trunc('month', ts)::date AS month FROM events
)
SELECT cohort, (extract(year FROM month) - extract(year FROM cohort)) * 12 + extract(month FROM month) - extract(month FROM cohort) AS months_later, count(*) AS users
FROM cohorts JOIN activity USING (user_id) GROUP BY 1, 2 ORDER BY 1, 2
-- cohort | months_later | users
-- 2024-01-01 | 2 | 2
-- 2024-02-01 | 1 | 3
;
-- As in PostgreSQL
WITH c AS (SELECT id, date_trunc('month', signed_up) AS cohort FROM users),
sizes AS (SELECT cohort, count(*) AS size FROM c GROUP BY cohort)
SELECT to_char(c.cohort, 'YYYY-MM') AS cohort, s.size,
  round(100.0 * count(DISTINCT CASE WHEN o.ordered_at < c.cohort + INTERVAL '1 month' THEN c.id END) / s.size, 1) AS m0,
  round(100.0 * count(DISTINCT CASE WHEN o.ordered_at >= c.cohort + INTERVAL '1 month' AND o.ordered_at < c.cohort + INTERVAL '2 months' THEN c.id END) / s.size, 1) AS m1
FROM c JOIN sizes s ON s.cohort = c.cohort LEFT JOIN orders o ON o.user_id = c.id GROUP BY c.cohort, s.size ORDER BY c.cohort
-- cohort | size | m0 | m1
-- 2024-01 | 2 | 100.0 | 50.0
-- 2024-02 | 3 | 33.3 | 66.7
-- 2024-03 | 2 | 0.0 | 0.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT u.id, u.signed_up, min(e.ts)::date - u.signed_up AS days_to_first_event FROM users u LEFT JOIN events e ON e.user_id = u.id GROUP BY u.id, u.signed_up ORDER BY u.id
-- id | signed_up | days_to_first_event
-- 1 | 2024-01-03 | 58
-- 2 | 2024-01-15 | 46
-- 3 | 2024-02-01 | 30
-- 4 | 2024-02-11 | 23
-- 5 | 2024-02-28 | 32
-- 6 | 2024-03-05 | NULL
-- 7 | 2024-03-31 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT u.name, count(e.id) FILTER (WHERE e.ts < u.signed_up + INTERVAL '7 days') AS week_1, count(e.id) FILTER (WHERE e.ts >= u.signed_up + INTERVAL '7 days') AS later
FROM users u LEFT JOIN events e ON e.user_id = u.id GROUP BY u.id, u.name ORDER BY u.name
-- name | week_1 | later
-- Ann Lee | 0 | 4
-- Bob Stone | 0 | 3
-- Cid | 0 | 3
-- Dora Mae Fox | 0 | 3
-- Eve | 0 | 1
-- Finn O'Hara | 0 | 0
-- Gus | 0 | 0
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH days AS (SELECT DISTINCT user_id, ts::date AS day FROM events)
SELECT a.day, count(DISTINCT a.user_id) AS users, count(DISTINCT b.user_id) AS back_next_day, count(DISTINCT b.user_id)::float / count(DISTINCT a.user_id) AS retention
FROM days a LEFT JOIN days b ON b.user_id = a.user_id AND b.day = a.day + 1 GROUP BY a.day ORDER BY a.day
-- day | users | back_next_day | retention
-- 2024-03-01 | 2 | 1 | 0.5
-- 2024-03-02 | 2 | 0 | 0.0
-- 2024-03-05 | 2 | 1 | 0.5
-- 2024-03-06 | 1 | 1 | 1.0
-- 2024-03-07 | 1 | 0 | 0.0
-- 2024-03-09 | 1 | 0 | 0.0
-- 2024-03-31 | 1 | 0 | 0.0
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH months AS (SELECT DISTINCT user_id, date_trunc('month', ordered_at) AS m FROM orders)
SELECT cur.m AS month, count(*) AS active, count(prev.user_id) AS retained, count(*) - count(prev.user_id) AS new_or_back
FROM months cur LEFT JOIN months prev ON prev.user_id = cur.user_id AND prev.m = cur.m - INTERVAL '1 month' GROUP BY cur.m ORDER BY cur.m
-- month | active | retained | new_or_back
-- 2024-01-01 00:00:00 | 2 | 0 | 2
-- 2024-02-01 00:00:00 | 2 | 1 | 1
-- 2024-03-01 00:00:00 | 3 | 1 | 2
-- 2024-05-01 00:00:00 | 2 | 0 | 2
;
-- As in PostgreSQL
SELECT cohort, count(*) AS n, avg(spent) AS arpu, sum(sum(spent)) OVER (ORDER BY cohort) AS cumulative FROM (
  SELECT u.id, date_trunc('quarter', u.signed_up) AS cohort, coalesce(sum(o.amount), 0) AS spent FROM users u LEFT JOIN orders o ON o.user_id = u.id AND o.status = 'paid' GROUP BY 1, 2) x
GROUP BY cohort ORDER BY cohort
-- cohort | n | arpu | cumulative
-- 2024-01-01 00:00:00 | 7 | 68.19285714285714 | 477.35
