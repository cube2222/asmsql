-- `WITH RECURSIVE` over links between films, which are a graph with circles
-- Tables: job

-- All sequels of a series, in order.
WITH RECURSIVE r(id, depth) AS (SELECT 138923, 0 UNION SELECT linked_movie_id, depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE link_type_id = 2 AND depth < 40) SELECT title, production_year, min(depth), max(depth) FROM r JOIN title ON title.id = r.id GROUP BY title.id, title, production_year ORDER BY 3, title.id
;
-- Everything that can be reached from one film.
WITH RECURSIVE r(id) AS (SELECT 132249 UNION SELECT linked_movie_id FROM r JOIN movie_link ON movie_id = r.id) SELECT count(*), min(id), max(id), sum(id) FROM r
;
-- The same with the number of steps, and how many films there are for each.
WITH RECURSIVE r(id, depth) AS (SELECT 132249, 0 UNION SELECT linked_movie_id, depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE depth < 6), nearest AS (SELECT id, min(depth) AS depth FROM r GROUP BY id) SELECT depth, count(*), min(production_year), max(production_year) FROM nearest JOIN title USING (id) GROUP BY depth ORDER BY depth
;
-- In both directions, and only over some kinds of links.
WITH RECURSIVE links AS (SELECT movie_id AS a, linked_movie_id AS b FROM movie_link WHERE link_type_id IN (1, 2, 3, 4) UNION ALL SELECT linked_movie_id, movie_id FROM movie_link WHERE link_type_id IN (1, 2, 3, 4)), r(id) AS (SELECT min(movie_id) FROM movie_link WHERE link_type_id = 3 UNION SELECT b FROM r JOIN links ON a = id) SELECT id, title FROM r JOIN title USING (id) ORDER BY id
;
-- How many ways there are, not how many films.
WITH RECURSIVE r(id, depth) AS (SELECT id, 0 FROM title WHERE title = 'Batman' AND production_year < 1990 UNION ALL SELECT linked_movie_id, depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE depth < 3) SELECT depth, count(*), count(DISTINCT id) FROM r GROUP BY depth ORDER BY depth
;
-- Every film that starts a series, with its last sequel. It's the start if it doesn't follow anything.
WITH RECURSIVE r(root, id, depth) AS (SELECT DISTINCT movie_id, movie_id, 0 FROM movie_link AS m WHERE link_type_id = 2 AND NOT EXISTS (SELECT * FROM movie_link AS w WHERE w.movie_id = m.movie_id AND w.link_type_id = 1) UNION SELECT root, linked_movie_id, depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE link_type_id = 2 AND depth < 20) SELECT root, max(depth), count(DISTINCT id), max(id) FROM r GROUP BY root ORDER BY 2 DESC, 3 DESC, root LIMIT 25
;
-- Paths as text, which never come to the same film twice.
WITH RECURSIVE r(id, path, depth) AS (SELECT 138923, ',138923,', 0 UNION ALL SELECT linked_movie_id, path || linked_movie_id || ',', depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE link_type_id IN (1, 2) AND position(',' || linked_movie_id || ',' IN path) = 0 AND depth < 3) SELECT depth, count(*), min(path), max(path) FROM r GROUP BY depth ORDER BY depth
;
-- The names of films as a path, over two tables in each round.
WITH RECURSIVE r(id, path, depth) AS (SELECT id, title, 1 FROM title WHERE id = 142292 UNION ALL SELECT t.id, r.path || ' > ' || t.title, depth + 1 FROM r JOIN movie_link AS m ON m.movie_id = r.id JOIN title AS t ON t.id = m.linked_movie_id WHERE m.link_type_id = 2 AND t.production_year > 1994 AND depth < 4) SELECT depth, count(*), max(length(path)), min(path) FROM r GROUP BY depth ORDER BY depth
;
-- All pairs of a film and one that it's a remake of, directly or not.
WITH RECURSIVE r(a, b) AS (SELECT movie_id, linked_movie_id FROM movie_link WHERE link_type_id = 3 UNION SELECT a, linked_movie_id FROM r JOIN movie_link ON movie_id = b WHERE link_type_id = 3) SELECT count(*), count(DISTINCT a), count(DISTINCT b), count(*) FILTER (WHERE a = b), sum(a - b) FROM r
;
-- The smallest number that can be reached from each film.
WITH RECURSIVE r(id, least) AS (SELECT movie_id, movie_id FROM movie_link WHERE link_type_id = 11 UNION SELECT r.id, linked_movie_id FROM r JOIN movie_link ON movie_id = least WHERE link_type_id IN (11, 12)), parts AS (SELECT id, min(least) AS part FROM r GROUP BY id) SELECT part, count(*) AS films FROM parts GROUP BY part HAVING count(*) > 1 ORDER BY films DESC, part LIMIT 20
;
-- The kinds of the links that lead somewhere, also for films without any.
WITH RECURSIVE r(id, link, depth) AS (SELECT id, NULL::INTEGER, 0 FROM title WHERE id BETWEEN 132245 AND 132260 UNION ALL SELECT linked_movie_id, link_type_id, depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE depth < 2 AND link_type_id <> 5) SELECT link_type.link, depth, count(*) FROM r LEFT JOIN link_type ON link_type.id = r.link GROUP BY 1, 2 ORDER BY 1 NULLS FIRST, 2
;
-- Its result is used twice, once as a table and once in a condition.
WITH RECURSIVE r(id, depth) AS (SELECT 144353, 0 UNION SELECT linked_movie_id, depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE link_type_id = 2 AND depth < 10) SELECT a.depth, b.depth, count(*) FROM r AS a JOIN r AS b ON a.depth < b.depth WHERE a.id IN (SELECT id FROM r WHERE depth < 3) GROUP BY 1, 2 ORDER BY 1, 2
;
-- Episodes, with the series that they belong to, and the films that this one is linked with.
WITH RECURSIVE r(id, up, depth) AS (SELECT id, episode_of_id, 0 FROM title WHERE episode_of_id IS NOT NULL AND production_year = 1951 UNION ALL SELECT title.id, episode_of_id, depth + 1 FROM r JOIN title ON title.id = up) SELECT depth, count(*), count(up), count(DISTINCT id) FROM r GROUP BY depth ORDER BY depth
;
-- With a window function over what it found.
WITH RECURSIVE r(root, id, depth) AS (SELECT id, id, 0 FROM title WHERE id IN (131532, 126126, 160846) UNION SELECT root, linked_movie_id, depth + 1 FROM r JOIN movie_link ON movie_id = r.id WHERE link_type_id = 2 AND depth < 12) SELECT * FROM (SELECT root, id, depth, row_number() OVER (PARTITION BY root ORDER BY depth DESC, id) AS n FROM r) AS q WHERE n <= 3 ORDER BY root, n
;
-- Films that nothing leads to from the first one, although they have links.
WITH RECURSIVE r(id) AS (SELECT 138923 UNION SELECT linked_movie_id FROM r JOIN movie_link ON movie_id = r.id WHERE link_type_id < 5) SELECT count(DISTINCT movie_id) FROM movie_link WHERE NOT EXISTS (SELECT * FROM r WHERE r.id = movie_id)
