-- As in PostgreSQL, DuckDB and DataFusion
SELECT user_id, min(day) AS from_day, max(day) AS to_day, count(*) AS streak FROM (
  SELECT user_id, day, day - (row_number() OVER (PARTITION BY user_id ORDER BY day))::int AS grp FROM (SELECT DISTINCT user_id, ts::date AS day FROM events) d) g
GROUP BY user_id, grp ORDER BY user_id, from_day
-- user_id | from_day | to_day | streak
-- 1 | 2024-03-01 | 2024-03-01 | 1
-- 2 | 2024-03-01 | 2024-03-02 | 2
-- 2 | 2024-03-09 | 2024-03-09 | 1
-- 3 | 2024-03-02 | 2024-03-02 | 1
-- 3 | 2024-03-05 | 2024-03-05 | 1
-- 4 | 2024-03-05 | 2024-03-07 | 3
-- 5 | 2024-03-31 | 2024-03-31 | 1
;
-- As in PostgreSQL and DuckDB
WITH d AS (SELECT DISTINCT user_id, ts::date AS day FROM events), g AS (SELECT user_id, day, day - INTERVAL '1 day' * row_number() OVER (PARTITION BY user_id ORDER BY day) AS grp FROM d)
SELECT user_id, max(streak) AS longest FROM (SELECT user_id, grp, count(*) AS streak FROM g GROUP BY user_id, grp) s GROUP BY user_id ORDER BY longest DESC, user_id
-- user_id | longest
-- 4 | 3
-- 2 | 2
-- 1 | 1
-- 3 | 1
-- 5 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id + 1 AS gap_start, next_id - 1 AS gap_end FROM (SELECT id, lead(id) OVER (ORDER BY id) AS next_id FROM (VALUES (1), (2), (5), (6), (9)) AS v(id)) t WHERE next_id - id > 1 ORDER BY 1
-- gap_start | gap_end
-- 3 | 4
-- 7 | 8
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT s.i AS missing FROM generate_series(1, 10) AS s(i) LEFT JOIN (VALUES (1), (2), (5), (9)) AS v(id) ON v.id = s.i WHERE v.id IS NULL ORDER BY 1
-- missing
-- 3
-- 4
-- 6
-- 7
-- 8
-- 10
;
-- As in PostgreSQL and DuckDB
SELECT sensor, ts, prev, ts - prev AS gap FROM (SELECT sensor, ts, lag(ts) OVER (PARTITION BY sensor ORDER BY ts) AS prev FROM readings) r WHERE ts - prev > INTERVAL '15 minutes' ORDER BY sensor, ts
-- sensor | ts | prev | gap
-- a | 2024-06-01 00:50:00 | 2024-06-01 00:20:00 | 00:30:00
-- b | 2024-06-01 00:45:00 | 2024-06-01 00:15:00 | 00:30:00
-- b | 2024-06-01 01:05:00 | 2024-06-01 00:45:00 | 00:20:00
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH ordered AS (SELECT user_id, started, ended, max(coalesce(ended, DATE '9999-12-31')) OVER (PARTITION BY user_id ORDER BY started ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS until FROM subscriptions),
islands AS (SELECT *, sum(CASE WHEN started <= until THEN 0 ELSE 1 END) OVER (PARTITION BY user_id ORDER BY started) AS island FROM ordered)
SELECT user_id, min(started) AS started, nullif(max(coalesce(ended, DATE '9999-12-31')), DATE '9999-12-31') AS ended FROM islands GROUP BY user_id, island ORDER BY user_id, started
-- user_id | started | ended
-- 1 | 2024-01-01 | NULL
-- 2 | 2024-01-15 | 2024-04-01
-- 3 | 2024-02-01 | NULL
-- 4 | 2024-02-20 | 2024-02-25
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.user_id, a.started, b.started AS other FROM subscriptions a JOIN subscriptions b ON a.user_id = b.user_id AND a.started < b.started AND (a.ended IS NULL OR a.ended > b.started) ORDER BY 1, 2
-- user_id | started | other
-- 2 | 2024-01-15 | 2024-02-05
;
-- As in PostgreSQL
SELECT * FROM subscriptions a WHERE EXISTS (SELECT 1 FROM subscriptions b WHERE b.user_id = a.user_id AND (b.started, coalesce(b.ended, DATE '2999-01-01')) OVERLAPS (a.started, coalesce(a.ended, DATE '2999-01-01')) AND b.started <> a.started) ORDER BY user_id, started
-- user_id | started | ended | mrr
-- 2 | 2024-01-15 | 2024-02-10 | 10.00
-- 2 | 2024-02-05 | 2024-04-01 | 15.00
;
-- As in DuckDB and DataFusion
SELECT sensor, ts, value, last_value(value IGNORE NULLS) OVER (PARTITION BY sensor ORDER BY ts) AS filled FROM readings ORDER BY sensor, ts
-- sensor | ts | value | filled
-- a | 2024-06-01 00:00:00 | 10.0 | 10.0
-- a | 2024-06-01 00:10:00 | 11.5 | 11.5
-- a | 2024-06-01 00:20:00 | NULL | 11.5
-- a | 2024-06-01 00:50:00 | 14.0 | 14.0
-- a | 2024-06-01 01:00:00 | 13.0 | 13.0
-- b | 2024-06-01 00:05:00 | 20.5 | 20.5
-- b | 2024-06-01 00:15:00 | 20.5 | 20.5
-- b | 2024-06-01 00:45:00 | 99.0 | 99.0
-- b | 2024-06-01 01:05:00 | 21.0 | 21.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sensor, ts, max(value) OVER (PARTITION BY sensor, n) AS filled FROM (SELECT sensor, ts, value, count(value) OVER (PARTITION BY sensor ORDER BY ts) AS n FROM readings) r ORDER BY sensor, ts
-- sensor | ts | filled
-- a | 2024-06-01 00:00:00 | 10.0
-- a | 2024-06-01 00:10:00 | 11.5
-- a | 2024-06-01 00:20:00 | 11.5
-- a | 2024-06-01 00:50:00 | 14.0
-- a | 2024-06-01 01:00:00 | 13.0
-- b | 2024-06-01 00:05:00 | 20.5
-- b | 2024-06-01 00:15:00 | 20.5
-- b | 2024-06-01 00:45:00 | 99.0
-- b | 2024-06-01 01:05:00 | 21.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sensor, value, min(ts) AS since, count(*) AS n FROM (SELECT *, row_number() OVER (PARTITION BY sensor ORDER BY ts) - row_number() OVER (PARTITION BY sensor, value ORDER BY ts) AS grp FROM readings) r GROUP BY sensor, value, grp ORDER BY sensor, since
-- sensor | value | since | n
-- a | 10.0 | 2024-06-01 00:00:00 | 1
-- a | 11.5 | 2024-06-01 00:10:00 | 1
-- a | NULL | 2024-06-01 00:20:00 | 1
-- a | 14.0 | 2024-06-01 00:50:00 | 1
-- a | 13.0 | 2024-06-01 01:00:00 | 1
-- b | 20.5 | 2024-06-01 00:05:00 | 2
-- b | 99.0 | 2024-06-01 00:45:00 | 1
-- b | 21.0 | 2024-06-01 01:05:00 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT status, min(id) AS first_id, max(id) AS last_id, count(*) AS n FROM (SELECT id, status, sum(changed) OVER (ORDER BY id) AS run FROM (SELECT id, status, CASE WHEN status IS DISTINCT FROM lag(status) OVER (ORDER BY id) THEN 1 ELSE 0 END AS changed FROM orders) a) b GROUP BY status, run ORDER BY first_id
-- status | first_id | last_id | n
-- paid | 101 | 102 | 2
-- refunded | 103 | 103 | 1
-- paid | 104 | 105 | 2
-- cancelled | 106 | 106 | 1
-- paid | 107 | 108 | 2
-- pending | 109 | 109 | 1
-- paid | 110 | 110 | 1
