-- Tables: job
-- The same as in `text_in_case.sql`, but over films, where only some of the notes are numbers.

-- Only a few of the notes are numbers.
SELECT CASE WHEN regexp_matches(info, '^[0-9]{1,9}$') THEN 'number ' || (CAST(info AS INTEGER) + 1) ELSE 'text' END AS t, count(*) FROM movie_info WHERE id % 100 = 0 GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 20
;
SELECT CASE WHEN regexp_matches(info, '^[0-9]+$') AND CAST(info AS BIGINT) || '' LIKE '1%' THEN 'starts with 1' WHEN regexp_matches(info, '^[0-9]+$') THEN 'number' ELSE 'text' END AS t, count(*) FROM movie_info WHERE id % 100 = 0 GROUP BY 1
;
SELECT count(*) FROM movie_info WHERE id % 100 = 0 AND (NOT regexp_matches(info, '^[0-9]{1,9}$') OR 'x' || (CAST(info AS INTEGER) * 2) = 'x180')
;
-- The same calculation once where it's needed for all rows, and once where it isn't.
SELECT production_year * 1000 AS y, CASE WHEN season_nr IS NULL THEN 'no season in ' || (production_year * 1000) ELSE 'season ' || season_nr || '/' || (production_year * 1000 + season_nr) END AS t, count(*) FROM title WHERE production_year > 2012 GROUP BY 1, 2 ORDER BY 3 DESC, 2 LIMIT 30
;
SELECT id, coalesce(CASE WHEN regexp_matches(series_years, '^[0-9]{4}-[0-9]{4}$') THEN CAST(substring(series_years, 6, 4) AS INTEGER) - CAST(substring(series_years, 1, 4) AS INTEGER) || ' years' END, series_years, 'none') AS t FROM title WHERE id % 5000 = 0 ORDER BY id LIMIT 200
;
SELECT lead('film ' || (id * 1000)) OVER (ORDER BY id) AS t FROM title WHERE id < 200 ORDER BY id
;
-- Several results become a single text, with numbers of different types.
SELECT CASE WHEN regexp_matches(info, '^[0-9]{1,9}$') THEN 'number ' || (CAST(info AS INTEGER) + 1) WHEN regexp_matches(info, '^[0-9]{4}-[0-9]{4}$') THEN CAST(substring(info, 6, 4) AS INTEGER) - CAST(substring(info, 1, 4) AS INTEGER) || ' years from ' || substring(info, 1, 4)
    WHEN info LIKE 'USA:%' THEN 'in the USA:' || substring(info, 5) ELSE length(info) * 10 || ' characters' END AS t, count(*) FROM movie_info WHERE id % 100 = 0 GROUP BY t ORDER BY 2 DESC, 1 LIMIT 100
;
SELECT id, CASE WHEN episode_nr IS NOT NULL THEN 'episode ' || (season_nr * 100 + episode_nr) WHEN production_year IS NULL THEN NULL WHEN production_year < 1950 THEN title || ', old' ELSE title || ' (' || (production_year + 1) || ')' END AS t FROM title WHERE id % 3000 = 0 ORDER BY id
