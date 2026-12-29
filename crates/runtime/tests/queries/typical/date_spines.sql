-- As in PostgreSQL and DuckDB
SELECT d::date AS day, coalesce(sum(o.amount), 0) AS revenue, count(o.id) AS orders FROM generate_series(DATE '2024-01-01', DATE '2024-01-07', INTERVAL '1 day') AS d LEFT JOIN orders o ON o.ordered_at::date = d::date GROUP BY d ORDER BY d
-- day | revenue | orders
-- 2024-01-01 | 0.00 | 0
-- 2024-01-02 | 0.00 | 0
-- 2024-01-03 | 0.00 | 0
-- 2024-01-04 | 0.00 | 0
-- 2024-01-05 | 25.00 | 1
-- 2024-01-06 | 0.00 | 0
-- 2024-01-07 | 0.00 | 0
;
-- As in PostgreSQL
WITH RECURSIVE days AS (SELECT DATE '2024-02-27' AS day UNION ALL SELECT day + 1 FROM days WHERE day < DATE '2024-03-02')
SELECT d.day, count(e.id) AS events, to_char(d.day, 'Dy') AS weekday FROM days d LEFT JOIN events e ON e.ts::date = d.day GROUP BY d.day ORDER BY d.day
-- day | events | weekday
-- 2024-02-27 | 0 | Tue
-- 2024-02-28 | 0 | Wed
-- 2024-02-29 | 0 | Thu
-- 2024-03-01 | 5 | Fri
-- 2024-03-02 | 2 | Sat
;
-- As in PostgreSQL
WITH months AS (SELECT generate_series(date_trunc('month', min(ordered_at)), date_trunc('month', max(ordered_at)), INTERVAL '1 month') AS month FROM orders)
SELECT to_char(m.month, 'Mon YYYY') AS month, coalesce(sum(o.amount), 0) AS revenue FROM months m LEFT JOIN orders o ON date_trunc('month', o.ordered_at) = m.month GROUP BY m.month ORDER BY m.month
-- month | revenue
-- Jan 2024 | 140.40
-- Feb 2024 | 262.25
-- Mar 2024 | 170.20
-- Apr 2024 | 0.00
-- May 2024 | 5.00
;
-- As in PostgreSQL and DuckDB
SELECT m::date AS month, count(s.user_id) AS active, coalesce(sum(s.mrr), 0) AS mrr FROM generate_series('2024-01-01'::date, '2024-05-01'::date, '1 month'::interval) AS m LEFT JOIN subscriptions s ON s.started <= m AND (s.ended IS NULL OR s.ended > m) GROUP BY m ORDER BY m
-- month | active | mrr
-- 2024-01-01 | 1 | 10.00
-- 2024-02-01 | 3 | 50.00
-- 2024-03-01 | 3 | 65.00
-- 2024-04-01 | 2 | 50.00
-- 2024-05-01 | 2 | 50.00
;
-- As in PostgreSQL and DuckDB
SELECT s.sensor, t.slot, avg(r.value) AS value FROM (SELECT DISTINCT sensor FROM readings) s CROSS JOIN generate_series(TIMESTAMP '2024-06-01 00:00', TIMESTAMP '2024-06-01 01:00', INTERVAL '30 minutes') AS t(slot)
LEFT JOIN readings r ON r.sensor = s.sensor AND r.ts >= t.slot AND r.ts < t.slot + INTERVAL '30 minutes' GROUP BY 1, 2 ORDER BY 1, 2
-- sensor | slot | value
-- a | 2024-06-01 00:00:00 | 10.75
-- a | 2024-06-01 00:30:00 | 14.0
-- a | 2024-06-01 01:00:00 | 13.0
-- b | 2024-06-01 00:00:00 | 20.5
-- b | 2024-06-01 00:30:00 | 99.0
-- b | 2024-06-01 01:00:00 | 21.0
;
-- As in PostgreSQL and DuckDB
SELECT date_trunc('hour', ts) + INTERVAL '15 min' * floor(extract(minute FROM ts) / 15) AS quarter_hour, count(*) AS n, avg(value) AS value FROM readings GROUP BY 1 ORDER BY 1
-- quarter_hour | n | value
-- 2024-06-01 00:00:00 | 3 | 14.0
-- 2024-06-01 00:15:00 | 2 | 20.5
-- 2024-06-01 00:45:00 | 2 | 56.5
-- 2024-06-01 01:00:00 | 2 | 17.0
;
-- As in DuckDB
SELECT time_bucket(INTERVAL '15 minutes', ts) AS bucket, sensor, max(value) FROM readings GROUP BY ALL ORDER BY ALL
-- bucket | sensor | max(value)
-- 2024-06-01 00:00:00 | a | 11.5
-- 2024-06-01 00:00:00 | b | 20.5
-- 2024-06-01 00:15:00 | a | NULL
-- 2024-06-01 00:15:00 | b | 20.5
-- 2024-06-01 00:45:00 | a | 14.0
-- 2024-06-01 00:45:00 | b | 99.0
-- 2024-06-01 01:00:00 | a | 13.0
-- 2024-06-01 01:00:00 | b | 21.0
;
-- As in PostgreSQL and DataFusion
SELECT date_bin(INTERVAL '15 minutes', ts, TIMESTAMP '2024-01-01') AS bucket, count(*) FROM readings GROUP BY 1 ORDER BY 1
-- bucket | count(*)
-- 2024-06-01 00:00:00 | 3
-- 2024-06-01 00:15:00 | 2
-- 2024-06-01 00:45:00 | 2
-- 2024-06-01 01:00:00 | 2
;
-- As in PostgreSQL
SELECT u.id, u.signed_up, (date_trunc('month', u.signed_up) + INTERVAL '1 month' - INTERVAL '1 day')::date AS month_end, extract(day FROM date_trunc('month', u.signed_up) + INTERVAL '1 month' - INTERVAL '1 day') AS days_in_month, extract(isodow FROM u.signed_up) IN (6, 7) AS on_weekend, to_char(u.signed_up, 'IYYY-"W"IW') AS week FROM users u ORDER BY u.id
-- id | signed_up | month_end | days_in_month | on_weekend | week
-- 1 | 2024-01-03 | 2024-01-31 | 31 | false | 2024-W01
-- 2 | 2024-01-15 | 2024-01-31 | 31 | false | 2024-W03
-- 3 | 2024-02-01 | 2024-02-29 | 29 | false | 2024-W05
-- 4 | 2024-02-11 | 2024-02-29 | 29 | true | 2024-W06
-- 5 | 2024-02-28 | 2024-02-29 | 29 | false | 2024-W09
-- 6 | 2024-03-05 | 2024-03-31 | 31 | false | 2024-W10
-- 7 | 2024-03-31 | 2024-03-31 | 31 | true | 2024-W13
;
-- As in PostgreSQL and DuckDB
SELECT name, hired, age(DATE '2024-06-01', hired) AS tenure, extract(year FROM age(DATE '2024-06-01', hired)) AS years, DATE '2024-06-01' - hired AS days FROM employees ORDER BY hired
-- name | hired | tenure | years | days
-- Zoe | 2010-01-01 | 14 years 5 months | 14 | 5265
-- Yan | 2012-06-15 | 11 years 11 months 16 days | 11 | 4369
-- Xia | 2013-03-01 | 11 years 3 months | 11 | 4110
-- Uma | 2018-07-07 | 5 years 10 months 25 days | 5 | 2156
-- Will | 2019-11-20 | 4 years 6 months 11 days | 4 | 1655
-- Vic | 2020-02-29 | 4 years 3 months 1 day | 4 | 1554
-- Tom | 2021-01-10 | 3 years 4 months 22 days | 3 | 1238
-- Sue | 2023-09-30 | 8 months 1 day | 0 | 245
;
-- As in PostgreSQL and DuckDB
SELECT count(*) AS workdays FROM generate_series(DATE '2024-02-01', DATE '2024-02-29', INTERVAL '1 day') AS d WHERE extract(isodow FROM d) < 6
-- workdays
-- 21
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT o.id, o.ordered_at, CASE WHEN extract(isodow FROM o.ordered_at) = 6 THEN o.ordered_at::date + 2 WHEN extract(isodow FROM o.ordered_at) = 7 THEN o.ordered_at::date + 1 ELSE o.ordered_at::date END AS ships FROM orders o ORDER BY o.id
-- id | ordered_at | ships
-- 101 | 2024-01-05 10:00:00 | 2024-01-05
-- 102 | 2024-01-20 11:30:00 | 2024-01-22
-- 103 | 2024-01-31 23:59:00 | 2024-01-31
-- 104 | 2024-02-02 08:00:00 | 2024-02-02
-- 105 | 2024-02-14 12:00:00 | 2024-02-14
-- 106 | 2024-03-01 12:00:00 | 2024-03-01
-- 107 | 2024-03-15 09:00:00 | 2024-03-15
-- 108 | 2024-03-15 10:00:00 | 2024-03-15
-- 109 | 2024-05-01 00:00:00 | 2024-05-01
-- 110 | 2024-05-02 18:45:00 | 2024-05-02
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, ordered_at AT TIME ZONE 'UTC' AT TIME ZONE 'America/New_York' AS local, date_trunc('day', ordered_at AT TIME ZONE 'UTC' AT TIME ZONE 'America/New_York')::date AS local_day FROM orders ORDER BY id
-- id | local | local_day
-- 101 | 2024-01-05 05:00:00 | 2024-01-05
-- 102 | 2024-01-20 06:30:00 | 2024-01-20
-- 103 | 2024-01-31 18:59:00 | 2024-01-31
-- 104 | 2024-02-02 03:00:00 | 2024-02-02
-- 105 | 2024-02-14 07:00:00 | 2024-02-14
-- 106 | 2024-03-01 07:00:00 | 2024-03-01
-- 107 | 2024-03-15 05:00:00 | 2024-03-15
-- 108 | 2024-03-15 06:00:00 | 2024-03-15
-- 109 | 2024-04-30 20:00:00 | 2024-04-30
-- 110 | 2024-05-02 14:45:00 | 2024-05-02
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT extract(epoch FROM ts)::bigint AS unix, to_timestamp(extract(epoch FROM ts)) AT TIME ZONE 'UTC' = ts AS same FROM events ORDER BY id LIMIT 3
-- unix | same
-- 1709283600 | true
-- 1709283930 | true
-- 1709284200 | true
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT * FROM events WHERE ts >= DATE '2024-03-05' AND ts < DATE '2024-03-05' + INTERVAL '1 day' ORDER BY id
-- id | user_id | ts | event | url
-- 8 | 3 | 2024-03-05 08:00:00 | view | https://shop.test/products/7
-- 9 | 3 | 2024-03-05 08:20:00 | purchase | https://shop.test/checkout?step=1&coupon=
-- 10 | 4 | 2024-03-05 10:00:00 | view | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT * FROM orders WHERE ordered_at BETWEEN '2024-01-01' AND '2024-01-31' ORDER BY id
-- id | user_id | ordered_at | status | amount
-- 101 | 1 | 2024-01-05 10:00:00 | paid | 25.00
-- 102 | 1 | 2024-01-20 11:30:00 | paid | 99.90
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT * FROM orders WHERE date_part('month', ordered_at) = 3 AND date_part('year', ordered_at) = 2024 ORDER BY id
-- id | user_id | ordered_at | status | amount
-- 106 | 3 | 2024-03-01 12:00:00 | cancelled | 80.00
-- 107 | 1 | 2024-03-15 09:00:00 | paid | 45.10
-- 108 | 4 | 2024-03-15 10:00:00 | paid | 45.10
;
-- As in PostgreSQL and DuckDB
SELECT date '2024-03-31' - interval '1 month' AS a, date '2024-01-31' + interval '1 month' AS b, timestamp '2024-03-01 00:00' - timestamp '2024-02-01 12:00' AS c
-- a | b | c
-- 2024-02-29 | 2024-02-29 | 28 days 12:00:00
