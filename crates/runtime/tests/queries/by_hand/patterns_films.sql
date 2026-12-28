-- `LIKE` between the titles of films, some of which have wildcards in them
-- Tables: job

-- Sequels whose title starts with the one of the film before.
SELECT count(*), min(b.title), max(b.title) FROM movie_link JOIN title AS a ON a.id = movie_id JOIN title AS b ON b.id = linked_movie_id WHERE link_type_id = 2 AND b.title LIKE a.title || '%' ESCAPE '\' AND b.title <> a.title
;
SELECT a.title, b.title FROM movie_link JOIN title AS a ON a.id = movie_id JOIN title AS b ON b.id = linked_movie_id WHERE b.title ILIKE '%' || a.title || '%' ESCAPE '\' AND b.title NOT LIKE a.title || '%' ESCAPE '\'
;
-- Titles with a wildcard in them as the pattern for others.
SELECT a.title, count(*), min(b.title) FROM title AS a JOIN title AS b ON b.title LIKE a.title ESCAPE '\' WHERE a.title LIKE '%!%%' ESCAPE '!' AND a.id % 50 = 0 AND b.id % 20 < 2 GROUP BY a.id, a.title
;
SELECT count(*), count(DISTINCT k.id) FROM title AS t JOIN (SELECT * FROM keyword WHERE id % 5000 = 7) AS k ON title ILIKE '%' || replace(keyword, '-', '_') || '%' WHERE t.production_year = 1994
;
SELECT kind, count(t.id) FROM kind_type LEFT JOIN title AS t ON t.title ILIKE '%' || kind || '%' AND t.id % 10 = 0 GROUP BY kind
;
SELECT count(*), min(title) FROM title WHERE title LIKE '%' || production_year || '%' AND title NOT LIKE '%(' || production_year || ')%'
;
SELECT production_year, count(*) FROM title WHERE title LIKE '%' || (production_year + 1) || '%' OR title LIKE episode_nr || '%' || season_nr GROUP BY production_year
;
-- Names where the surname comes again in the other names.
SELECT count(*), min(name), max(name) FROM name WHERE name LIKE '%, %' || split_part(name, ',', 1) || '%' ESCAPE '\' AND id % 4 = 0
;
-- Paths as text, which never come to the same film twice.
WITH RECURSIVE r(id, path, depth) AS (SELECT 138923, ',138923,', 0 UNION ALL SELECT linked_movie_id, path || linked_movie_id || ',', depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE link_type_id IN (1, 2) AND path NOT LIKE '%,' || linked_movie_id || ',%' AND depth < 3) SELECT depth, count(*), min(path), max(path) FROM r GROUP BY depth
