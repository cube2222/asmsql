-- As in PostgreSQL, DuckDB and DataFusion
SELECT u.name, count(o.id) AS orders, coalesce(sum(o.amount), 0) AS spent, max(o.ordered_at)::date AS last_order, CASE WHEN count(o.id) = 0 THEN 'never' WHEN count(o.id) = 1 THEN 'once' ELSE 'repeat' END AS kind FROM users u LEFT JOIN orders o ON o.user_id = u.id AND o.status = 'paid' GROUP BY u.id, u.name ORDER BY spent DESC, u.name
-- name | orders | spent | last_order | kind
-- Bob Stone | 1 | 250.00 | 2024-02-02 | once
-- Ann Lee | 3 | 170.00 | 2024-03-15 | repeat
-- Dora Mae Fox | 1 | 45.10 | 2024-03-15 | once
-- Cid | 1 | 12.25 | 2024-02-14 | once
-- Eve | 0 | 0.00 | NULL | never
-- Finn O'Hara | 0 | 0.00 | NULL | never
-- Gus | 0 | 0.00 | NULL | never
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH rfm AS (SELECT user_id, DATE '2024-06-01' - max(ordered_at)::date AS recency, count(*) AS frequency, sum(amount) AS monetary FROM orders WHERE status = 'paid' GROUP BY user_id)
SELECT *, ntile(3) OVER (ORDER BY recency DESC, user_id) AS r, ntile(3) OVER (ORDER BY frequency, user_id) AS f, ntile(3) OVER (ORDER BY monetary, user_id) AS m FROM rfm ORDER BY user_id
-- user_id | recency | frequency | monetary | r | f | m
-- 1 | 78 | 3 | 170.00 | 2 | 3 | 2
-- 2 | 120 | 1 | 250.00 | 1 | 1 | 3
-- 3 | 108 | 1 | 12.25 | 1 | 1 | 1
-- 4 | 78 | 1 | 45.10 | 2 | 2 | 2
-- 9 | 30 | 1 | 5.00 | 3 | 2 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT p1.name AS one, p2.name AS other, count(*) AS together FROM items a JOIN items b ON a.order_id = b.order_id AND a.product_id < b.product_id JOIN products p1 ON p1.id = a.product_id JOIN products p2 ON p2.id = b.product_id GROUP BY 1, 2 ORDER BY together DESC, one, other
-- one | other | together
-- Red Mug | Desk Lamp | 1
-- Red Mug | Notebook A5 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT p.* FROM products p WHERE NOT EXISTS (SELECT * FROM items i WHERE i.product_id = p.id)
-- id | name | category | price | tags
-- 11 | Old Clock | decor | 120.00 | clock,gift
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT name, price, price - avg(price) OVER (PARTITION BY category) AS vs_category, price > (SELECT avg(price) FROM products) AS above_average FROM products ORDER BY name
-- name | price | vs_category | above_average
-- Desk Lamp | 49.90 | 18.825 | true
-- Notebook A5 | 12.25 | -18.825 | false
-- Old Clock | 120.00 | 0.0 | true
-- Red Mug | 25.00 | 2.5 | false
-- Tea Towel | 20.00 | -2.5 | false
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT category, name, price, round(price / sum(price) OVER (PARTITION BY category) * 100, 1) || '%' AS share FROM products ORDER BY category, price DESC
-- category | name | price | share
-- decor | Old Clock | 120.00 | 100.0%
-- kitchen | Red Mug | 25.00 | 55.6%
-- kitchen | Tea Towel | 20.00 | 44.4%
-- office | Desk Lamp | 49.90 | 80.3%
-- office | Notebook A5 | 12.25 | 19.7%
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT u.name FROM users u WHERE u.id IN (SELECT user_id FROM orders WHERE amount > 50) AND u.id NOT IN (SELECT user_id FROM orders WHERE status = 'cancelled') ORDER BY 1
-- name
-- Ann Lee
-- Bob Stone
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT u.name FROM users u JOIN orders o ON o.user_id = u.id JOIN items i ON i.order_id = o.id GROUP BY u.id, u.name HAVING count(DISTINCT i.product_id) = (SELECT count(DISTINCT product_id) FROM items WHERE order_id = 107)
-- name
-- Bob Stone
-- Cid
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT country, count(*) AS users, count(*) FILTER (WHERE plan <> 'free') AS paying, round(count(*) FILTER (WHERE plan <> 'free')::numeric / count(*), 3) AS rate, string_agg(DISTINCT plan, '/' ORDER BY plan) AS plans FROM users GROUP BY country ORDER BY users DESC, country NULLS LAST
-- country | users | paying | rate | plans
-- DE | 2 | 1 | 0.5 | free/pro
-- PL | 2 | 1 | 0.5 | free/team
-- US | 2 | 2 | 1.0 | pro
-- NULL | 1 | 0 | 0.0 | free
;
-- As in DuckDB
SELECT date_trunc('month', started) AS month, sum(mrr) AS new_mrr, (SELECT coalesce(sum(mrr), 0) FROM subscriptions c WHERE date_trunc('month', c.ended) = date_trunc('month', s.started)) AS churned FROM subscriptions s GROUP BY date_trunc('month', started) ORDER BY month
-- month | new_mrr | churned
-- 2024-01-01 00:00:00 | 20.00 | 0.00
-- 2024-02-01 00:00:00 | 55.00 | 20.00
-- 2024-03-01 00:00:00 | 20.00 | 10.00
;
-- As in PostgreSQL and DuckDB
SELECT user_id, sum((least(coalesce(ended, DATE '2024-06-01'), DATE '2024-06-01') - started) * mrr / 30) AS lifetime FROM subscriptions GROUP BY user_id ORDER BY user_id
-- user_id | lifetime
-- 1 | 81.33333333333334
-- 2 | 36.666666666666664
-- 3 | 121.0
-- 4 | 1.6666666666666667
;
-- As in PostgreSQL
SELECT id, amount, to_char(amount, 'FM999,990.00') AS shown, ordered_at::text AS ts, to_char(ordered_at, 'DD.MM.YYYY HH24:MI') AS local FROM orders ORDER BY id
-- id | amount | shown | ts | local
-- 101 | 25.00 | 25.00 | 2024-01-05 10:00:00 | 05.01.2024 10:00
-- 102 | 99.90 | 99.90 | 2024-01-20 11:30:00 | 20.01.2024 11:30
-- 103 | 15.50 | 15.50 | 2024-01-31 23:59:00 | 31.01.2024 23:59
-- 104 | 250.00 | 250.00 | 2024-02-02 08:00:00 | 02.02.2024 08:00
-- 105 | 12.25 | 12.25 | 2024-02-14 12:00:00 | 14.02.2024 12:00
-- 106 | 80.00 | 80.00 | 2024-03-01 12:00:00 | 01.03.2024 12:00
-- 107 | 45.10 | 45.10 | 2024-03-15 09:00:00 | 15.03.2024 09:00
-- 108 | 45.10 | 45.10 | 2024-03-15 10:00:00 | 15.03.2024 10:00
-- 109 | NULL | NULL | 2024-05-01 00:00:00 | 01.05.2024 00:00
-- 110 | 5.00 | 5.00 | 2024-05-02 18:45:00 | 02.05.2024 18:45
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT 'Order #' || id || ' (' || status || '): ' || coalesce(amount::text, 'n/a') AS label FROM orders ORDER BY id LIMIT 4
-- label
-- Order #101 (paid): 25.00
-- Order #102 (paid): 99.90
-- Order #103 (refunded): 15.50
-- Order #104 (paid): 250.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, status, CASE status WHEN 'paid' THEN 1 WHEN 'pending' THEN 2 ELSE 3 END AS sort FROM orders ORDER BY sort, amount DESC NULLS LAST, id LIMIT 5 OFFSET 2
-- id | status | sort
-- 107 | paid | 1
-- 108 | paid | 1
-- 101 | paid | 1
-- 105 | paid | 1
-- 110 | paid | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT status, count(*) AS n, grouping(status) AS is_total FROM orders GROUP BY ROLLUP (status) ORDER BY is_total, n DESC, status
-- status | n | is_total
-- paid | 7 | 0
-- cancelled | 1 | 0
-- pending | 1 | 0
-- refunded | 1 | 0
-- NULL | 10 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT count(*) AS n, count(*) FILTER (WHERE amount >= 50) AS large, sum(amount) FILTER (WHERE status = 'paid') / nullif(count(DISTINCT user_id) FILTER (WHERE status = 'paid'), 0) AS per_buyer, min(ordered_at)::date || ' to ' || max(ordered_at)::date AS period FROM orders
-- n | large | per_buyer | period
-- 10 | 3 | 96.47 | 2024-01-05 to 2024-05-02
;
-- As in DuckDB
SELECT r.sensor, r.ts, r.value, p.value AS other FROM readings r ASOF JOIN (SELECT ts, value FROM readings WHERE sensor = 'a' AND value IS NOT NULL) p ON r.ts >= p.ts WHERE r.sensor = 'b' ORDER BY r.ts
-- sensor | ts | value | other
-- b | 2024-06-01 00:05:00 | 20.5 | 10.0
-- b | 2024-06-01 00:15:00 | 20.5 | 11.5
-- b | 2024-06-01 00:45:00 | 99.0 | 11.5
-- b | 2024-06-01 01:05:00 | 21.0 | 13.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT (SELECT count(*) FROM users) AS users, (SELECT count(*) FROM orders) AS orders, (SELECT sum(amount) FROM orders WHERE status = 'paid') AS revenue, (SELECT name FROM products ORDER BY price DESC LIMIT 1) AS dearest
-- users | orders | revenue | dearest
-- 7 | 10 | 482.35 | Old Clock
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH totals AS (SELECT user_id, sum(amount) AS total FROM orders WHERE status = 'paid' GROUP BY user_id) SELECT u.name, t.total, t.total > avg(t.total) OVER () AS above FROM totals t JOIN users u ON u.id = t.user_id WHERE t.total > (SELECT 0.5 * avg(total) FROM totals) ORDER BY t.total DESC
-- name | total | above
-- Bob Stone | 250.00 | true
-- Ann Lee | 170.00 | false
;
-- As in PostgreSQL and DuckDB
SELECT user_id, array_agg(DISTINCT status ORDER BY status) AS statuses, array_to_string(array_agg(id ORDER BY id), ',') AS ids, cardinality(array_agg(id)) AS n FROM orders GROUP BY user_id ORDER BY user_id
-- user_id | statuses | ids | n
-- 1 | [paid] | 101,102,107 | 3
-- 2 | [paid, refunded] | 103,104 | 2
-- 3 | [cancelled, paid] | 105,106 | 2
-- 4 | [paid, pending] | 108,109 | 2
-- 9 | [paid] | 110 | 1
;
-- As in PostgreSQL and DuckDB
SELECT id, string_agg(event, ' > ') OVER (PARTITION BY user_id ORDER BY ts ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS last_three FROM events ORDER BY id
-- id | last_three
-- 1 | view
-- 2 | view > cart
-- 3 | view > cart > purchase
-- 4 | cart > purchase > view
-- 5 | view
-- 6 | view > cart
-- 7 | view
-- 8 | view > view
-- 9 | view > view > purchase
-- 10 | view
-- 11 | view > view
-- 12 | view > view > cart
-- 13 | view > cart > purchase
-- 14 | view
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT x.id, x.amount FROM orders x WHERE x.amount > ALL (SELECT amount FROM orders y WHERE y.user_id = x.user_id AND y.id <> x.id AND y.amount IS NOT NULL) ORDER BY x.id
-- id | amount
-- 102 | 99.90
-- 104 | 250.00
-- 106 | 80.00
-- 108 | 45.10
-- 110 | 5.00
;
-- As in DuckDB and DataFusion
SELECT * EXCLUDE (email), upper(country) AS code FROM users ORDER BY ALL LIMIT 3
-- id | name | country | signed_up | plan | referrer_id | code
-- 1 | Ann Lee | PL | 2024-01-03 | free | NULL | PL
-- 2 | Bob Stone | US | 2024-01-15 | pro | 1 | US
-- 3 | Cid | US | 2024-02-01 | pro | 1 | US
;
-- As in PostgreSQL and DuckDB
SELECT u.name, sum(o.amount) FROM users AS u, orders AS o WHERE u.id = o.user_id AND o.status = 'paid' GROUP BY u.name ORDER BY 2 DESC, 1 FETCH FIRST 2 ROWS ONLY
-- name | sum(o.amount)
-- Bob Stone | 250.00
-- Ann Lee | 170.00
;
-- As in PostgreSQL
SELECT generate_series(1, 3) AS n, chr(64 + generate_series(1, 3)) AS letter
-- n | letter
-- 1 | A
-- 2 | B
-- 3 | C
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT i, CASE WHEN i % 15 = 0 THEN 'FizzBuzz' WHEN i % 3 = 0 THEN 'Fizz' WHEN i % 5 = 0 THEN 'Buzz' ELSE i::text END AS f FROM generate_series(1, 15) AS s(i) ORDER BY i
-- i | f
-- 1 | 1
-- 2 | 2
-- 3 | Fizz
-- 4 | 4
-- 5 | Buzz
-- 6 | Fizz
-- 7 | 7
-- 8 | 8
-- 9 | Fizz
-- 10 | Buzz
-- 11 | 11
-- 12 | Fizz
-- 13 | 13
-- 14 | 14
-- 15 | FizzBuzz
