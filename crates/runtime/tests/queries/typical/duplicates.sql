-- As in PostgreSQL, DuckDB and DataFusion
SELECT email, count(*) AS n FROM contacts GROUP BY email HAVING count(*) > 1
-- email | n
-- bob@example.com | 2
;
-- As in PostgreSQL and DataFusion
WITH clean AS (SELECT id, regexp_replace(trim(name), '\s+', ' ', 'g') AS name, lower(trim(email)) AS email, regexp_replace(phone, '[^0-9]', '', 'g') AS digits, updated FROM contacts),
ranked AS (SELECT *, row_number() OVER (PARTITION BY email ORDER BY updated DESC NULLS LAST, id) AS rn, count(*) OVER (PARTITION BY email) AS copies FROM clean WHERE email LIKE '%@%')
SELECT id, initcap(name) AS name, email, nullif(digits, '') AS phone, copies FROM ranked WHERE rn = 1 ORDER BY email
-- id | name | email | phone | copies
-- 2 | Ann Lee | ann@example.com | 48600100200 | 2
-- 3 | Bob Stone | bob@example.com | NULL | 2
;
-- As in PostgreSQL
SELECT lower(trim(email)) AS email, max(initcap(trim(name))) AS name, max(nullif(phone, '')) AS phone, min(updated) AS first_seen, max(updated) AS last_seen, array_agg(id ORDER BY id) AS ids FROM contacts WHERE email IS NOT NULL GROUP BY 1 ORDER BY 1
-- email | name | phone | first_seen | last_seen | ids
-- ann@example.com | Ann Lee | 48600100200 | 2024-01-01 10:00:00 | 2024-02-01 10:00:00 | [1, 2]
-- bob@example.com | Bob Stone | (555) 010-9999 | 2024-01-05 09:00:00 | 2024-01-05 09:00:00 | [3, 4]
-- not an email | Cid | n/a | 2024-03-01 00:00:00 | 2024-03-01 00:00:00 | [5]
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.id, b.id AS copy_of FROM contacts a JOIN contacts b ON lower(trim(a.email)) = lower(trim(b.email)) AND b.id < a.id ORDER BY a.id
-- id | copy_of
-- 2 | 1
-- 4 | 3
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT * FROM contacts c WHERE id NOT IN (SELECT min(id) FROM contacts GROUP BY lower(trim(email))) ORDER BY id
-- id | name | email | phone | updated
-- 2 | ann lee | ann@example.com | 48600100200 | 2024-02-01 10:00:00
-- 4 | Bob Stone | bob@example.com | (555) 010-9999 | 2024-01-05 09:00:00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT DISTINCT ON (lower(trim(email))) id, name, email FROM contacts WHERE email IS NOT NULL ORDER BY lower(trim(email)), updated DESC, id DESC
-- id | name | email
-- 2 | ann lee | ann@example.com
-- 4 | Bob Stone | bob@example.com
-- 5 | Cid | not an email
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT md5(concat_ws('|', lower(trim(email)), coalesce(phone, ''))) AS key, count(*) AS n FROM contacts GROUP BY 1 ORDER BY n DESC, key LIMIT 2
-- key | n
-- 0ee6435382c21d5efaba3b2bc15f6bf2 | 1
-- 1257f520a7c76026aaed582508d133c0 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT least(a.name, b.name) AS one, greatest(a.name, b.name) AS other, count(*) AS n FROM employees a JOIN employees b ON a.manager_id = b.manager_id AND a.id <> b.id GROUP BY 1, 2 ORDER BY 1, 2
-- one | other | n
-- Tom | Uma | 2
-- Vic | Will | 2
-- Xia | Yan | 2
