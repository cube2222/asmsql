-- Real data: films, people and companies from IMDb, with many nulls, texts in many languages, and a few values that are far more frequent than others
-- Tables: job

SELECT production_year // 10 * 10 AS decade, count(*), count(DISTINCT kind_id), count(episode_nr), avg(episode_nr), max(season_nr) FROM title GROUP BY decade
;
SELECT s.title, count(*) AS episodes, min(e.season_nr), max(e.season_nr), count(e.production_year) FROM title AS e JOIN title AS s ON s.id = e.episode_of_id GROUP BY s.id, s.title HAVING count(*) > 3000
;
SELECT k.kind, count(*), count(m.movie_id) FROM title AS t JOIN kind_type AS k ON k.id = t.kind_id LEFT JOIN (SELECT DISTINCT movie_id FROM movie_companies) AS m ON m.movie_id = t.id GROUP BY k.kind
;
SELECT r.role, count(*), count(DISTINCT c.person_id), count(c.nr_order), max(c.nr_order), count(c.note) FROM cast_info AS c JOIN role_type AS r ON r.id = c.role_id GROUP BY r.role
;
SELECT t.id, array_agg(k.keyword ORDER BY k.keyword) FROM title AS t JOIN movie_keyword AS mk ON mk.movie_id = t.id JOIN keyword AS k ON k.id = mk.keyword_id WHERE t.title LIKE 'Star Wars%' GROUP BY t.id
;
SELECT t.production_year, string_agg(DISTINCT c.name, '; ' ORDER BY c.name), count(*) FROM title AS t JOIN movie_companies AS mc ON mc.movie_id = t.id JOIN company_name AS c ON c.id = mc.company_id WHERE t.title = 'Hamlet' AND c.country_code IS NOT NULL GROUP BY t.production_year
;
SELECT kind_id, production_year, n, rank() OVER (PARTITION BY kind_id ORDER BY n DESC), sum(n) OVER (PARTITION BY kind_id ORDER BY production_year ROWS BETWEEN 4 PRECEDING AND CURRENT ROW) FROM (SELECT kind_id, production_year, count(*) AS n FROM title GROUP BY kind_id, production_year) AS t WHERE production_year IS NOT NULL
;
SELECT length(title), count(*), min(title), max(title) FROM title WHERE title ILIKE '%ö%' GROUP BY length(title)
;
SELECT count(*), count(DISTINCT lower(name)), count(DISTINCT upper(name)), max(length(name)), min(length(name)), count(country_code) FROM company_name
;
SELECT split_part(name, ', ', 2) AS first_name, gender, count(*) FROM name GROUP BY first_name, gender HAVING count(*) > 5000
;
SELECT t.kind_id, count(*) FROM title AS t WHERE t.production_year > 2010 AND NOT EXISTS (SELECT * FROM movie_keyword AS k WHERE k.movie_id = t.id) AND NOT EXISTS (SELECT * FROM movie_companies AS c WHERE c.movie_id = t.id) GROUP BY t.kind_id
;
SELECT count(*) FROM title WHERE id NOT IN (SELECT episode_of_id FROM title)
;
SELECT count(*) FROM title WHERE id NOT IN (SELECT episode_of_id FROM title WHERE episode_of_id IS NOT NULL) AND (SELECT max(id) FROM title WHERE id < 0) IS NULL
;
SELECT t.production_year, count(*), max(i.info::DECIMAL(4, 1)) FROM movie_info_idx AS i JOIN title AS t ON t.id = i.movie_id WHERE i.info_type_id = 101 AND i.info::DECIMAL(4, 1) > (SELECT avg(j.info::DECIMAL(4, 1)) FROM movie_info_idx AS j JOIN title AS u ON u.id = j.movie_id WHERE j.info_type_id = 101 AND u.production_year = t.production_year) GROUP BY t.production_year
;
WITH RECURSIVE r(id) AS (SELECT min(movie_id) FROM movie_link UNION SELECT l.linked_movie_id FROM r JOIN movie_link AS l ON l.movie_id = r.id) SELECT count(*), min(id), max(id), sum(id) FROM r
;
WITH RECURSIVE r(id, depth) AS (SELECT l.linked_movie_id, 1 FROM movie_link AS l JOIN link_type AS t ON t.id = l.link_type_id WHERE t.link = 'followed by' UNION ALL SELECT l.linked_movie_id, depth + 1 FROM r JOIN movie_link AS l ON l.movie_id = r.id JOIN link_type AS t ON t.id = l.link_type_id AND t.link = 'followed by' WHERE depth < 4) SELECT depth, count(*), count(DISTINCT id) FROM r GROUP BY depth
;
SELECT count(*), min(person_id), max(person_id) FROM (SELECT person_id FROM cast_info WHERE role_id = 1 INTERSECT SELECT person_id FROM cast_info WHERE role_id = 8) AS t
;
SELECT phonetic_code, count(*) FROM (SELECT phonetic_code FROM title WHERE kind_id = 1 EXCEPT ALL SELECT phonetic_code FROM title WHERE kind_id = 7) AS t GROUP BY phonetic_code HAVING count(*) > 500
;
SELECT count(*), count(a.name), count(n.name), count(CASE WHEN a.name = n.name THEN 1 END) FROM (SELECT * FROM aka_name WHERE person_id < 100000) AS a FULL JOIN (SELECT * FROM name WHERE id < 100000) AS n ON n.id = a.person_id
;
SELECT info_type_id, count(*), max(length(info)), min(info), max(info), count(note), count(DISTINCT note) FROM movie_info GROUP BY info_type_id
;
SELECT c.country_code, mc.company_type_id, grouping(c.country_code, mc.company_type_id), count(*), count(mc.note), min(mc.note) FROM movie_companies AS mc JOIN company_name AS c ON c.id = mc.company_id GROUP BY ROLLUP (c.country_code, mc.company_type_id)
;
SELECT regexp_extract(note, '\((\d{4})\)', 1) AS year, count(*), count(DISTINCT company_id) FROM movie_companies GROUP BY year
;
SELECT * FROM (SELECT kind_id, id, title, production_year, row_number() OVER (PARTITION BY kind_id ORDER BY production_year DESC NULLS LAST, id) AS n FROM title) AS t WHERE n <= 3
;
SELECT id, title, production_year FROM title ORDER BY production_year NULLS LAST, title, id LIMIT 20
;
SELECT id, title, series_years FROM title WHERE series_years IS NOT NULL ORDER BY series_years DESC, title DESC, id LIMIT 20 OFFSET 5
;
SELECT count(*), count(DISTINCT t.id), min(c.country_code) FROM title AS t JOIN company_name AS c ON t.title = c.name
;
SELECT count(*), count(t.id) FROM company_name AS c LEFT JOIN title AS t ON t.title = c.name AND t.production_year IS NULL
;
SELECT word, count(*) FROM (SELECT unnest(string_to_array(title, ' ')) AS word FROM title WHERE production_year = 1994) AS t GROUP BY word HAVING count(*) > 200
;
SELECT kind_id, median(production_year), stddev(production_year), count(*) - count(production_year) FROM title GROUP BY kind_id
;
SELECT t.id, t.title, c.name FROM title AS t, LATERAL (SELECT cn.name FROM movie_companies AS mc JOIN company_name AS cn ON cn.id = mc.company_id WHERE mc.movie_id = t.id ORDER BY cn.name, mc.id LIMIT 2) AS c WHERE t.title = 'Metropolis'
;
SELECT coalesce(gender, '?') AS g, imdb_index, count(*), string_agg(DISTINCT left(name, 1), '' ORDER BY left(name, 1)) FROM name WHERE imdb_index IN ('I', 'II', 'XX') GROUP BY g, imdb_index
;
SELECT a, count(*) FROM (SELECT person_id, array_agg(DISTINCT role_id ORDER BY role_id) AS a FROM cast_info WHERE movie_id % 10 = 0 GROUP BY person_id) AS t WHERE array_length(a) > 2 GROUP BY a
;
SELECT n, count(*) FROM (SELECT mk.movie_id, array_length(array_agg(mk.keyword_id)) AS n FROM movie_keyword AS mk GROUP BY mk.movie_id) AS t GROUP BY n
;
SELECT w, count(*), min(t) FROM (SELECT title AS t, unnest(string_to_array(title, ' ')) AS w FROM title WHERE production_year = 1999) AS t GROUP BY w HAVING count(*) > 50
;
SELECT keywords, count(*) FROM (SELECT mk.movie_id, array_agg(k.keyword ORDER BY k.keyword) AS keywords FROM movie_keyword AS mk JOIN keyword AS k ON k.id = mk.keyword_id GROUP BY mk.movie_id) AS t WHERE array_length(keywords) > 1 GROUP BY keywords HAVING count(*) > 20
;
SELECT t.title, c.countries FROM title AS t JOIN (SELECT mc.movie_id, array_agg(DISTINCT n.country_code ORDER BY n.country_code) AS countries FROM movie_companies AS mc JOIN company_name AS n ON n.id = mc.company_id GROUP BY mc.movie_id) AS c ON c.movie_id = t.id WHERE '[fr]' = ANY(c.countries) AND array_length(c.countries) > 5
