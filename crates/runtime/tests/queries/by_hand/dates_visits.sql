-- Tables: hits
-- Times with a precision of seconds

SELECT strftime(make_timestamp(EventTime * 1000000), '%Y-%m-%d %H:%M') AS minute, count(*) FROM hits WHERE CounterID = 62 GROUP BY minute ORDER BY count(*) DESC, minute LIMIT 50
;
SELECT time_bucket(INTERVAL '15 minutes', make_timestamp(EventTime * 1000000)) AS start, count(*), count(DISTINCT UserID) FROM hits GROUP BY start ORDER BY start LIMIT 200
;
SELECT dayname(make_timestamp(EventTime * 1000000)) AS day, extract(hour FROM make_timestamp(EventTime * 1000000)) AS hour, count(*) FROM hits GROUP BY day, hour
;
SELECT UserID, max(moment) - min(moment) AS took, extract(epoch FROM max(moment) - min(moment)) AS seconds FROM (SELECT UserID, make_timestamp(EventTime * 1000000) AS moment FROM hits) GROUP BY UserID HAVING max(moment) - min(moment) > INTERVAL '20 hours' ORDER BY took DESC, UserID LIMIT 100
;
SELECT count(*), sum(sessions) FROM (SELECT UserID, count(*) FILTER (WHERE gap > INTERVAL '30 minutes' OR gap IS NULL) AS sessions FROM (SELECT UserID, moment - lag(moment) OVER (PARTITION BY UserID ORDER BY moment) AS gap FROM (SELECT UserID, make_timestamp(EventTime * 1000000) AS moment FROM hits)) GROUP BY UserID)
