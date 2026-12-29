-- As in PostgreSQL, DuckDB and DataFusion
SELECT variant, count(DISTINCT a.visitor) AS visitors, count(DISTINCT c.visitor) AS converted, count(DISTINCT c.visitor)::float / count(DISTINCT a.visitor) AS rate FROM assignments a LEFT JOIN conversions c ON c.visitor = a.visitor AND c.ts > a.assigned WHERE a.experiment = 'button' GROUP BY variant ORDER BY variant
-- variant | visitors | converted | rate
-- a | 4 | 1 | 0.25
-- b | 5 | 3 | 0.6
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH firsts AS (SELECT DISTINCT ON (visitor, experiment) * FROM assignments ORDER BY visitor, experiment, assigned)
SELECT variant, count(*) AS n FROM firsts WHERE experiment = 'button' GROUP BY variant ORDER BY variant
-- variant | n
-- a | 4
-- b | 4
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT visitor, count(DISTINCT variant) AS variants FROM assignments GROUP BY visitor, experiment HAVING count(DISTINCT variant) > 1
-- visitor | variants
-- 6 | 2
;
-- As in DuckDB
WITH s AS (
  SELECT variant, count(*) AS n, count(*) FILTER (WHERE EXISTS (SELECT 1 FROM conversions c WHERE c.visitor = a.visitor AND c.ts >= a.assigned)) AS x FROM assignments a WHERE experiment = 'button' GROUP BY variant
), p AS (SELECT max(n) FILTER (WHERE variant = 'a') AS na, max(x) FILTER (WHERE variant = 'a') AS xa, max(n) FILTER (WHERE variant = 'b') AS nb, max(x) FILTER (WHERE variant = 'b') AS xb FROM s)
SELECT na, xa, nb, xb, (xb::float / nb - xa::float / na) / sqrt((xa + xb)::float / (na + nb) * (1 - (xa + xb)::float / (na + nb)) * (1.0 / na + 1.0 / nb)) AS z FROM p
-- na | xa | nb | xb | z
-- 4 | 1 | 5 | 3 | 1.0500000359304242
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.variant, coalesce(sum(c.value), 0) AS revenue, coalesce(sum(c.value), 0) / count(DISTINCT a.visitor) AS per_visitor, avg(c.value) AS per_order FROM assignments a LEFT JOIN conversions c ON c.visitor = a.visitor AND c.ts BETWEEN a.assigned AND a.assigned + INTERVAL '7 days' WHERE a.experiment = 'button' GROUP BY a.variant ORDER BY a.variant
-- variant | revenue | per_visitor | per_order
-- a | 20.00 | 5.0 | 20.0
-- b | 102.50 | 20.5 | 25.625
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT variant, avg(value) AS mean, var_samp(value) AS variance, count(*) AS n, avg(value) - 1.96 * stddev_samp(value) / sqrt(count(*)) AS low, avg(value) + 1.96 * stddev_samp(value) / sqrt(count(*)) AS high FROM (SELECT a.variant, a.visitor, coalesce(sum(c.value), 0)::float AS value FROM assignments a LEFT JOIN conversions c ON c.visitor = a.visitor WHERE a.experiment = 'button' GROUP BY 1, 2) t GROUP BY variant ORDER BY variant
-- variant | mean | variance | n | low | high
-- a | 5.0 | 100.0 | 4 | -4.800000000000001 | 14.8
-- b | 22.5 | 456.25 | 5 | 3.777126288948061 | 41.22287371105194
;
-- As in DuckDB and DataFusion
SELECT assigned::date AS day, count(*) FILTER (WHERE variant = 'a') AS a, count(*) FILTER (WHERE variant = 'b') AS b, abs(count(*) FILTER (WHERE variant = 'a') - count(*) FILTER (WHERE variant = 'b'))::float / count(*) AS imbalance FROM assignments WHERE experiment = 'button' GROUP BY 1 ORDER BY 1
-- day | a | b | imbalance
-- 2024-06-01 | 2 | 1 | 0.33333334
-- 2024-06-02 | 1 | 2 | 0.33333334
-- 2024-06-03 | 1 | 2 | 0.33333334
;
-- As in PostgreSQL and DuckDB
SELECT a.variant, min(c.ts - a.assigned) AS fastest, avg(c.ts - a.assigned) AS average FROM assignments a JOIN conversions c ON c.visitor = a.visitor AND c.ts > a.assigned GROUP BY a.variant ORDER BY a.variant
-- variant | fastest | average
-- a | 00:30:00 | 00:30:00
-- b | 00:01:00 | 1 day 23:32:45
-- high | 00:10:00 | 11:05:00
-- low | 00:30:00 | 00:30:00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT x.experiment, y.experiment AS other, count(*) AS both FROM assignments x JOIN assignments y ON x.visitor = y.visitor AND x.experiment < y.experiment GROUP BY 1, 2
-- experiment | other | both
-- button | price | 2
;
-- As in PostgreSQL and DuckDB
SELECT d AS day, variant, count(DISTINCT c.visitor) AS converted FROM generate_series(0, 2) AS s(d) CROSS JOIN assignments a LEFT JOIN conversions c ON c.visitor = a.visitor AND c.ts >= a.assigned AND c.ts < a.assigned + (d + 1) * INTERVAL '1 day' WHERE experiment = 'button' GROUP BY 1, 2 ORDER BY 2, 1
-- day | variant | converted
-- 0 | a | 1
-- 1 | a | 1
-- 2 | a | 1
-- 0 | b | 2
-- 1 | b | 2
-- 2 | b | 2
;
-- As in PostgreSQL and DuckDB
SELECT variant, percentile_disc(ARRAY[0.25, 0.5, 0.75]) WITHIN GROUP (ORDER BY value) AS quartiles FROM assignments a JOIN conversions c USING (visitor) GROUP BY variant ORDER BY variant
-- variant | quartiles
-- a | [20.00, 20.00, 20.00]
-- b | [10.00, 12.50, 35.00]
-- high | [5.00, 5.00, 35.00]
-- low | [20.00, 20.00, 20.00]
;
-- As in DuckDB
SELECT visitor, abs(hash(visitor)) % 2 >= 0 AS has_bucket FROM assignments ORDER BY visitor, experiment, assigned LIMIT 2
-- visitor | has_bucket
-- 1 | true
-- 1 | true
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH sums AS (SELECT variant, count(*) AS n, sum(coalesce(value, 0))::float AS s, sum(coalesce(value, 0) * coalesce(value, 0))::float AS ss FROM assignments a LEFT JOIN conversions c ON c.visitor = a.visitor WHERE experiment = 'button' GROUP BY variant)
SELECT variant, s / n AS mean, (ss - s * s / n) / (n - 1) AS variance FROM sums ORDER BY variant
-- variant | mean | variance
-- a | 5.0 | 100.0
-- b | 18.75 | 379.375
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT row_number() OVER (ORDER BY coalesce(sum(value), 0) DESC, a.visitor) AS place, a.visitor, coalesce(sum(value), 0) AS value FROM assignments a LEFT JOIN conversions c ON c.visitor = a.visitor GROUP BY a.visitor ORDER BY place LIMIT 3
-- place | visitor | value
-- 1 | 2 | 80.00
-- 2 | 4 | 50.00
-- 3 | 1 | 40.00
