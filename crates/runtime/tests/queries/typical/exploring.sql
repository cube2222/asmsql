-- As in DuckDB
SELECT column_name, column_type, min, max, count, null_percentage FROM (SUMMARIZE orders)
-- column_name | column_type | min | max | count | null_percentage
-- id | INTEGER | 101 | 110 | 10 | 0.00
-- user_id | INTEGER | 1 | 9 | 10 | 0.00
-- ordered_at | TIMESTAMP | 2024-01-05 10:00:00 | 2024-05-02 18:45:00 | 10 | 0.00
-- status | VARCHAR | cancelled | refunded | 10 | 0.00
-- amount | DECIMAL(10,2) | 5.00 | 250.00 | 10 | 10.00
;
-- As in DuckDB
SELECT column_name, min, max FROM (SUMMARIZE SELECT o.amount, u.country, u.signed_up FROM orders o JOIN users u ON u.id = o.user_id WHERE o.status = 'paid') ORDER BY column_name
-- column_name | min | max
-- amount | 12.25 | 250.00
-- country | DE | US
-- signed_up | 2024-01-03 | 2024-02-11
;
-- As in DuckDB
SELECT column_name, null_percentage FROM (SUMMARIZE employees) WHERE null_percentage > 0
-- column_name | null_percentage
-- manager_id | 12.50
;
-- As in DuckDB
SELECT department, max(salary, 2) AS best_paid, arg_max(name, salary, 2) AS who FROM employees GROUP BY department ORDER BY department
-- department | best_paid | who
-- board | [300000] | [Zoe]
-- sales | [150000, 90000] | [Yan, Will]
-- tech | [180000, 140000] | [Xia, Uma]
;
-- As in DuckDB
SELECT p.category, arg_max(p.name, i.quantity * i.price, 3) AS top_products FROM items i JOIN products p ON p.id = i.product_id GROUP BY p.category ORDER BY p.category
-- category | top_products
-- kitchen | [Tea Towel, Red Mug, Red Mug]
-- office | [Desk Lamp, Desk Lamp, Desk Lamp]
;
-- As in DuckDB
SELECT symbol, min(low, 3) AS lowest, max(high, 1)[1] AS highest FROM prices GROUP BY symbol ORDER BY symbol
-- symbol | lowest | highest
-- ACME | [99.00, 100.00, 101.00] | 110.00
-- BOLT | [18.00, 18.00, 19.00] | 22.00
;
-- As in DuckDB
SELECT status, unnest(arg_max(id, amount, 2)) AS order_id FROM orders GROUP BY status ORDER BY status, order_id
-- status | order_id
-- cancelled | 106
-- paid | 102
-- paid | 104
-- refunded | 103
;
-- As in DuckDB
SELECT max(duration_ms, 3) FILTER (WHERE status = 200) AS slowest_ok, min(duration_ms, 2) AS fastest FROM pageviews
-- slowest_ok | fastest
-- [1200, 320, 300] | [5, 15]
;
-- As in DuckDB
SELECT count(*) AS n FROM pageviews USING SAMPLE 5 ROWS
-- n
-- 5
;
-- As in DuckDB
SELECT count(*) AS n, count(DISTINCT id) AS different FROM (SELECT * FROM logs USING SAMPLE reservoir(3 ROWS) REPEATABLE (42))
-- n | different
-- 3 | 3
;
-- As in DuckDB
SELECT count(*) AS n FROM orders o JOIN users u ON u.id = o.user_id USING SAMPLE 100%
-- n
-- 9
;
-- As in PostgreSQL
SELECT id, event FROM events WHERE url LIKE ANY (ARRAY['%/checkout%', '%/cart%']) OR event LIKE ANY (ARRAY['pur%', 'sign%']) ORDER BY id
-- id | event
-- 2 | cart
-- 3 | purchase
-- 6 | cart
-- 9 | purchase
-- 12 | cart
-- 13 | purchase
;
-- As in PostgreSQL
SELECT path, count(*) AS n FROM pageviews WHERE path NOT LIKE ALL (ARRAY['/blog%', '/robots%', '/missing']) GROUP BY path ORDER BY n DESC, path
-- path | n
-- / | 3
-- /products | 1
-- /products/7 | 1
-- /products/8 | 1
-- /products/8/ | 1
;
-- As in PostgreSQL
SELECT id, email FROM contacts WHERE email ILIKE ANY (ARRAY['%@example.%', '%.org']) ORDER BY id
-- id | email
-- 1 | ANN@example.com
-- 2 | ann@example.com
-- 3 | bob@example.com
-- 4 | bob@example.com
;
-- As in PostgreSQL
SELECT name, salary FROM employees ORDER BY salary DESC FETCH FIRST 3 ROWS WITH TIES
-- name | salary
-- Zoe | 300000
-- Xia | 180000
-- Yan | 150000
;
-- As in PostgreSQL
SELECT string_agg(country, ', ' ORDER BY country) AS most_users FROM (SELECT country FROM users GROUP BY country ORDER BY count(*) DESC FETCH FIRST 1 ROW WITH TIES) AS t
-- most_users
-- DE, PL, US
;
-- As in DuckDB
SELECT id, left(line, 40) AS line FROM logs WHERE line GLOB '*[EW][A-Z]*[0-9]' OR line GLOB '????-*' ORDER BY id LIMIT 4
-- id | line
-- 1 | 10.0.0.1 - - [01/Mar/2024:10:00:01 +0000
-- 3 | 10.0.0.1 - - [01/Mar/2024:10:01:00 +0000
-- 5 | 2024-03-01T12:00:00Z ERROR db: connectio
-- 6 | 2024-03-01T12:00:05Z INFO web: started
;
-- As in DuckDB
SELECT count(*) AS n FROM pageviews WHERE path GLOB '/products/[0-9]'
-- n
-- 2
;
-- As in DuckDB
SELECT cust_no, try(replace(replace(balance, '.', ''), ',', '.')::DECIMAL(10, 2)) AS balance, try(strptime(created, '%d.%m.%Y')::DATE) AS created FROM legacy ORDER BY cust_no
-- cust_no | balance | created
-- 000123 | 1234.50 | 2019-12-31
-- 000124 | -17.00 | 2020-02-01
-- 000125 | 0.00 | 2021-06-15
-- 000127 | 12.50 | NULL
-- A00126 | NULL | 2020-02-29
;
-- As in DuckDB
SELECT a.symbol, a.day, a.close, b.close AS other FROM (SELECT * FROM prices WHERE symbol = 'ACME' ORDER BY day) a POSITIONAL JOIN (SELECT * FROM prices WHERE symbol = 'BOLT' ORDER BY day) b
-- symbol | day | close | other
-- ACME | 2024-01-02 | 104.00 | 20.50
-- ACME | 2024-01-03 | 101.00 | 18.25
-- ACME | 2024-01-04 | 109.50 | 19.00
-- ACME | 2024-01-05 | 103.00 | 21.75
-- ACME | 2024-01-08 | 107.25 | NULL
-- ACME | 2024-01-09 | 107.25 | NULL
;
-- As in DuckDB
SELECT sum(volume::HUGEINT * 1000000000000000) AS total FROM prices
-- total
-- 35000000000000000000
;
-- As in PostgreSQL and DuckDB
SELECT id, name FROM products WHERE string_to_array(tags, ',') && ARRAY['gift', 'desk'] ORDER BY id
-- id | name
-- 7 | Red Mug
-- 8 | Desk Lamp
-- 11 | Old Clock
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, title FROM articles WHERE string_to_array(topics, ',') @> ARRAY['cleaning'] ORDER BY id
-- id | title
-- 1 | How to clean a mug
-- 3 | Clean code, clean desk
;
-- As in PostgreSQL
SELECT format('%s paid %s', u.name, coalesce(o.amount::text, 'nothing')) AS line FROM orders o JOIN users u ON u.id = o.user_id WHERE o.status = 'paid' ORDER BY o.id
-- line
-- Ann Lee paid 25.00
-- Ann Lee paid 99.90
-- Bob Stone paid 250.00
-- Cid paid 12.25
-- Ann Lee paid 45.10
-- Dora Mae Fox paid 45.10
;
-- As in DuckDB
SELECT printf('%-10s|%8d', department, sum(salary)::BIGINT) AS line FROM employees GROUP BY department ORDER BY department
-- line
-- board     |  300000
-- sales     |  330000
-- tech      |  535000
;
-- As in DuckDB
SELECT format('{:,} rows, {:.1f} on average', count(*), avg(duration_ms)) AS summary FROM pageviews
-- summary
-- 10 rows, 256.5 on average
;
-- As in DuckDB
SELECT cust_no, strip_accents(cust_name) AS name FROM legacy ORDER BY cust_no
-- cust_no | name
-- 000123 | MULLER, Hans
-- 000124 | smith, john
-- 000125 | O'NEIL, Pat
-- 000127 | NULL
-- A00126 | kowalska, ewa
;
-- As in PostgreSQL
SELECT user_id, started, started + make_interval(months => 3) AS next_invoice FROM subscriptions ORDER BY user_id, started LIMIT 4
-- user_id | started | next_invoice
-- 1 | 2024-01-01 | 2024-04-01
-- 1 | 2024-03-01 | 2024-06-01
-- 2 | 2024-01-15 | 2024-04-15
-- 2 | 2024-02-05 | 2024-05-05
;
-- As in DuckDB
SELECT id, left(sha1(email), 10) AS anonymous FROM users ORDER BY id LIMIT 3
-- id | anonymous
-- 1 | 85e20fa15f
-- 2 | d5f689ff22
-- 3 | 46c90f593b
;
-- As in DuckDB and DataFusion
SELECT id, amount, median(amount) OVER (ORDER BY ordered_at, id ROWS 2 PRECEDING) AS usual FROM orders ORDER BY ordered_at, id
-- id | amount | usual
-- 101 | 25.00 | 25.0
-- 102 | 99.90 | 62.45
-- 103 | 15.50 | 25.0
-- 104 | 250.00 | 99.9
-- 105 | 12.25 | 15.5
-- 106 | 80.00 | 80.0
-- 107 | 45.10 | 45.1
-- 108 | 45.10 | 45.1
-- 109 | NULL | 45.1
-- 110 | 5.00 | 25.05
;
-- As in DuckDB and DataFusion
SELECT ordered_at::DATE AS day, count(DISTINCT user_id) OVER (ORDER BY ordered_at::DATE RANGE BETWEEN INTERVAL '7 days' PRECEDING AND CURRENT ROW) AS active FROM orders ORDER BY day, id
-- day | active
-- 2024-01-05 | 1
-- 2024-01-20 | 1
-- 2024-01-31 | 1
-- 2024-02-02 | 1
-- 2024-02-14 | 1
-- 2024-03-01 | 1
-- 2024-03-15 | 2
-- 2024-03-15 | 2
-- 2024-05-01 | 1
-- 2024-05-02 | 2
;
-- As in DuckDB
SELECT histogram(status) AS orders, histogram(amount > 50) AS large FROM orders
-- orders | large
-- {cancelled=1, paid=7, pending=1, refunded=1} | {false=6, true=3}
;
-- As in DuckDB
SELECT user_id, histogram(status) AS orders FROM orders GROUP BY user_id ORDER BY user_id
-- user_id | orders
-- 1 | {paid=3}
-- 2 | {paid=1, refunded=1}
-- 3 | {cancelled=1, paid=1}
-- 4 | {paid=1, pending=1}
-- 9 | {paid=1}
;
-- As in DuckDB
SELECT approx_top_k(status, 1) AS usual, round(entropy(status), 3) AS bits, round(skewness(amount), 3) AS skew, round(kurtosis(amount), 3) AS tails FROM orders
-- usual | bits | skew | tails
-- [paid] | 1.357 | 2.122 | 4.951
