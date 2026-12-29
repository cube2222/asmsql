-- Tables: hits
-- Times of the day, without the date

-- DuckDB: date_trunc('hour', make_timestamp(EventTime * 1000000)::TIME) → date_trunc('hour', make_timestamp(EventTime * 1000000))::TIME
SELECT date_trunc('hour', make_timestamp(EventTime * 1000000)::TIME) AS hour, count(*), count(DISTINCT UserID) FROM hits GROUP BY hour ORDER BY hour
;
SELECT RegionID, count(*), min(time), max(time) FROM (SELECT RegionID, make_timestamp(EventTime * 1000000)::TIME AS time FROM hits) WHERE time BETWEEN '09:30' AND TIME '17:00:00' GROUP BY RegionID ORDER BY count(*) DESC, RegionID LIMIT 20
;
-- Around midnight.
SELECT count(*), count(DISTINCT time), min(time + INTERVAL '3 hours'), max(time + INTERVAL '3 hours') FROM (SELECT make_timestamp(EventTime * 1000000)::TIME AS time FROM hits) WHERE time >= '22:30' OR time < '01:15'
;
-- A quarter of an hour of any day, and the day it was last like that.
SELECT time_bucket(INTERVAL '15 minutes', t::TIME) AS quarter, max(t::DATE), count(*) FROM (SELECT make_timestamp(EventTime * 1000000) AS t, SearchPhrase FROM hits WHERE SearchPhrase <> '') GROUP BY quarter ORDER BY quarter
;
SELECT UserID, t::DATE + max(t::TIME) AS last, date_diff('minute', min(t::TIME), max(t::TIME)) AS minutes FROM (SELECT UserID, make_timestamp(EventTime * 1000000) AS t FROM hits) GROUP BY UserID, t::DATE HAVING count(*) > 500 ORDER BY minutes DESC, UserID, last LIMIT 50
;
-- With nanoseconds, which only `TIME_NS` keeps
SELECT RegionID, count(DISTINCT time), min(time), max(time), max(time::VARCHAR) FROM (SELECT RegionID, make_timestamp_ns(EventTime * 1000000000 + RegionID)::TIME_NS AS time FROM hits) AS t GROUP BY RegionID ORDER BY count(*) DESC, RegionID LIMIT 20
