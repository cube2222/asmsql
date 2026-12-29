-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.name, b.name AS other, round((2 * 6371 * asin(sqrt(power(sin(radians(b.lat - a.lat) / 2), 2) + cos(radians(a.lat)) * cos(radians(b.lat)) * power(sin(radians(b.lon - a.lon) / 2), 2))))::numeric, 1) AS km FROM places a JOIN places b ON a.id < b.id WHERE a.city = b.city ORDER BY km, a.name
-- name | other | km
-- Central Station | Old Town | 2.4
-- Brandenburg Gate | Alexanderplatz | 2.5
-- Central Station | Airport | 7.4
-- Old Town | Airport | 9.8
;
-- As in DuckDB
SELECT name, round((6371 * acos(least(1, cos(radians(52.23)) * cos(radians(lat)) * cos(radians(lon) - radians(21.01)) + sin(radians(52.23)) * sin(radians(lat)))))::numeric, 2) AS km FROM places ORDER BY km LIMIT 3
-- name | km
-- Central Station | 0.48
-- Old Town | 2.20
-- Airport | 7.73
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT name FROM places WHERE lat BETWEEN 52.1 AND 52.3 AND lon BETWEEN 20.9 AND 21.1 ORDER BY name
-- name
-- Airport
-- Central Station
-- Old Town
;
-- As in DuckDB
SELECT p.name, n.name AS nearest, n.d FROM places p CROSS JOIN LATERAL (SELECT q.name, round((power(q.lat - p.lat, 2) + power(q.lon - p.lon, 2))::numeric, 6) AS d FROM places q WHERE q.id <> p.id ORDER BY power(q.lat - p.lat, 2) + power(q.lon - p.lon, 2) LIMIT 1) n ORDER BY p.id
-- name | nearest | d
-- Central Station | Old Town | 0.001
-- Old Town | Central Station | 0.001
-- Airport | Central Station | 0.005
-- Brandenburg Gate | Alexanderplatz | 0.001
-- Alexanderplatz | Brandenburg Gate | 0.001
-- Eiffel Tower | Brandenburg Gate | 136.218
-- Null Island | Eiffel Tower | 2392.408
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT city, count(*) AS n, avg(lat) AS lat, avg(lon) AS lon, max(lat) - min(lat) AS height FROM places WHERE city IS NOT NULL GROUP BY city ORDER BY city
-- city | n | lat | lon | height
-- Berlin | 2 | 52.5191 | 13.39545 | 0.00560000000000116
-- Paris | 1 | 48.8584 | 2.2945 | 0.0
-- Warsaw | 3 | 52.214733333333335 | 20.994200000000003 | 0.08399999999999608
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT floor(lat / 5) * 5 AS lat_cell, floor(lon / 5) * 5 AS lon_cell, count(*) AS n, string_agg(name, ', ' ORDER BY name) AS names FROM places GROUP BY 1, 2 ORDER BY 1, 2
-- lat_cell | lon_cell | n | names
-- 0.0 | 0.0 | 1 | Null Island
-- 45.0 | 0.0 | 1 | Eiffel Tower
-- 50.0 | 10.0 | 2 | Alexanderplatz, Brandenburg Gate
-- 50.0 | 20.0 | 3 | Airport, Central Station, Old Town
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, name, lat = 0 AND lon = 0 AS is_missing, lat NOT BETWEEN -90 AND 90 OR lon NOT BETWEEN -180 AND 180 AS is_invalid FROM places ORDER BY id
-- id | name | is_missing | is_invalid
-- 1 | Central Station | false | false
-- 2 | Old Town | false | false
-- 3 | Airport | false | false
-- 4 | Brandenburg Gate | false | false
-- 5 | Alexanderplatz | false | false
-- 6 | Eiffel Tower | false | false
-- 7 | Null Island | true | false
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH legs AS (SELECT trip, ts, lat, lon, lag(lat) OVER w AS plat, lag(lon) OVER w AS plon, lag(ts) OVER w AS pts FROM tracks WINDOW w AS (PARTITION BY trip ORDER BY ts)),
d AS (SELECT trip, extract(epoch FROM ts - pts) AS s, 2 * 6371000 * asin(sqrt(power(sin(radians(lat - plat) / 2), 2) + cos(radians(plat)) * cos(radians(lat)) * power(sin(radians(lon - plon) / 2), 2))) AS m FROM legs WHERE plat IS NOT NULL)
SELECT trip, round(sum(m)::numeric, 0) AS metres, sum(s) AS seconds, round((sum(m) / sum(s) * 3.6)::numeric, 1) AS kmh FROM d GROUP BY trip ORDER BY trip
-- trip | metres | seconds | kmh
-- 1 | 2419 | 720.0 | 12.1
-- 2 | 2481 | 1800.0 | 5.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT trip, ts, round((degrees(atan2(sin(radians(nlon - lon)) * cos(radians(nlat)), cos(radians(lat)) * sin(radians(nlat)) - sin(radians(lat)) * cos(radians(nlat)) * cos(radians(nlon - lon)))) + 360)::numeric % 360, 0) AS bearing FROM (SELECT *, lead(lat) OVER w AS nlat, lead(lon) OVER w AS nlon FROM tracks WINDOW w AS (PARTITION BY trip ORDER BY ts)) t WHERE nlat IS NOT NULL ORDER BY trip, ts
-- trip | ts | bearing
-- 1 | 2024-05-01 12:00:00 | 25
-- 1 | 2024-05-01 12:05:00 | 10
-- 2 | 2024-05-01 08:00:00 | 75
;
-- As in DuckDB and DataFusion
SELECT name, trunc(abs(lat)) || '° ' || trunc((abs(lat) - trunc(abs(lat))) * 60) || ''' ' || CASE WHEN lat >= 0 THEN 'N' ELSE 'S' END AS latitude FROM places WHERE id < 4 ORDER BY id
-- name | latitude
-- Central Station | 52.0° 13.0' N
-- Old Town | 52.0° 14.0' N
-- Airport | 52.0° 9.0' N
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT split_part(s, ',', 1)::float AS lat, split_part(s, ',', 2)::float AS lon FROM (VALUES ('52.5,13.25'), ('48.75, 2.5')) AS t(s) ORDER BY 1
-- lat | lon
-- 48.75 | 2.5
-- 52.5 | 13.25
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT count(*) FILTER (WHERE (py < y) <> (qy < y) AND x < (qx - px) * (y - py) / (qy - py) + px) % 2 = 1 AS is_inside FROM (VALUES (0, 0, 4, 0), (4, 0, 4, 4), (4, 4, 0, 4), (0, 4, 0, 0)) AS edges(px, py, qx, qy), (VALUES (1.5, 2.5)) AS point(x, y)
-- is_inside
-- true
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT 'POINT(' || lon || ' ' || lat || ')' AS wkt FROM places WHERE city = 'Berlin' ORDER BY id
-- wkt
-- POINT(13.3777 52.5163)
-- POINT(13.4132 52.5219)
;
-- As in PostgreSQL and DataFusion
SELECT (regexp_match(wkt, 'POINT\(([-\d.]+) ([-\d.]+)\)'))[1]::float AS lon, (regexp_match(wkt, 'POINT\(([-\d.]+) ([-\d.]+)\)'))[2]::float AS lat FROM (VALUES ('POINT(21.5 52.25)')) AS t(wkt)
-- lon | lat
-- 21.5 | 52.25
