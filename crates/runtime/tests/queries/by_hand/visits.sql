-- Real data: a million visits of websites from ClickBench, with long texts, many of them empty, and users of very different sizes
-- Tables: hits

SELECT count(*), max(n), sum(d), max(d) FROM (SELECT UserID, s, count(*) AS n, max(EventTime) - min(EventTime) AS d FROM (SELECT UserID, EventTime, sum(starts) OVER (PARTITION BY UserID ORDER BY EventTime, WatchID ROWS UNBOUNDED PRECEDING) AS s FROM (SELECT UserID, EventTime, WatchID, CASE WHEN EventTime - lag(EventTime) OVER (PARTITION BY UserID ORDER BY EventTime, WatchID) <= 1800 THEN 0 ELSE 1 END AS starts FROM hits) AS a) AS b GROUP BY UserID, s) AS c
;
SELECT regexp_replace(Referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1') AS domain, count(*), count(DISTINCT UserID), max(length(Referer)) FROM hits WHERE Referer <> '' GROUP BY domain HAVING count(*) > 1000
;
SELECT EventTime // 3600 % 24 AS hour, count(*), count(DISTINCT UserID), avg(ResolutionWidth), sum(CASE WHEN IsRefresh = 1 THEN 1 ELSE 0 END) FROM hits GROUP BY hour
;
SELECT length(SearchPhrase) AS n, count(*), min(SearchPhrase), max(SearchPhrase), count(DISTINCT lower(SearchPhrase)) FROM hits WHERE SearchPhrase <> '' GROUP BY n
;
SELECT regions, count(*) FROM (SELECT UserID, array_agg(DISTINCT RegionID ORDER BY RegionID) AS regions FROM hits GROUP BY UserID) AS t WHERE array_length(regions) > 1 GROUP BY regions
;
SELECT a.CounterID, b.CounterID, count(DISTINCT a.UserID) AS users FROM (SELECT DISTINCT UserID, CounterID FROM hits) AS a JOIN (SELECT DISTINCT UserID, CounterID FROM hits) AS b ON a.UserID = b.UserID AND a.CounterID < b.CounterID GROUP BY a.CounterID, b.CounterID HAVING count(DISTINCT a.UserID) > 20
;
SELECT OS, UserAgent, grouping(OS, UserAgent) AS g, count(*), count(DISTINCT UserID) FROM hits GROUP BY CUBE (OS, UserAgent) HAVING count(*) > 100
;
SELECT URL, count(*) AS n, count(DISTINCT UserID) FROM hits GROUP BY URL ORDER BY n DESC, URL LIMIT 15
;
SELECT split_part(URL, '?', 2) AS parameters, count(*) FROM hits WHERE URL LIKE '%?%' GROUP BY parameters HAVING count(*) > 100
;
SELECT count(*), min(UserID), max(UserID) FROM (SELECT UserID FROM hits WHERE EventTime % 86400 < 43200 EXCEPT SELECT UserID FROM hits WHERE EventTime % 86400 >= 43200) AS t
;
SELECT MobilePhoneModel, count(*), count(DISTINCT ResolutionWidth), string_agg(DISTINCT OS::VARCHAR, ',' ORDER BY OS::VARCHAR) FROM hits WHERE MobilePhoneModel <> '' GROUP BY MobilePhoneModel
;
SELECT CounterID, UserID, n FROM (SELECT CounterID, UserID, count(*) AS n, row_number() OVER (PARTITION BY CounterID ORDER BY count(*) DESC, UserID) AS place FROM hits GROUP BY CounterID, UserID) AS t WHERE place = 1 AND n > 50
;
SELECT u.size, count(*), sum(h.ResolutionWidth % 101), max(h.RegionID % 101), min(h.WatchID % 101), sum(h.ResolutionWidth % 102), max(h.RegionID % 102), min(h.WatchID % 102), sum(h.ResolutionWidth % 103), max(h.RegionID % 103), min(h.WatchID % 103), sum(h.ResolutionWidth % 104), max(h.RegionID % 104), min(h.WatchID % 104), sum(h.ResolutionWidth % 105), max(h.RegionID % 105), min(h.WatchID % 105), sum(h.ResolutionWidth % 106), max(h.RegionID % 106), min(h.WatchID % 106), sum(h.ResolutionWidth % 107), max(h.RegionID % 107), min(h.WatchID % 107), sum(h.ResolutionWidth % 108), max(h.RegionID % 108), min(h.WatchID % 108), sum(h.ResolutionWidth % 109), max(h.RegionID % 109), min(h.WatchID % 109), sum(h.ResolutionWidth % 110), max(h.RegionID % 110), min(h.WatchID % 110), sum(h.ResolutionWidth % 111), max(h.RegionID % 111), min(h.WatchID % 111), sum(h.ResolutionWidth % 112), max(h.RegionID % 112), min(h.WatchID % 112), sum(h.ResolutionWidth % 113), max(h.RegionID % 113), min(h.WatchID % 113), sum(h.ResolutionWidth % 114), max(h.RegionID % 114), min(h.WatchID % 114) FROM hits AS h JOIN (SELECT UserID, count(*) % 5 AS size FROM hits GROUP BY UserID) AS u ON u.UserID = h.UserID GROUP BY u.size
;
-- DuckDB also removes spaces that prevent a line break. PostgreSQL doesn't, and neither do we.
-- DuckDB: trim(Title) → trim(Title, ' ')
SELECT count(*), count(DISTINCT Title), max(length(Title)), sum(length(trim(Title))), count(CASE WHEN Title = '' THEN 1 END), count(CASE WHEN upper(Title) = Title THEN 1 END) FROM hits
;
SELECT t.UserID, t.visits, t.first FROM (SELECT UserID, count(*) AS visits, min(EventTime) AS first FROM hits GROUP BY UserID) AS t WHERE t.visits > 10 * (SELECT avg(n) FROM (SELECT count(*) AS n FROM hits GROUP BY UserID) AS all_users) AND t.first % 7 = 0
;
SELECT AdvEngineID, RegionID, count(*), sum(count(*)) OVER (PARTITION BY AdvEngineID), max(count(*)) OVER () FROM hits WHERE AdvEngineID > 0 GROUP BY AdvEngineID, RegionID
;
SELECT n, count(*), max(words) FROM (SELECT array_length(string_to_array(SearchPhrase, ' ')) AS n, string_to_array(SearchPhrase, ' ') AS words FROM hits WHERE SearchPhrase <> '') AS t GROUP BY n
;
SELECT UserID, array_length(a), a[1:5], a[-1] FROM (SELECT UserID, array_agg(URL ORDER BY EventTime, WatchID) AS a FROM hits GROUP BY UserID) AS t WHERE array_length(a) > 200
;
SELECT v, count(*), count(DISTINCT UserID) FROM (SELECT UserID, array_agg(DISTINCT CounterID) AS a FROM hits GROUP BY UserID) AS t, unnest(a) AS u(v) GROUP BY v HAVING count(*) > 100
;
SELECT max(URL), min(Title), max(EventTime) FROM hits
;
SELECT min(EventTime), max(URL), min(SearchPhrase) FROM hits WHERE SearchPhrase LIKE '%а%' AND RegionID <> 229
;
SELECT max(URL) FROM hits WHERE CounterID = 62 AND URL < 'http://m'
;
SELECT count(*), max(URL), min(EventTime), count(Title) FROM hits
;
SELECT 'visit ' || (CAST(substring(EventTime::VARCHAR, 1, 4) AS INTEGER) + 1) || ': ' || URL FROM hits WHERE URL <> '' ORDER BY EventTime, WatchID LIMIT 20
;
SELECT UserID, 'at ' || (CAST(substring(EventTime::VARCHAR, 9, 2) AS INTEGER) * 2) || ' ' || Title FROM hits WHERE RegionID = 229 QUALIFY row_number() OVER (PARTITION BY UserID ORDER BY EventTime DESC, WatchID) = 1
;
-- What people searched for, and whether it's in the title or the address of the page.
SELECT count(*), count(*) FILTER (WHERE "Title" ILIKE '%' || "SearchPhrase" || '%' ESCAPE '\'), count(*) FILTER (WHERE "URL" LIKE '%' || "SearchPhrase" || '%' ESCAPE '\'), count(*) FILTER (WHERE "Title" ILIKE left("SearchPhrase", 5) || '%' ESCAPE '\') FROM hits WHERE "SearchPhrase" <> ''
;
-- The last visit of each user, with all of its columns that are text
SELECT UserID, EventTime, WatchID, URL, Title, Referer, SearchPhrase, MobilePhoneModel, RegionID, ResolutionWidth FROM hits QUALIFY row_number() OVER (PARTITION BY UserID ORDER BY EventTime DESC, WatchID) = 1
;
SELECT CounterID, first(URL ORDER BY length(URL) DESC, WatchID), arg_min(SearchPhrase, WatchID) FILTER (WHERE SearchPhrase <> ''), count(*) FROM hits GROUP BY CounterID
;
SELECT DISTINCT ON (RegionID, OS) RegionID, OS, UserID, Title FROM hits WHERE Title <> '' ORDER BY RegionID, OS, length(Title) DESC, WatchID
;
SELECT UserID, URL, Title, lower(SearchPhrase) AS phrase FROM (SELECT * FROM hits QUALIFY row_number() OVER (PARTITION BY UserID ORDER BY EventTime DESC, WatchID) = 1) AS latest WHERE length(URL) > 100 AND SearchPhrase <> ''
;
SELECT split_part(URL, '/', 3) AS domain, count(*), max(length(URL)), min(URL) FROM (SELECT DISTINCT ON (UserID) * FROM hits ORDER BY UserID, EventTime, WatchID) AS first WHERE lower(URL) LIKE '%.ru/%' AND Title <> '' GROUP BY domain HAVING count(*) > 20
;
-- Visitors and their addresses have dictionaries with up to 124,000 entries
SELECT UserID, count(*) AS n, sum(ResolutionWidth), max(EventTime) FROM hits GROUP BY UserID HAVING count(*) > 1500
;
SELECT count(DISTINCT ClientIP), count(DISTINCT SearchPhrase) FROM hits
;
SELECT count(DISTINCT SearchPhrase) FROM hits WHERE RegionID = 229
;
SELECT OS, MobilePhoneModel, IsMobile, count(*), avg(ResolutionWidth) FROM hits WHERE MobilePhoneModel <> '' GROUP BY ALL
;
SELECT length(SearchPhrase) AS len, count(*), max(UserID) FROM hits GROUP BY len
