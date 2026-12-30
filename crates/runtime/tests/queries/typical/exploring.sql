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
