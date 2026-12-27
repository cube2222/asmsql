-- Tables: job
-- Conditions of outer, semi and anti joins that are only about one of the tables. A few kinds of films and a few countries are far more common than others, so
-- making all pairs with the same key first would take very long.

-- Rows for which the condition isn't true stay, but have no match.
SELECT t.kind_id, count(*), count(k.kind) FROM title AS t LEFT JOIN kind_type AS k ON t.kind_id = k.id AND t.production_year > 2000 GROUP BY t.kind_id
;
SELECT count(*), count(c.id), min(c.name) FROM company_type AS y LEFT JOIN company_name AS c ON y.id = 2 AND c.country_code = '[pl]'
;
-- Each country has thousands of companies, and hardly any row passes the condition.
SELECT a.id, a.name, count(b.id) FROM company_name AS a LEFT JOIN company_name AS b ON a.country_code = b.country_code AND a.name LIKE 'Studio Filmowe%' AND b.name LIKE 'Warner%' WHERE a.id % 1000 < 3 OR a.name LIKE 'Studio Filmowe%' GROUP BY a.id, a.name ORDER BY a.id LIMIT 300
;
SELECT count(*) FROM company_name AS a WHERE a.id % 1000 < 3 AND NOT EXISTS (SELECT * FROM company_name AS b WHERE a.country_code = b.country_code AND a.imdb_id IS NULL AND a.name LIKE 'A%')
;
SELECT count(*) FROM company_name AS a WHERE a.id < 100 OR EXISTS (SELECT * FROM company_name AS b WHERE a.country_code = b.country_code AND a.name LIKE 'Zebra%')
;
-- For full joins, it's about the rows of both sides.
SELECT count(*), count(t.id), count(k.id) FROM title AS t FULL JOIN kind_type AS k ON t.kind_id = k.id AND t.production_year = 1950 AND k.kind <> 'movie'
;
SELECT count(*), count(a.id), count(b.id) FROM company_type AS a FULL JOIN link_type AS b ON a.id = 1
;
-- Without any equality, and with values that can be null.
SELECT k.kind, count(*), count(l.link) FROM kind_type AS k LEFT JOIN link_type AS l ON k.id IN (SELECT kind_id FROM title WHERE production_year < 1890) GROUP BY k.kind
;
SELECT k.kind, count(*), count(l.link) FROM kind_type AS k LEFT JOIN link_type AS l ON l.id IN (SELECT link_type_id FROM movie_link WHERE movie_id < 5000) GROUP BY k.kind
;
SELECT count(*), count(y.id) FROM (SELECT DISTINCT production_year AS y FROM title) AS t LEFT JOIN company_type AS y ON t.y NOT IN (SELECT production_year FROM title WHERE kind_id = 2)
;
SELECT count(*) FROM (SELECT DISTINCT season_nr AS s FROM title) AS t WHERE (t.s IN (SELECT season_nr FROM title WHERE production_year = 2005)) IS NULL
;
-- The condition is about a table that isn't there for all rows.
SELECT count(*), count(e.id), count(k.id) FROM title AS t LEFT JOIN title AS e ON t.episode_of_id = e.id AND e.production_year < 1960 LEFT JOIN kind_type AS k ON e.series_years LIKE '195%' WHERE t.id % 50 = 0
;
SELECT count(*), count(k.id) FROM title AS t LEFT JOIN title AS e ON t.episode_of_id = e.id LEFT JOIN kind_type AS k ON e.id IS NULL WHERE t.id % 50 = 0
