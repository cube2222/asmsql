-- As in PostgreSQL, DuckDB and DataFusion
SELECT count(DISTINCT CASE WHEN event = 'view' THEN user_id END) AS views, count(DISTINCT CASE WHEN event = 'cart' THEN user_id END) AS carts, count(DISTINCT CASE WHEN event = 'purchase' THEN user_id END) AS purchases FROM events
-- views | carts | purchases
-- 5 | 3 | 3
;
-- As in PostgreSQL and DuckDB
WITH steps AS (
  SELECT user_id, min(ts) FILTER (WHERE event = 'view') AS viewed, min(ts) FILTER (WHERE event = 'cart') AS carted, min(ts) FILTER (WHERE event = 'purchase') AS bought FROM events GROUP BY user_id
)
SELECT count(viewed) AS viewed, count(*) FILTER (WHERE carted > viewed) AS carted, count(*) FILTER (WHERE carted > viewed AND bought > carted) AS bought, avg(bought - viewed) FILTER (WHERE bought > viewed) AS time_to_buy FROM steps
-- viewed | carted | bought | time_to_buy
-- 5 | 3 | 2 | 3 days 12:13:20
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH f AS (
  SELECT 1 AS step, 'view' AS name, count(DISTINCT user_id) AS users FROM events WHERE event = 'view'
  UNION ALL SELECT 2, 'cart', count(DISTINCT user_id) FROM events WHERE event = 'cart'
  UNION ALL SELECT 3, 'purchase', count(DISTINCT user_id) FROM events WHERE event = 'purchase'
)
SELECT step, name, users, round(100.0 * users / first_value(users) OVER (ORDER BY step), 1) AS of_first, round(100.0 * users / lag(users) OVER (ORDER BY step), 1) AS of_previous FROM f ORDER BY step
-- step | name | users | of_first | of_previous
-- 1 | view | 5 | 100.0 | NULL
-- 2 | cart | 3 | 60.0 | 60.0
-- 3 | purchase | 3 | 60.0 | 100.0
;
-- As in PostgreSQL and DuckDB
SELECT v.user_id, v.ts AS viewed, p.ts AS bought FROM events v JOIN LATERAL (
  SELECT ts FROM events p WHERE p.user_id = v.user_id AND p.event = 'purchase' AND p.ts > v.ts AND p.ts <= v.ts + INTERVAL '1 day' ORDER BY p.ts LIMIT 1) p ON true
WHERE v.event = 'view' ORDER BY v.ts
-- user_id | viewed | bought
-- 1 | 2024-03-01 09:00:00 | 2024-03-01 09:10:00
-- 3 | 2024-03-05 08:00:00 | 2024-03-05 08:20:00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT e1.user_id, count(*) AS n FROM events e1 WHERE e1.event = 'cart' AND NOT EXISTS (SELECT 1 FROM events e2 WHERE e2.user_id = e1.user_id AND e2.event = 'purchase' AND e2.ts > e1.ts) GROUP BY e1.user_id
-- user_id | n
-- 4 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT string_agg(event, ' > ' ORDER BY ts) AS path, user_id FROM events GROUP BY user_id ORDER BY user_id
-- path | user_id
-- view > cart > purchase > view | 1
-- view > cart > purchase | 2
-- view > view > purchase | 3
-- view > view > cart | 4
-- view | 5
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT path, count(*) AS users FROM (SELECT user_id, string_agg(event, ' > ' ORDER BY ts) AS path FROM events GROUP BY user_id) p GROUP BY path ORDER BY users DESC, path LIMIT 5
-- path | users
-- view | 1
-- view > cart > purchase | 1
-- view > cart > purchase > view | 1
-- view > view > cart | 1
-- view > view > purchase | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT event, next_event, count(*) AS n FROM (SELECT event, lead(event) OVER (PARTITION BY user_id ORDER BY ts) AS next_event FROM events) t GROUP BY event, next_event ORDER BY n DESC, event, next_event
-- event | next_event | n
-- view | cart | 3
-- cart | purchase | 2
-- purchase | NULL | 2
-- view | view | 2
-- view | NULL | 2
-- cart | NULL | 1
-- purchase | view | 1
-- view | purchase | 1
;
-- As in PostgreSQL
SELECT event, coalesce(next, '(exit)') AS next, avg(after) AS after, count(*) AS n FROM (
  SELECT event, lead(event) OVER w AS next, lead(ts) OVER w - ts AS after FROM events WINDOW w AS (PARTITION BY user_id ORDER BY ts)) t
GROUP BY 1, 2 ORDER BY 1, 2
-- event | next | after | n
-- cart | (exit) | NULL | 1
-- cart | purchase | 3 days 17:57:15 | 2
-- purchase | (exit) | NULL | 2
-- purchase | view | 01:50:00 | 1
-- view | (exit) | NULL | 2
-- view | cart | 08:18:29.666667 | 3
-- view | purchase | 00:20:00 | 1
-- view | view | 2 days | 2
;
-- As in PostgreSQL and DuckDB
SELECT url, count(*) AS views, count(*) FILTER (WHERE next_event = 'cart') AS carts, count(*) FILTER (WHERE next_event = 'cart') / count(*)::numeric AS rate
FROM (SELECT split_part(url, '?', 1) AS url, event, lead(event) OVER (PARTITION BY user_id ORDER BY ts) AS next_event FROM events) t WHERE event = 'view' GROUP BY url ORDER BY views DESC, url
-- url | views | carts | rate
-- https://shop.test/products/7 | 3 | 1 | 0.3333333333333333
-- http://blog.test/posts/hello-world#comments | 1 | 0 | 0.0
-- https://shop.test/ | 1 | 0 | 0.0
-- https://shop.test/products/8 | 1 | 1 | 1.0
-- https://shop.test/products/9 | 1 | 1 | 1.0
-- NULL | 1 | 0 | 0.0
