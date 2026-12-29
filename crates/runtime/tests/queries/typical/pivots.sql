-- As in PostgreSQL, DuckDB and DataFusion
SELECT user_id, sum(CASE WHEN status = 'paid' THEN amount ELSE 0 END) AS paid, sum(CASE WHEN status = 'refunded' THEN amount ELSE 0 END) AS refunded, sum(CASE WHEN status NOT IN ('paid', 'refunded') THEN 1 ELSE 0 END) AS others FROM orders GROUP BY user_id ORDER BY user_id
-- user_id | paid | refunded | others
-- 1 | 170.00 | 0.00 | 0
-- 2 | 250.00 | 15.50 | 0
-- 3 | 12.25 | 0.00 | 1
-- 4 | 45.10 | 0.00 | 1
-- 9 | 5.00 | 0.00 | 0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT student, max(CASE WHEN subject = 'math' THEN score END) AS math, max(CASE WHEN subject = 'art' THEN score END) AS art, max(CASE WHEN subject = 'music' THEN score END) AS music FROM scores GROUP BY student ORDER BY student
-- student | math | art | music
-- ann | 90 | 75 | NULL
-- bob | 60 | 88 | 70
-- cid | 90 | NULL | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT student, max(score) FILTER (WHERE subject = 'math') AS math, max(score) FILTER (WHERE subject = 'art') AS art, coalesce(max(score) FILTER (WHERE subject = 'music'), 0) AS music FROM scores GROUP BY student ORDER BY student
-- student | math | art | music
-- ann | 90 | 75 | 0
-- bob | 60 | 88 | 70
-- cid | 90 | NULL | 0
;
-- As in DuckDB
SELECT * FROM (SELECT student, subject, score FROM scores) PIVOT (max(score) FOR subject IN ('math', 'art', 'music')) ORDER BY student
-- student | math | art | music
-- ann | 90 | 75 | NULL
-- bob | 60 | 88 | 70
-- cid | 90 | NULL | NULL
;
-- As in DuckDB
PIVOT scores ON subject USING max(score) GROUP BY student ORDER BY student
-- student | art | math | music
-- ann | 75 | 90 | NULL
-- bob | 88 | 60 | 70
-- cid | NULL | 90 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT category, extract(quarter FROM ordered_at) AS q, sum(i.quantity) AS sold FROM orders o JOIN items i ON i.order_id = o.id JOIN products p ON p.id = i.product_id GROUP BY CUBE (category, extract(quarter FROM ordered_at)) ORDER BY category NULLS LAST, q NULLS LAST
-- category | q | sold
-- kitchen | 1 | 8
-- kitchen | NULL | 8
-- office | 1 | 11
-- office | NULL | 11
-- NULL | 1 | 19
-- NULL | NULL | 19
;
-- As in PostgreSQL and DuckDB
SELECT coalesce(p.category, 'Total') AS category, coalesce(p.name, 'All') AS product, sum(i.quantity) AS sold FROM items i JOIN products p ON p.id = i.product_id GROUP BY ROLLUP (p.category, p.name) ORDER BY p.category NULLS LAST, p.name NULLS LAST
-- category | product | sold
-- kitchen | Red Mug | 4
-- kitchen | Tea Towel | 4
-- kitchen | All | 8
-- office | Desk Lamp | 7
-- office | Notebook A5 | 4
-- office | All | 11
-- Total | All | 19
;
-- As in PostgreSQL and DuckDB
SELECT CASE WHEN grouping(country) = 1 THEN 'all' ELSE coalesce(country, 'unknown') END AS country, CASE WHEN grouping(plan) = 1 THEN 'all' ELSE plan END AS plan, count(*) AS n FROM users GROUP BY GROUPING SETS ((country, plan), (country), ()) ORDER BY grouping(country), country, grouping(plan), plan
-- country | plan | n
-- DE | free | 1
-- DE | pro | 1
-- DE | all | 2
-- PL | free | 1
-- PL | team | 1
-- PL | all | 2
-- US | pro | 2
-- US | all | 2
-- unknown | free | 1
-- unknown | all | 1
-- all | all | 7
;
-- As in PostgreSQL and DuckDB
SELECT student, v.subject, v.score FROM (SELECT 'ann' AS student, 90 AS math, 75 AS art) s CROSS JOIN LATERAL (VALUES ('math', s.math), ('art', s.art)) AS v(subject, score) ORDER BY 1, 2
-- student | subject | score
-- ann | art | 75
-- ann | math | 90
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT student, unnest(ARRAY['math', 'art']) AS subject, unnest(ARRAY[math, art]) AS score FROM (SELECT 'ann' AS student, 90 AS math, 75 AS art) s
-- student | subject | score
-- ann | math | 90
-- ann | art | 75
;
-- As in DuckDB
SELECT * FROM (SELECT 'ann' AS student, 90 AS math, 75 AS art) UNPIVOT (score FOR subject IN (math, art)) ORDER BY subject
-- student | subject | score
-- ann | art | 75
-- ann | math | 90
;
-- As in PostgreSQL
SELECT to_char(ordered_at, 'YYYY-MM') AS month, count(*) FILTER (WHERE status = 'paid') AS paid, count(*) FILTER (WHERE status <> 'paid') AS not_paid, round(avg(amount) FILTER (WHERE status = 'paid'), 2) AS average FROM orders GROUP BY 1 ORDER BY 1
-- month | paid | not_paid | average
-- 2024-01 | 2 | 1 | 62.45
-- 2024-02 | 2 | 0 | 131.13
-- 2024-03 | 2 | 1 | 45.1
-- 2024-05 | 1 | 1 | 5.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT extract(dow FROM ts) AS weekday, count(*) FILTER (WHERE extract(hour FROM ts) < 12) AS morning, count(*) FILTER (WHERE extract(hour FROM ts) >= 12) AS afternoon FROM events GROUP BY 1 ORDER BY 1
-- weekday | morning | afternoon
-- 0 | 0 | 1
-- 2 | 3 | 0
-- 3 | 1 | 0
-- 4 | 1 | 0
-- 5 | 4 | 1
-- 6 | 2 | 1
