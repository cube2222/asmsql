-- As in PostgreSQL, DuckDB and DataFusion
SELECT count(*) AS total, count(email) AS with_email, count(*) - count(email) AS missing_email, count(DISTINCT lower(email)) AS different, round(100.0 * count(email) / count(*), 1) AS pct FROM contacts
-- total | with_email | missing_email | different | pct
-- 6 | 5 | 1 | 3 | 83.3
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT 'orders.user_id' AS test, count(*) AS failures FROM orders o LEFT JOIN users u ON u.id = o.user_id WHERE u.id IS NULL
UNION ALL SELECT 'orders.amount not null', count(*) FROM orders WHERE amount IS NULL
UNION ALL SELECT 'orders.status accepted', count(*) FROM orders WHERE status NOT IN ('paid', 'refunded', 'cancelled')
UNION ALL SELECT 'users.id unique', count(*) FROM (SELECT id FROM users GROUP BY id HAVING count(*) > 1) d ORDER BY test
-- test | failures
-- orders.amount not null | 1
-- orders.status accepted | 1
-- orders.user_id | 1
-- users.id unique | 0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT o.id, o.amount, sum(i.quantity * i.price) AS from_items, o.amount - sum(i.quantity * i.price) AS difference FROM orders o LEFT JOIN items i ON i.order_id = o.id GROUP BY o.id, o.amount HAVING o.amount IS DISTINCT FROM sum(i.quantity * i.price) ORDER BY o.id
-- id | amount | from_items | difference
-- 110 | 5.00 | NULL | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, email FROM contacts WHERE email IS NULL OR trim(email) !~ '^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$' ORDER BY id
-- id | email
-- 5 | not an email
-- 6 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
(SELECT id, name FROM users EXCEPT SELECT id, name FROM contacts) UNION ALL (SELECT id, name FROM contacts EXCEPT SELECT id, name FROM users) ORDER BY id, name
-- id | name
-- 2 | Bob Stone
-- 2 | ann lee
-- 3 | Bob  Stone
-- 3 | Cid
-- 4 | Bob Stone
-- 4 | Dora Mae Fox
-- 5 | Cid
-- 5 | Eve
-- 6 | Finn O'Hara
-- 6 | NULL
-- 7 | Gus
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT coalesce(a.id, b.id) AS id, CASE WHEN a.id IS NULL THEN 'added' WHEN b.id IS NULL THEN 'removed' WHEN a.name IS DISTINCT FROM b.name THEN 'changed' ELSE 'same' END AS what FROM users a FULL OUTER JOIN contacts b ON a.id = b.id ORDER BY 1
-- id | what
-- 1 | same
-- 2 | changed
-- 3 | changed
-- 4 | changed
-- 5 | changed
-- 6 | changed
-- 7 | removed
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT max(ordered_at) AS newest, max(ordered_at) < TIMESTAMP '2024-06-01' - INTERVAL '7 days' AS is_stale, count(*) FILTER (WHERE ordered_at::date = DATE '2024-03-15') AS on_day FROM orders
-- newest | is_stale | on_day
-- 2024-05-02 18:45:00 | true | 2
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sum(CASE WHEN name IS NULL OR name = '' THEN 1 ELSE 0 END) AS no_name, sum((phone IS NULL)::int) AS no_phone, bool_and(updated IS NOT NULL) AS all_dated, bool_or(email LIKE '% ') AS has_spaces FROM contacts
-- no_name | no_phone | all_dated | has_spaces
-- 1 | 1 | false | false
;
-- As in DuckDB and DataFusion
SELECT TRY_CAST(phone AS BIGINT) AS number, phone FROM contacts ORDER BY id
-- number | phone
-- NULL | +48 600-100-200
-- 48600100200 | 48600100200
-- NULL | NULL
-- NULL | (555) 010-9999
-- NULL | n/a
-- 123 | 123
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, CASE WHEN phone ~ '^[0-9]+$' THEN phone::bigint END AS number FROM contacts ORDER BY id
-- id | number
-- 1 | NULL
-- 2 | 48600100200
-- 3 | NULL
-- 4 | NULL
-- 5 | NULL
-- 6 | 123
