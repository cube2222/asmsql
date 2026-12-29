-- As in PostgreSQL, DuckDB and DataFusion
WITH RECURSIVE tree AS (
  SELECT id, name, 1 AS level, name::text AS path FROM employees WHERE manager_id IS NULL
  UNION ALL SELECT e.id, e.name, t.level + 1, t.path || ' > ' || e.name FROM employees e JOIN tree t ON e.manager_id = t.id
) SELECT id, repeat('  ', level - 1) || name AS name, level, path FROM tree ORDER BY path
-- id | name | level | path
-- 1 | Zoe | 1 | Zoe
-- 3 |   Xia | 2 | Zoe > Xia
-- 7 |     Tom | 3 | Zoe > Xia > Tom
-- 6 |     Uma | 3 | Zoe > Xia > Uma
-- 8 |       Sue | 4 | Zoe > Xia > Uma > Sue
-- 2 |   Yan | 2 | Zoe > Yan
-- 5 |     Vic | 3 | Zoe > Yan > Vic
-- 4 |     Will | 3 | Zoe > Yan > Will
;
-- As in PostgreSQL and DuckDB
WITH RECURSIVE chain AS (SELECT id, name, manager_id FROM employees WHERE name = 'Sue' UNION ALL SELECT e.id, e.name, e.manager_id FROM employees e JOIN chain c ON c.manager_id = e.id) SELECT string_agg(name, ' < ') AS chain, count(*) - 1 AS bosses FROM chain
-- chain | bosses
-- Sue < Uma < Xia < Zoe | 3
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH RECURSIVE below AS (SELECT id AS boss, id FROM employees UNION ALL SELECT b.boss, e.id FROM below b JOIN employees e ON e.manager_id = b.id)
SELECT e.name, count(*) - 1 AS reports, sum(r.salary) AS cost FROM below b JOIN employees e ON e.id = b.boss JOIN employees r ON r.id = b.id GROUP BY e.id, e.name ORDER BY reports DESC, e.name
-- name | reports | cost
-- Zoe | 7 | 1165000
-- Xia | 3 | 535000
-- Yan | 2 | 330000
-- Uma | 1 | 235000
-- Sue | 0 | 95000
-- Tom | 0 | 120000
-- Vic | 0 | 90000
-- Will | 0 | 90000
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT e.name, m.name AS manager, e.salary > m.salary AS earns_more FROM employees e LEFT JOIN employees m ON m.id = e.manager_id ORDER BY e.id
-- name | manager | earns_more
-- Zoe | NULL | NULL
-- Yan | Zoe | false
-- Xia | Zoe | false
-- Will | Yan | false
-- Vic | Yan | false
-- Uma | Xia | false
-- Tom | Xia | false
-- Sue | Uma | false
;
-- As in PostgreSQL and DuckDB
SELECT m.name, count(*) AS reports, array_agg(e.name ORDER BY e.name) AS team FROM employees e JOIN employees m ON e.manager_id = m.id GROUP BY m.id, m.name HAVING count(*) >= 2 ORDER BY reports DESC, m.name
-- name | reports | team
-- Xia | 2 | [Tom, Uma]
-- Yan | 2 | [Vic, Will]
-- Zoe | 2 | [Xia, Yan]
;
-- As in PostgreSQL and DuckDB
WITH RECURSIVE fib(n, a, b) AS (SELECT 1, 0, 1 UNION ALL SELECT n + 1, b, a + b FROM fib WHERE n < 10) SELECT string_agg(a::text, ', ' ORDER BY n) FROM fib
-- string_agg(a::TEXT, ', ' ORDER BY n)
-- 0, 1, 1, 2, 3, 5, 8, 13, 21, 34
;
-- As in PostgreSQL
WITH RECURSIVE r AS (SELECT id, referrer_id, 0 AS depth, ARRAY[id] AS path FROM users WHERE referrer_id IS NULL UNION ALL SELECT u.id, u.referrer_id, r.depth + 1, r.path || u.id FROM users u JOIN r ON u.referrer_id = r.id) SELECT id, depth, path FROM r ORDER BY path
-- id | depth | path
-- 1 | 0 | [1]
-- 2 | 1 | [1, 2]
-- 4 | 2 | [1, 2, 4]
-- 6 | 3 | [1, 2, 4, 6]
-- 7 | 3 | [1, 2, 4, 7]
-- 3 | 1 | [1, 3]
-- 5 | 0 | [5]
