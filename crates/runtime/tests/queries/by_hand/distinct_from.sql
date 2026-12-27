-- Tables: job
-- `IS [NOT] DISTINCT FROM`, where null is a value like any other. Most films have no season, and many companies have no country.

SELECT count(*) FROM title WHERE season_nr IS NOT DISTINCT FROM episode_nr
;
SELECT count(*) FROM title WHERE season_nr IS DISTINCT FROM episode_nr
;
SELECT count(*) FROM title WHERE (season_nr IS DISTINCT FROM 1) AND production_year IS NOT DISTINCT FROM 2010
;
SELECT count(*) FROM title WHERE production_year IS NOT DISTINCT FROM NULL
;
SELECT season_nr IS DISTINCT FROM NULL AS is_there, count(*), count(season_nr) FROM title GROUP BY 1
;
SELECT country_code IS NOT DISTINCT FROM '[pl]' AS is_polish, count(*) FROM company_name GROUP BY 1
;
SELECT count(*) FROM company_name WHERE NOT (country_code IS DISTINCT FROM '[us]') AND name_pcode_nf IS DISTINCT FROM name_pcode_sf
;
-- As the key of a join.
SELECT a.season_nr, a.episodes, b.episodes FROM (SELECT season_nr, count(*) AS episodes FROM title WHERE production_year = 2009 GROUP BY season_nr) AS a
    JOIN (SELECT season_nr, count(*) AS episodes FROM title WHERE production_year = 2010 GROUP BY season_nr) AS b ON a.season_nr IS NOT DISTINCT FROM b.season_nr
;
SELECT count(*), count(b.n) FROM company_name AS a LEFT JOIN (SELECT country_code, count(*) AS n FROM company_name GROUP BY country_code HAVING count(*) > 5000) AS b ON a.country_code IS NOT DISTINCT FROM b.country_code
;
SELECT count(*), count(b.n) FROM company_name AS a LEFT JOIN (SELECT country_code, count(*) AS n FROM company_name GROUP BY country_code) AS b ON a.country_code IS NOT DISTINCT FROM b.country_code AND a.id % 3 = 0
;
-- With several keys, one of which has to be there.
SELECT count(*), sum(b.n) FROM title AS a JOIN (SELECT kind_id, season_nr, count(*) AS n FROM title WHERE production_year = 1999 GROUP BY kind_id, season_nr) AS b ON a.kind_id = b.kind_id AND a.season_nr IS NOT DISTINCT FROM b.season_nr WHERE a.production_year = 2001
;
SELECT count(*) FROM company_name AS a WHERE NOT EXISTS (SELECT * FROM company_name AS b WHERE b.country_code IS NOT DISTINCT FROM a.country_code AND b.name LIKE 'Film%' AND a.name < 'M')
;
SELECT country_code FROM company_name WHERE id < 2000 INTERSECT SELECT country_code FROM company_name WHERE id > 200000
