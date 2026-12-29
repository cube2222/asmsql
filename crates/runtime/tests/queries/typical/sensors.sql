-- As in PostgreSQL, DuckDB and DataFusion
SELECT d.name, date_trunc('hour', m.ts) AS hour, min(temp) AS low, round(avg(temp)::numeric, 2) AS average, max(temp) AS high, count(*) AS n FROM measurements m JOIN devices d ON d.id = m.device GROUP BY 1, 2 ORDER BY 1, 2
-- name | hour | low | average | high | n
-- cellar | 2024-07-01 00:00:00 | 17.0 | 18.00 | 19.0 | 4
-- kitchen-1 | 2024-07-01 00:00:00 | 21.5 | 26.69 | 32.5 | 4
-- kitchen-1 | 2024-07-01 01:00:00 | 22.0 | 22.00 | 22.0 | 1
-- kitchen-1 | 2024-07-01 02:00:00 | 22.25 | 22.25 | 22.25 | 1
-- kitchen-2 | 2024-07-01 00:00:00 | 20.0 | 20.25 | 20.5 | 2
-- kitchen-2 | 2024-07-01 01:00:00 | 20.5 | 20.50 | 20.5 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT DISTINCT ON (device) device, ts, temp, battery FROM measurements ORDER BY device, ts DESC
-- device | ts | temp | battery
-- 1 | 2024-07-01 02:00:00 | 22.25 | 0.96
-- 2 | 2024-07-01 01:30:00 | 20.5 | 0.19
-- 3 | 2024-07-01 00:50:00 | 17.5 | 0.79
;
-- As in PostgreSQL and DuckDB
SELECT d.name, m.ts, m.battery FROM devices d LEFT JOIN LATERAL (SELECT ts, battery FROM measurements WHERE device = d.id ORDER BY ts DESC LIMIT 1) m ON true WHERE m.battery < 0.8 OR m.battery IS NULL ORDER BY d.name
-- name | ts | battery
-- cellar | 2024-07-01 00:50:00 | 0.79
-- kitchen-2 | 2024-07-01 01:30:00 | 0.19
-- roof | NULL | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT device, ts, temp, temp - lag(temp) OVER (PARTITION BY device ORDER BY ts) AS change, extract(epoch FROM ts - lag(ts) OVER (PARTITION BY device ORDER BY ts)) / 60 AS minutes FROM measurements ORDER BY device, ts
-- device | ts | temp | change | minutes
-- 1 | 2024-07-01 00:00:00 | 21.5 | NULL | NULL
-- 1 | 2024-07-01 00:15:00 | 21.75 | 0.25 | 15.0
-- 1 | 2024-07-01 00:30:00 | 31.0 | 9.25 | 15.0
-- 1 | 2024-07-01 00:45:00 | 32.5 | 1.5 | 15.0
-- 1 | 2024-07-01 01:00:00 | 22.0 | -10.5 | 15.0
-- 1 | 2024-07-01 02:00:00 | 22.25 | 0.25 | 60.0
-- 2 | 2024-07-01 00:00:00 | 20.0 | NULL | NULL
-- 2 | 2024-07-01 00:30:00 | 20.5 | 0.5 | 30.0
-- 2 | 2024-07-01 01:30:00 | 20.5 | 0.0 | 60.0
-- 3 | 2024-07-01 00:05:00 | 17.0 | NULL | NULL
-- 3 | 2024-07-01 00:20:00 | 18.5 | 1.5 | 15.0
-- 3 | 2024-07-01 00:35:00 | 19.0 | 0.5 | 15.0
-- 3 | 2024-07-01 00:50:00 | 17.5 | -1.5 | 15.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT m.device, m.ts, m.temp FROM measurements m JOIN devices d ON d.id = m.device AND m.temp > d.max_temp ORDER BY m.ts, m.device
-- device | ts | temp
-- 3 | 2024-07-01 00:20:00 | 18.5
-- 1 | 2024-07-01 00:30:00 | 31.0
-- 3 | 2024-07-01 00:35:00 | 19.0
-- 1 | 2024-07-01 00:45:00 | 32.5
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH flagged AS (
  SELECT m.device, m.ts, m.temp > d.max_temp AS is_hot, row_number() OVER (PARTITION BY m.device ORDER BY m.ts) - row_number() OVER (PARTITION BY m.device, m.temp > d.max_temp ORDER BY m.ts) AS grp FROM measurements m JOIN devices d ON d.id = m.device
)
SELECT device, min(ts) AS started, max(ts) AS ended, count(*) AS readings FROM flagged WHERE is_hot GROUP BY device, grp ORDER BY device, started
-- device | started | ended | readings
-- 1 | 2024-07-01 00:30:00 | 2024-07-01 00:45:00 | 2
-- 3 | 2024-07-01 00:20:00 | 2024-07-01 00:35:00 | 2
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT slot, d.id, m.temp FROM generate_series(TIMESTAMP '2024-07-01 00:00:00', TIMESTAMP '2024-07-01 01:00:00', INTERVAL '15 minutes') AS s(slot) CROSS JOIN devices d LEFT JOIN measurements m ON m.device = d.id AND m.ts = slot WHERE d.room = 'kitchen' ORDER BY d.id, slot
-- slot | id | temp
-- 2024-07-01 00:00:00 | 1 | 21.5
-- 2024-07-01 00:15:00 | 1 | 21.75
-- 2024-07-01 00:30:00 | 1 | 31.0
-- 2024-07-01 00:45:00 | 1 | 32.5
-- 2024-07-01 01:00:00 | 1 | 22.0
-- 2024-07-01 00:00:00 | 2 | 20.0
-- 2024-07-01 00:15:00 | 2 | NULL
-- 2024-07-01 00:30:00 | 2 | 20.5
-- 2024-07-01 00:45:00 | 2 | NULL
-- 2024-07-01 01:00:00 | 2 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT device, count(*) AS got, 13 - count(*) AS missing, round(100.0 * count(*) / 13, 1) AS pct FROM measurements WHERE ts BETWEEN '2024-07-01 00:00:00' AND '2024-07-01 03:00:00' GROUP BY device ORDER BY device
-- device | got | missing | pct
-- 1 | 6 | 7 | 46.2
-- 2 | 3 | 10 | 23.1
-- 3 | 4 | 9 | 30.8
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT device, ts, temp, avg(temp) OVER (PARTITION BY device ORDER BY ts RANGE BETWEEN INTERVAL '30 minutes' PRECEDING AND CURRENT ROW) AS smoothed FROM measurements ORDER BY device, ts
-- device | ts | temp | smoothed
-- 1 | 2024-07-01 00:00:00 | 21.5 | 21.5
-- 1 | 2024-07-01 00:15:00 | 21.75 | 21.625
-- 1 | 2024-07-01 00:30:00 | 31.0 | 24.75
-- 1 | 2024-07-01 00:45:00 | 32.5 | 28.416666666666668
-- 1 | 2024-07-01 01:00:00 | 22.0 | 28.5
-- 1 | 2024-07-01 02:00:00 | 22.25 | 22.25
-- 2 | 2024-07-01 00:00:00 | 20.0 | 20.0
-- 2 | 2024-07-01 00:30:00 | 20.5 | 20.25
-- 2 | 2024-07-01 01:30:00 | 20.5 | 20.5
-- 3 | 2024-07-01 00:05:00 | 17.0 | 17.0
-- 3 | 2024-07-01 00:20:00 | 18.5 | 17.75
-- 3 | 2024-07-01 00:35:00 | 19.0 | 18.166666666666668
-- 3 | 2024-07-01 00:50:00 | 17.5 | 18.333333333333332
;
-- As in PostgreSQL and DuckDB
WITH g AS (
  SELECT device, slot, (SELECT temp FROM measurements m WHERE m.device = d.device AND m.ts <= slot ORDER BY m.ts DESC LIMIT 1) AS before, (SELECT temp FROM measurements m WHERE m.device = d.device AND m.ts >= slot ORDER BY m.ts LIMIT 1) AS after
  FROM (SELECT DISTINCT device FROM measurements) d CROSS JOIN generate_series(TIMESTAMP '2024-07-01 00:00:00', TIMESTAMP '2024-07-01 01:00:00', INTERVAL '20 minutes') AS s(slot)
)
SELECT device, slot, before, after, (before + after) / 2 AS middle FROM g ORDER BY device, slot
-- device | slot | before | after | middle
-- 1 | 2024-07-01 00:00:00 | 21.5 | 21.5 | 21.5
-- 1 | 2024-07-01 00:20:00 | 21.75 | 31.0 | 26.375
-- 1 | 2024-07-01 00:40:00 | 31.0 | 32.5 | 31.75
-- 1 | 2024-07-01 01:00:00 | 22.0 | 22.0 | 22.0
-- 2 | 2024-07-01 00:00:00 | 20.0 | 20.0 | 20.0
-- 2 | 2024-07-01 00:20:00 | 20.0 | 20.5 | 20.25
-- 2 | 2024-07-01 00:40:00 | 20.5 | 20.5 | 20.5
-- 2 | 2024-07-01 01:00:00 | 20.5 | 20.5 | 20.5
-- 3 | 2024-07-01 00:00:00 | NULL | 17.0 | NULL
-- 3 | 2024-07-01 00:20:00 | 18.5 | 18.5 | 18.5
-- 3 | 2024-07-01 00:40:00 | 19.0 | 17.5 | 18.25
-- 3 | 2024-07-01 01:00:00 | 17.5 | NULL | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT device, sum(temp * extract(epoch FROM next_ts - ts)) / sum(extract(epoch FROM next_ts - ts)) AS weighted FROM (SELECT device, ts, temp, lead(ts) OVER (PARTITION BY device ORDER BY ts) AS next_ts FROM measurements) t WHERE next_ts IS NOT NULL GROUP BY device ORDER BY device
-- device | weighted
-- 1 | 24.34375
-- 2 | 20.333333333333332
-- 3 | 18.166666666666668
;
-- As in PostgreSQL
SELECT device, regr_slope(battery, extract(epoch FROM ts)) * 3600 AS per_hour, regr_count(battery, extract(epoch FROM ts)) AS n FROM measurements GROUP BY device ORDER BY device
-- device | per_hour | n
-- 1 | -0.014000000000000012 | 6
-- 2 | -0.20714285714285718 | 3
-- 3 | -0.016000000000000018 | 4
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.ts, a.temp AS one, b.temp AS other, abs(a.temp - b.temp) AS difference FROM measurements a JOIN measurements b ON a.ts = b.ts AND a.device < b.device ORDER BY a.ts
-- ts | one | other | difference
-- 2024-07-01 00:00:00 | 21.5 | 20.0 | 1.5
-- 2024-07-01 00:30:00 | 31.0 | 20.5 | 10.5
;
-- As in PostgreSQL and DuckDB
SELECT device, percentile_cont(0.5) WITHIN GROUP (ORDER BY temp) AS median, percentile_cont(0.95) WITHIN GROUP (ORDER BY temp) AS p95, stddev_pop(temp) AS deviation FROM measurements GROUP BY device ORDER BY device
-- device | median | p95 | deviation
-- 1 | 22.125 | 32.125 | 4.680782223327873
-- 2 | 20.5 | 20.5 | 0.23570226039551584
-- 3 | 18.0 | 18.924999999999997 | 0.7905694150420949
;
-- As in DuckDB
SELECT time_bucket(INTERVAL '30 minutes', ts) AS bucket, count(*) AS n, arg_max(device, temp) AS hottest, max(temp) AS temp FROM measurements GROUP BY bucket ORDER BY bucket
-- bucket | n | hottest | temp
-- 2024-07-01 00:00:00 | 5 | 1 | 21.75
-- 2024-07-01 00:30:00 | 5 | 1 | 32.5
-- 2024-07-01 01:00:00 | 1 | 1 | 22.0
-- 2024-07-01 01:30:00 | 1 | 2 | 20.5
-- 2024-07-01 02:00:00 | 1 | 1 | 22.25
;
-- As in PostgreSQL and DataFusion
SELECT date_bin('30 minutes', ts, TIMESTAMP '2001-01-01') AS bucket, avg(humidity) AS humidity FROM measurements GROUP BY 1 ORDER BY 1
-- bucket | humidity
-- 2024-07-01 00:00:00 | 54.4
-- 2024-07-01 00:30:00 | 56.0
-- 2024-07-01 01:00:00 | 44.0
-- 2024-07-01 01:30:00 | 51.0
-- 2024-07-01 02:00:00 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT device, bool_or(battery < 0.2) AS needs_battery, bool_and(humidity IS NOT NULL) AS is_complete, min(ts) FILTER (WHERE temp > 30) AS first_hot FROM measurements GROUP BY device ORDER BY device
-- device | needs_battery | is_complete | first_hot
-- 1 | false | false | 2024-07-01 00:30:00
-- 2 | true | true | NULL
-- 3 | false | true | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT d.room, string_agg(DISTINCT d.name, ', ' ORDER BY d.name) AS devices, count(m.ts) AS readings, coalesce(max(m.ts)::text, 'never') AS last_seen FROM devices d LEFT JOIN measurements m ON m.device = d.id GROUP BY d.room ORDER BY d.room
-- room | devices | readings | last_seen
-- cellar | cellar | 4 | 2024-07-01 00:50:00
-- kitchen | kitchen-1, kitchen-2 | 9 | 2024-07-01 02:00:00
-- outside | roof | 0 | never
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT device, ts, temp FROM (SELECT *, ntile(2) OVER (PARTITION BY device ORDER BY ts) AS half, row_number() OVER (PARTITION BY device ORDER BY ts) % 2 AS keep FROM measurements) t WHERE keep = 1 ORDER BY device, ts
-- device | ts | temp
-- 1 | 2024-07-01 00:00:00 | 21.5
-- 1 | 2024-07-01 00:30:00 | 31.0
-- 1 | 2024-07-01 01:00:00 | 22.0
-- 2 | 2024-07-01 00:00:00 | 20.0
-- 2 | 2024-07-01 01:30:00 | 20.5
-- 3 | 2024-07-01 00:05:00 | 17.0
-- 3 | 2024-07-01 00:35:00 | 19.0
