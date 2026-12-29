-- As in PostgreSQL, DuckDB and DataFusion
SELECT ts::date AS day, count(*) AS views, count(DISTINCT visitor) AS visitors, round(count(*)::numeric / count(DISTINCT visitor), 2) AS per_visitor FROM pageviews WHERE agent NOT ILIKE '%bot%' GROUP BY 1 ORDER BY 1
-- day | views | visitors | per_visitor
-- 2024-05-06 | 5 | 3 | 1.67
-- 2024-05-07 | 3 | 2 | 1.5
-- 2024-05-13 | 1 | 1 | 1.0
;
-- As in PostgreSQL and DuckDB
SELECT rtrim(path, '/') AS page, count(*) AS views, avg(duration_ms)::int AS ms, percentile_disc(0.9) WITHIN GROUP (ORDER BY duration_ms) AS p90 FROM pageviews WHERE status = 200 GROUP BY 1 ORDER BY views DESC, page
-- page | views | ms | p90
--  | 3 | 233 | 320
-- /blog/hello | 1 | 1200 | 1200
-- /products | 1 | 150 | 150
-- /products/7 | 1 | 95 | 95
-- /products/8 | 1 | 210 | 210
-- /robots.txt | 1 | 5 | 5
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT CASE WHEN referrer IS NULL THEN 'direct' WHEN referrer LIKE '%google.%' THEN 'search' WHEN referrer LIKE '%//t.co/%' OR referrer LIKE '%facebook%' THEN 'social' WHEN referrer LIKE '%utm_medium=email%' THEN 'email' ELSE 'other' END AS channel, count(*) AS visits FROM pageviews GROUP BY channel ORDER BY visits DESC, channel
-- channel | visits
-- direct | 5
-- search | 2
-- email | 1
-- other | 1
-- social | 1
;
-- As in PostgreSQL
SELECT regexp_replace(substring(referrer FROM '^https?://([^/]+)'), '^www\.', '') AS domain, count(*) AS n FROM pageviews WHERE referrer IS NOT NULL GROUP BY 1 ORDER BY n DESC, domain
-- domain | n
-- google.com | 1
-- google.de | 1
-- news.ycombinator.com | 1
-- shop.test | 1
-- t.co | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT CASE WHEN agent ~* 'bot|crawler|spider' THEN 'bot' WHEN agent ~ 'iPhone|iPad' THEN 'ios' WHEN agent ~ 'Android' THEN 'android' WHEN agent ~ 'Windows' THEN 'windows' WHEN agent ~ 'Linux' THEN 'linux' ELSE 'other' END AS os, count(DISTINCT visitor) AS visitors FROM pageviews GROUP BY 1 ORDER BY 2 DESC, 1
-- os | visitors
-- windows | 2
-- bot | 1
-- ios | 1
-- linux | 1
;
-- As in PostgreSQL and DataFusion
SELECT coalesce((regexp_match(agent, '(Chrome|Firefox|Safari)/(\d+)'))[1], 'other') AS browser, (regexp_match(agent, '(Chrome|Firefox|Safari)/(\d+)'))[2]::int AS version, count(*) AS n FROM pageviews GROUP BY 1, 2 ORDER BY n DESC, browser, version
-- browser | version | n
-- Safari | 604 | 4
-- Chrome | 123 | 2
-- Chrome | 124 | 2
-- Firefox | 125 | 1
-- other | NULL | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT visitor, first_value(path) OVER w AS landing, last_value(path) OVER w AS exit, count(*) OVER w AS pages FROM pageviews WINDOW w AS (PARTITION BY visitor, ts::date ORDER BY ts ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) ORDER BY visitor, landing, exit
-- visitor | landing | exit | pages
-- bot | /robots.txt | /robots.txt | 1
-- v1 | / | / | 1
-- v1 | / | /products/7 | 3
-- v1 | / | /products/7 | 3
-- v1 | / | /products/7 | 3
-- v2 | /blog/hello | /blog/hello | 1
-- v3 | / | / | 1
-- v3 | /missing | /missing | 1
-- v4 | /products/8 | /products/8/ | 2
-- v4 | /products/8 | /products/8/ | 2
;
-- As in DuckDB and DataFusion
SELECT count(*) FILTER (WHERE pages = 1)::float / count(*) AS bounce_rate, avg(pages) AS pages_per_session FROM (SELECT visitor, ts::date, count(*) AS pages FROM pageviews WHERE agent NOT LIKE '%bot%' GROUP BY 1, 2) s
-- bounce_rate | pages_per_session
-- 0.6666667 | 1.5
;
-- As in DuckDB
SELECT status / 100 * 100 AS class, count(*) AS n, round(100.0 * count(*) / sum(count(*)) OVER (), 1) AS pct FROM pageviews GROUP BY 1 ORDER BY 1
-- class | n | pct
-- 200.0 | 8 | 80.0
-- 404.0 | 1 | 10.0
-- 500.0 | 1 | 10.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT split_part(path, '/', 2) AS section, count(*) AS views FROM pageviews WHERE path <> '/' GROUP BY 1 HAVING count(*) > 0 ORDER BY 2 DESC, 1
-- section | views
-- products | 4
-- blog | 1
-- missing | 1
-- robots.txt | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT day, visitors, sum(visitors) OVER (ORDER BY day ROWS 6 PRECEDING) AS week, new_visitors FROM (
  SELECT ts::date AS day, count(DISTINCT visitor) AS visitors, count(DISTINCT visitor) FILTER (WHERE ts::date = first_day) AS new_visitors FROM (SELECT *, min(ts::date) OVER (PARTITION BY visitor) AS first_day FROM pageviews) p GROUP BY ts::date) d ORDER BY day
-- day | visitors | week | new_visitors
-- 2024-05-06 | 3 | 3 | 3
-- 2024-05-07 | 2 | 5 | 1
-- 2024-05-13 | 2 | 7 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT count(DISTINCT visitor) AS mau, (SELECT avg(n) FROM (SELECT count(DISTINCT visitor) AS n FROM pageviews GROUP BY ts::date) d) AS dau FROM pageviews WHERE ts >= date_trunc('month', DATE '2024-05-13') AND ts < date_trunc('month', DATE '2024-05-13') + INTERVAL '1 month'
-- mau | dau
-- 5 | 2.3333333333333335
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT extract(hour FROM ts) AS hour, count(*) AS n, repeat('*', count(*)::int) AS chart FROM pageviews GROUP BY 1 ORDER BY 1
-- hour | n | chart
-- 0 | 1 | *
-- 7 | 2 | **
-- 8 | 3 | ***
-- 9 | 1 | *
-- 10 | 2 | **
-- 23 | 1 | *
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.path AS from_page, b.path AS to_page, count(*) AS n FROM (SELECT *, row_number() OVER (PARTITION BY visitor ORDER BY ts) AS nr FROM pageviews) a JOIN (SELECT *, row_number() OVER (PARTITION BY visitor ORDER BY ts) AS nr FROM pageviews) b ON a.visitor = b.visitor AND b.nr = a.nr + 1 GROUP BY 1, 2 ORDER BY n DESC, 1, 2
-- from_page | to_page | n
-- / | /missing | 1
-- / | /products | 1
-- /products | /products/7 | 1
-- /products/7 | / | 1
-- /products/8 | /products/8/ | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT visitor, path, coalesce(least(extract(epoch FROM lead(ts) OVER (PARTITION BY visitor ORDER BY ts) - ts), 1800), 0) AS seconds FROM pageviews ORDER BY visitor, ts
-- visitor | path | seconds
-- bot | /robots.txt | 1800.0
-- v1 | / | 40.0
-- v1 | /products | 90.0
-- v1 | /products/7 | 1800.0
-- v1 | / | 1800.0
-- v2 | /blog/hello | 1800.0
-- v3 | / | 50.0
-- v3 | /missing | 1800.0
-- v4 | /products/8 | 1200.0
-- v4 | /products/8/ | 1800.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT path, count(*) FILTER (WHERE duration_ms <= 100) AS fast, count(*) FILTER (WHERE duration_ms BETWEEN 101 AND 400) AS ok, count(*) FILTER (WHERE duration_ms > 400) AS slow, round((count(*) FILTER (WHERE duration_ms <= 100) + count(*) FILTER (WHERE duration_ms BETWEEN 101 AND 400) / 2.0) / count(*), 2) AS apdex FROM pageviews GROUP BY path ORDER BY path
-- path | fast | ok | slow | apdex
-- / | 1 | 2 | 0 | 0.67
-- /blog/hello | 0 | 0 | 1 | 0.0
-- /missing | 1 | 0 | 0 | 1.0
-- /products | 0 | 1 | 0 | 0.5
-- /products/7 | 1 | 0 | 0 | 1.0
-- /products/8 | 0 | 1 | 0 | 0.5
-- /products/8/ | 0 | 1 | 0 | 0.5
-- /robots.txt | 1 | 0 | 0 | 1.0
;
-- As in PostgreSQL and DuckDB
SELECT visitor, max(ts) - min(ts) AS active, array_agg(path ORDER BY ts) AS paths FROM pageviews GROUP BY visitor HAVING count(*) > 1 ORDER BY visitor
-- visitor | active | paths
-- v1 | 6 days 23:00:00 | [/, /products, /products/7, /]
-- v3 | 00:00:50 | [/, /missing]
-- v4 | 00:20:00 | [/products/8, /products/8/]
;
-- As in PostgreSQL and DuckDB
SELECT string_agg(DISTINCT split_part(kv, '=', 1), ',' ORDER BY split_part(kv, '=', 1)) AS parameters FROM pageviews, unnest(string_to_array(split_part(referrer, '?', 2), '&')) AS u(kv) WHERE referrer LIKE '%?%'
-- parameters
-- q,utm_medium
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH ordered AS (SELECT visitor, ts, path, sum(CASE WHEN path = '/' THEN 1 ELSE 0 END) OVER (PARTITION BY visitor ORDER BY ts) AS visit FROM pageviews) SELECT visitor, visit, string_agg(path, ' -> ' ORDER BY ts) AS journey FROM ordered WHERE visit > 0 GROUP BY visitor, visit ORDER BY visitor, visit
-- visitor | visit | journey
-- v1 | 1 | / -> /products -> /products/7
-- v1 | 2 | /
-- v3 | 1 | / -> /missing
