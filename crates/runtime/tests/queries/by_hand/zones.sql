-- Tables: hits
-- Moments with a time zone. The session is in Europe/Warsaw, for both engines.

SELECT to_timestamp(EventTime)::DATE AS day, count(*), min(to_timestamp(EventTime)), max(to_timestamp(EventTime)) FROM hits GROUP BY day ORDER BY day
;
SELECT extract(hour FROM to_timestamp(EventTime)) AS here, extract(hour FROM to_timestamp(EventTime) AT TIME ZONE 'America/New_York') AS there, count(*) FROM hits GROUP BY here, there ORDER BY here
;
SELECT count(*), sum(AdvEngineID) FROM hits WHERE to_timestamp(EventTime) >= '2013-07-02' AND to_timestamp(EventTime) < '2013-07-03'
;
SELECT count(*) FROM hits WHERE make_timestamp(EventTime * 1000000) AT TIME ZONE 'UTC' BETWEEN TIMESTAMP '2013-07-15 00:00:00' AND TIMESTAMPTZ '2013-07-15 12:00:00+00'
;
SELECT date_trunc('day', make_timestamp(EventTime * 1000000) AT TIME ZONE 'UTC') AS day, count(DISTINCT UserID) FROM hits GROUP BY day ORDER BY day
;
SELECT date_trunc('hour', to_timestamp(EventTime)) AS hour, count(*) AS c FROM hits WHERE CounterID = 62 GROUP BY hour ORDER BY c DESC, hour LIMIT 20
;
SELECT strftime(to_timestamp(EventTime), '%Y-%m-%d %H:00 %z') AS hour, count(*) FROM hits WHERE CounterID = 62 GROUP BY hour ORDER BY hour LIMIT 100
;
-- Where the sun is up in Sydney, but not here.
SELECT RegionID, count(*) AS c FROM hits WHERE hour(to_timestamp(EventTime) AT TIME ZONE 'Australia/Sydney') BETWEEN 8 AND 17 AND hour(to_timestamp(EventTime)) < 5 GROUP BY RegionID ORDER BY c DESC, RegionID LIMIT 20
;
SELECT UserID, max(moment) - min(moment) AS took, min(moment) AS first FROM (SELECT UserID, to_timestamp(EventTime) AS moment FROM hits WHERE CounterID = 62) AS x GROUP BY UserID ORDER BY took DESC, UserID LIMIT 50
;
-- An index of all days with their start and their end in local time, joined with moments.
SELECT days.day, count(*) FROM hits JOIN (SELECT DISTINCT EventDate, make_date(EventDate) AS day FROM hits) AS days ON to_timestamp(EventTime)::DATE = days.day GROUP BY days.day ORDER BY days.day
;
-- DuckDB takes the first 02:30 on the next day, if the day before is in summer. PostgreSQL always takes the second one, as we do.
-- DuckDB: x::TIMESTAMPTZ + INTERVAL '1 day' → (x::TIMESTAMPTZ::TIMESTAMP + INTERVAL '1 day')::TIMESTAMPTZ
SELECT x::TIMESTAMPTZ, x::TIMESTAMPTZ::DATE::TIMESTAMPTZ, x::TIMESTAMPTZ + INTERVAL '1 day', x::TIMESTAMPTZ + INTERVAL '24 hours', x::TIMESTAMPTZ - INTERVAL '5 months', x::TIMESTAMPTZ AT TIME ZONE 'UTC'
FROM (VALUES ('2024-03-30 02:30'), ('2024-03-31 01:59:59'), ('2024-03-31 03:00'), ('2024-10-26 02:30'), ('2024-10-27 00:00'), ('2024-10-27 12:00'), ('1969-12-31 23:59:59.5'), ('2024-07-01 12:00+09'), ('2024-07-01 12:00 Asia/Tokyo')) AS t(x)
