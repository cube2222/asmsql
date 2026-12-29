-- As in PostgreSQL, DuckDB and DataFusion
SELECT * FROM (SELECT o.*, row_number() OVER (PARTITION BY user_id ORDER BY ordered_at DESC) AS rn FROM orders o) t WHERE rn = 1 ORDER BY user_id
-- id | user_id | ordered_at | status | amount | rn
-- 107 | 1 | 2024-03-15 09:00:00 | paid | 45.10 | 1
-- 104 | 2 | 2024-02-02 08:00:00 | paid | 250.00 | 1
-- 106 | 3 | 2024-03-01 12:00:00 | cancelled | 80.00 | 1
-- 109 | 4 | 2024-05-01 00:00:00 | pending | NULL | 1
-- 110 | 9 | 2024-05-02 18:45:00 | paid | 5.00 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT DISTINCT ON (user_id) user_id, id, ordered_at, amount FROM orders ORDER BY user_id, ordered_at DESC
-- user_id | id | ordered_at | amount
-- 1 | 107 | 2024-03-15 09:00:00 | 45.10
-- 2 | 104 | 2024-02-02 08:00:00 | 250.00
-- 3 | 106 | 2024-03-01 12:00:00 | 80.00
-- 4 | 109 | 2024-05-01 00:00:00 | NULL
-- 9 | 110 | 2024-05-02 18:45:00 | 5.00
;
-- As in DuckDB and DataFusion
SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY user_id ORDER BY ordered_at DESC) = 1 ORDER BY user_id
-- id | user_id | ordered_at | status | amount
-- 107 | 1 | 2024-03-15 09:00:00 | paid | 45.10
-- 104 | 2 | 2024-02-02 08:00:00 | paid | 250.00
-- 106 | 3 | 2024-03-01 12:00:00 | cancelled | 80.00
-- 109 | 4 | 2024-05-01 00:00:00 | pending | NULL
-- 110 | 9 | 2024-05-02 18:45:00 | paid | 5.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT o.* FROM orders o JOIN (SELECT user_id, max(ordered_at) AS latest FROM orders GROUP BY user_id) m ON m.user_id = o.user_id AND m.latest = o.ordered_at ORDER BY o.user_id
-- id | user_id | ordered_at | status | amount
-- 107 | 1 | 2024-03-15 09:00:00 | paid | 45.10
-- 104 | 2 | 2024-02-02 08:00:00 | paid | 250.00
-- 106 | 3 | 2024-03-01 12:00:00 | cancelled | 80.00
-- 109 | 4 | 2024-05-01 00:00:00 | pending | NULL
-- 110 | 9 | 2024-05-02 18:45:00 | paid | 5.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT o.* FROM orders o LEFT JOIN orders later ON later.user_id = o.user_id AND later.ordered_at > o.ordered_at WHERE later.id IS NULL ORDER BY o.id
-- id | user_id | ordered_at | status | amount
-- 104 | 2 | 2024-02-02 08:00:00 | paid | 250.00
-- 106 | 3 | 2024-03-01 12:00:00 | cancelled | 80.00
-- 107 | 1 | 2024-03-15 09:00:00 | paid | 45.10
-- 109 | 4 | 2024-05-01 00:00:00 | pending | NULL
-- 110 | 9 | 2024-05-02 18:45:00 | paid | 5.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT * FROM orders o WHERE ordered_at = (SELECT max(ordered_at) FROM orders WHERE user_id = o.user_id) ORDER BY id
-- id | user_id | ordered_at | status | amount
-- 104 | 2 | 2024-02-02 08:00:00 | paid | 250.00
-- 106 | 3 | 2024-03-01 12:00:00 | cancelled | 80.00
-- 107 | 1 | 2024-03-15 09:00:00 | paid | 45.10
-- 109 | 4 | 2024-05-01 00:00:00 | pending | NULL
-- 110 | 9 | 2024-05-02 18:45:00 | paid | 5.00
;
-- As in PostgreSQL and DuckDB
SELECT u.name, l.id, l.amount FROM users u LEFT JOIN LATERAL (SELECT id, amount FROM orders WHERE user_id = u.id ORDER BY ordered_at DESC LIMIT 1) l ON true ORDER BY u.name
-- name | id | amount
-- Ann Lee | 107 | 45.10
-- Bob Stone | 104 | 250.00
-- Cid | 106 | 80.00
-- Dora Mae Fox | 109 | NULL
-- Eve | NULL | NULL
-- Finn O'Hara | NULL | NULL
-- Gus | NULL | NULL
;
-- As in PostgreSQL and DuckDB
SELECT u.name, l.id, l.amount FROM users u CROSS JOIN LATERAL (SELECT id, amount FROM orders WHERE user_id = u.id ORDER BY amount DESC NULLS LAST LIMIT 2) l ORDER BY u.name, l.id
-- name | id | amount
-- Ann Lee | 102 | 99.90
-- Ann Lee | 107 | 45.10
-- Bob Stone | 103 | 15.50
-- Bob Stone | 104 | 250.00
-- Cid | 105 | 12.25
-- Cid | 106 | 80.00
-- Dora Mae Fox | 108 | 45.10
-- Dora Mae Fox | 109 | NULL
;
-- As in DuckDB
SELECT user_id, arg_max(status, ordered_at) AS last_status, max(ordered_at) AS ts, (array_agg(amount ORDER BY ordered_at DESC))[1] AS last_amount FROM orders GROUP BY user_id ORDER BY user_id
-- user_id | last_status | ts | last_amount
-- 1 | paid | 2024-03-15 09:00:00 | 45.10
-- 2 | paid | 2024-02-02 08:00:00 | 250.00
-- 3 | cancelled | 2024-03-01 12:00:00 | 80.00
-- 4 | pending | 2024-05-01 00:00:00 | NULL
-- 9 | paid | 2024-05-02 18:45:00 | 5.00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT department, name, salary FROM (SELECT department, name, salary, dense_rank() OVER (PARTITION BY department ORDER BY salary DESC) AS r FROM employees) e WHERE r <= 2 ORDER BY department, salary DESC, name
-- department | name | salary
-- board | Zoe | 300000
-- sales | Yan | 150000
-- sales | Vic | 90000
-- sales | Will | 90000
-- tech | Xia | 180000
-- tech | Uma | 140000
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT max(salary) AS second FROM employees WHERE salary < (SELECT max(salary) FROM employees)
-- second
-- 180000
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT DISTINCT salary FROM employees ORDER BY salary DESC OFFSET 2 LIMIT 1
-- salary
-- 150000
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT (SELECT DISTINCT salary FROM employees ORDER BY salary DESC LIMIT 1 OFFSET 20) AS none_such
-- none_such
-- NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT * FROM (SELECT *, count(*) OVER (PARTITION BY user_id) AS orders_of_user, row_number() OVER (PARTITION BY user_id ORDER BY id) AS nth FROM orders) x WHERE nth = orders_of_user AND orders_of_user > 1 ORDER BY id
-- id | user_id | ordered_at | status | amount | orders_of_user | nth
-- 104 | 2 | 2024-02-02 08:00:00 | paid | 250.00 | 2 | 2
-- 106 | 3 | 2024-03-01 12:00:00 | cancelled | 80.00 | 2 | 2
-- 107 | 1 | 2024-03-15 09:00:00 | paid | 45.10 | 3 | 3
-- 109 | 4 | 2024-05-01 00:00:00 | pending | NULL | 2 | 2
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT department, first_value(name) OVER (PARTITION BY department ORDER BY salary DESC, id) AS top, name, salary - max(salary) OVER (PARTITION BY department) AS behind FROM employees ORDER BY department, id
-- department | top | name | behind
-- board | Zoe | Zoe | 0
-- sales | Yan | Yan | 0
-- sales | Yan | Will | -60000
-- sales | Yan | Vic | -60000
-- tech | Xia | Xia | 0
-- tech | Xia | Uma | -40000
-- tech | Xia | Tom | -60000
-- tech | Xia | Sue | -85000
