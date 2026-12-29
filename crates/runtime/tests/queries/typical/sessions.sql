-- As in PostgreSQL and DuckDB
SELECT user_id, id, ts, ts - lag(ts) OVER (PARTITION BY user_id ORDER BY ts) AS since_last FROM events ORDER BY user_id, ts
-- user_id | id | ts | since_last
-- 1 | 1 | 2024-03-01 09:00:00 | NULL
-- 1 | 2 | 2024-03-01 09:05:30 | 00:05:30
-- 1 | 3 | 2024-03-01 09:10:00 | 00:04:30
-- 1 | 4 | 2024-03-01 11:00:00 | 01:50:00
-- 2 | 5 | 2024-03-01 23:50:00 | NULL
-- 2 | 6 | 2024-03-02 00:10:00 | 00:20:00
-- 2 | 13 | 2024-03-09 12:00:00 | 7 days 11:50:00
-- 3 | 7 | 2024-03-02 08:00:00 | NULL
-- 3 | 8 | 2024-03-05 08:00:00 | 3 days
-- 3 | 9 | 2024-03-05 08:20:00 | 00:20:00
-- 4 | 10 | 2024-03-05 10:00:00 | NULL
-- 4 | 11 | 2024-03-06 10:00:00 | 1 day
-- 4 | 12 | 2024-03-07 10:29:59 | 1 day 00:29:59
-- 5 | 14 | 2024-03-31 23:59:59 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT *, sum(is_new) OVER (PARTITION BY user_id ORDER BY ts) AS session FROM (
  SELECT id, user_id, ts, CASE WHEN ts - lag(ts) OVER (PARTITION BY user_id ORDER BY ts) > INTERVAL '30 minutes' OR lag(ts) OVER (PARTITION BY user_id ORDER BY ts) IS NULL THEN 1 ELSE 0 END AS is_new
  FROM events) AS e ORDER BY user_id, ts
-- id | user_id | ts | is_new | session
-- 1 | 1 | 2024-03-01 09:00:00 | 1 | 1
-- 2 | 1 | 2024-03-01 09:05:30 | 0 | 1
-- 3 | 1 | 2024-03-01 09:10:00 | 0 | 1
-- 4 | 1 | 2024-03-01 11:00:00 | 1 | 2
-- 5 | 2 | 2024-03-01 23:50:00 | 1 | 1
-- 6 | 2 | 2024-03-02 00:10:00 | 0 | 1
-- 13 | 2 | 2024-03-09 12:00:00 | 1 | 2
-- 7 | 3 | 2024-03-02 08:00:00 | 1 | 1
-- 8 | 3 | 2024-03-05 08:00:00 | 1 | 2
-- 9 | 3 | 2024-03-05 08:20:00 | 0 | 2
-- 10 | 4 | 2024-03-05 10:00:00 | 1 | 1
-- 11 | 4 | 2024-03-06 10:00:00 | 1 | 2
-- 12 | 4 | 2024-03-07 10:29:59 | 1 | 3
-- 14 | 5 | 2024-03-31 23:59:59 | 1 | 1
;
-- As in PostgreSQL and DuckDB
WITH marked AS (
  SELECT *, CASE WHEN extract(epoch FROM ts - lag(ts) OVER w) > 1800 THEN 1 ELSE 0 END AS starts FROM events WINDOW w AS (PARTITION BY user_id ORDER BY ts)
), numbered AS (
  SELECT *, sum(starts) OVER (PARTITION BY user_id ORDER BY ts ROWS UNBOUNDED PRECEDING) AS session FROM marked
)
SELECT user_id, session, min(ts) AS started, max(ts) AS ended, max(ts) - min(ts) AS duration, count(*) AS events, count(DISTINCT event) AS kinds
FROM numbered GROUP BY user_id, session ORDER BY user_id, session
-- user_id | session | started | ended | duration | events | kinds
-- 1 | 0 | 2024-03-01 09:00:00 | 2024-03-01 09:10:00 | 00:10:00 | 3 | 3
-- 1 | 1 | 2024-03-01 11:00:00 | 2024-03-01 11:00:00 | 00:00:00 | 1 | 1
-- 2 | 0 | 2024-03-01 23:50:00 | 2024-03-02 00:10:00 | 00:20:00 | 2 | 2
-- 2 | 1 | 2024-03-09 12:00:00 | 2024-03-09 12:00:00 | 00:00:00 | 1 | 1
-- 3 | 0 | 2024-03-02 08:00:00 | 2024-03-02 08:00:00 | 00:00:00 | 1 | 1
-- 3 | 1 | 2024-03-05 08:00:00 | 2024-03-05 08:20:00 | 00:20:00 | 2 | 2
-- 4 | 0 | 2024-03-05 10:00:00 | 2024-03-05 10:00:00 | 00:00:00 | 1 | 1
-- 4 | 1 | 2024-03-06 10:00:00 | 2024-03-06 10:00:00 | 00:00:00 | 1 | 1
-- 4 | 2 | 2024-03-07 10:29:59 | 2024-03-07 10:29:59 | 00:00:00 | 1 | 1
-- 5 | 0 | 2024-03-31 23:59:59 | 2024-03-31 23:59:59 | 00:00:00 | 1 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH s AS (
  SELECT user_id, ts, coalesce(ts - lag(ts) OVER (PARTITION BY user_id ORDER BY ts) >= INTERVAL '1 hour', true) AS is_first FROM events
)
SELECT user_id, count(*) FILTER (WHERE is_first) AS sessions, count(*) AS events, round(count(*) * 1.0 / count(*) FILTER (WHERE is_first), 2) AS per_session FROM s GROUP BY user_id ORDER BY 1
-- user_id | sessions | events | per_session
-- 1 | 2 | 4 | 2.0
-- 2 | 2 | 3 | 1.5
-- 3 | 2 | 3 | 1.5
-- 4 | 3 | 3 | 1.0
-- 5 | 1 | 1 | 1.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT user_id || '-' || sum(new) OVER (PARTITION BY user_id ORDER BY ts) AS session_id, ts, event FROM (
  SELECT user_id, ts, event, CASE WHEN ts < lag(ts) OVER (PARTITION BY user_id ORDER BY ts) + INTERVAL '30 minutes' THEN 0 ELSE 1 END AS new FROM events) t
ORDER BY user_id, ts
-- session_id | ts | event
-- 1-1 | 2024-03-01 09:00:00 | view
-- 1-1 | 2024-03-01 09:05:30 | cart
-- 1-1 | 2024-03-01 09:10:00 | purchase
-- 1-2 | 2024-03-01 11:00:00 | view
-- 2-1 | 2024-03-01 23:50:00 | view
-- 2-1 | 2024-03-02 00:10:00 | cart
-- 2-2 | 2024-03-09 12:00:00 | purchase
-- 3-1 | 2024-03-02 08:00:00 | view
-- 3-2 | 2024-03-05 08:00:00 | view
-- 3-2 | 2024-03-05 08:20:00 | purchase
-- 4-1 | 2024-03-05 10:00:00 | view
-- 4-2 | 2024-03-06 10:00:00 | view
-- 4-3 | 2024-03-07 10:29:59 | cart
-- 5-1 | 2024-03-31 23:59:59 | view
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH s AS (
  SELECT user_id, ts, event, sum(CASE WHEN gap IS NULL OR gap > 1800 THEN 1 ELSE 0 END) OVER (PARTITION BY user_id ORDER BY ts) AS n
  FROM (SELECT user_id, ts, event, extract(epoch FROM (ts - lag(ts, 1) OVER (PARTITION BY user_id ORDER BY ts))) AS gap FROM events) g
)
SELECT DISTINCT user_id, n, first_value(event) OVER w AS entry, last_value(event) OVER w AS exit
FROM s WINDOW w AS (PARTITION BY user_id, n ORDER BY ts ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) ORDER BY 1, 2
-- user_id | n | entry | exit
-- 1 | 1 | view | purchase
-- 1 | 2 | view | view
-- 2 | 1 | view | cart
-- 2 | 2 | purchase | purchase
-- 3 | 1 | view | view
-- 3 | 2 | view | purchase
-- 4 | 1 | view | view
-- 4 | 2 | view | view
-- 4 | 3 | cart | cart
-- 5 | 1 | view | view
;
-- As in PostgreSQL and DuckDB
WITH s AS (
  SELECT user_id, ts, sum(CASE WHEN ts - prev < INTERVAL '30 min' THEN 0 ELSE 1 END) OVER (PARTITION BY user_id ORDER BY ts) AS n
  FROM (SELECT user_id, ts, lag(ts) OVER (PARTITION BY user_id ORDER BY ts) AS prev FROM events) x
), d AS (SELECT user_id, n, max(ts) - min(ts) AS length FROM s GROUP BY 1, 2)
SELECT avg(length) AS average, max(length) AS longest, sum(CASE WHEN length = INTERVAL '0 seconds' THEN 1 ELSE 0 END) * 100.0 / count(*) AS bounce_rate FROM d
-- average | longest | bounce_rate
-- 00:05:00 | 00:20:00 | 70.0
