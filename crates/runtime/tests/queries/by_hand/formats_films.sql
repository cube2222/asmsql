-- Tables: job
-- Formats in real data: the dates on which films came out, such as `USA:12 October 1994`, `USA:October 1994` and `USA:1994`

SELECT count(*), count(day), min(day), max(day) FROM (SELECT try_strptime(regexp_extract(info, '^[^:]*:(.*)$', 1), '%d %B %Y') AS day FROM movie_info WHERE info_type_id = 16)
;
SELECT split_part(info, ':', 1) AS country, count(*), count(day), count(DISTINCT day), max(day)
FROM (SELECT info, try_strptime(split_part(info, ':', 2), ['%d %B %Y', '%B %Y', '%Y']) AS day FROM movie_info WHERE info_type_id = 16)
GROUP BY country HAVING count(*) > 1000 ORDER BY count(*) DESC, country
;
SELECT dayname(day) AS weekday, count(*) FROM (SELECT try_strptime(substring(info, 5), '%d %B %Y') AS day FROM movie_info WHERE info_type_id = 16 AND info LIKE 'USA:%') GROUP BY weekday
