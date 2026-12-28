-- Tables: hits
-- How long each user was away before a visit.
SELECT count(*), count(b."EventTime"), max(a."EventTime"), min(b."EventTime") FROM hits AS a ASOF LEFT JOIN hits AS b ON a."UserID" = b."UserID" AND a."EventTime" > b."EventTime"
;
SELECT a."CounterID", count(*) FROM hits AS a ASOF JOIN hits AS b ON a."UserID" = b."UserID" AND a."EventTime" > b."EventTime" AND b."SearchPhrase" <> '' GROUP BY a."CounterID" ORDER BY 2 DESC, 1 LIMIT 20
;
-- The page before a search, if it's from the same counter.
SELECT a."UserID", a."EventTime", b."EventTime" FROM hits AS a ASOF JOIN hits AS b USING ("UserID", "CounterID", "EventTime") WHERE a."SearchPhrase" LIKE '%погода%'
