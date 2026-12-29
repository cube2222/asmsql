-- As in PostgreSQL and DuckDB
SELECT department, percentile_cont(0.5) WITHIN GROUP (ORDER BY salary) AS median, percentile_cont(0.9) WITHIN GROUP (ORDER BY salary) AS p90, percentile_disc(0.5) WITHIN GROUP (ORDER BY salary) AS disc FROM employees GROUP BY department ORDER BY department
-- department | median | p90 | disc
-- board | 300000.0 | 300000.0 | 300000
-- sales | 90000.0 | 138000.0 | 90000
-- tech | 130000.0 | 168000.0 | 120000
;
-- As in PostgreSQL and DuckDB
SELECT percentile_cont(ARRAY[0.25, 0.5, 0.75]) WITHIN GROUP (ORDER BY amount) AS quartiles FROM orders
-- quartiles
-- [15.5, 45.1, 80.0]
;
-- As in DuckDB
SELECT department, median(salary) AS median, quantile_cont(salary, 0.9) AS p90, mode() WITHIN GROUP (ORDER BY salary) AS usual FROM employees GROUP BY department ORDER BY department
-- department | median | p90 | usual
-- board | 300000.0 | 300000.0 | 300000
-- sales | 90000.0 | 138000.0 | 90000
-- tech | 130000.0 | 168000.0 | 95000
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT name, salary, ntile(4) OVER (ORDER BY salary DESC, id) AS quartile, round(percent_rank() OVER (ORDER BY salary)::numeric, 3) AS pr, cume_dist() OVER (ORDER BY salary) AS cd FROM employees ORDER BY salary DESC, id
-- name | salary | quartile | pr | cd
-- Zoe | 300000 | 1 | 1.000 | 1.0
-- Xia | 180000 | 1 | 0.857 | 0.875
-- Yan | 150000 | 2 | 0.714 | 0.75
-- Uma | 140000 | 2 | 0.571 | 0.625
-- Tom | 120000 | 3 | 0.429 | 0.5
-- Sue | 95000 | 3 | 0.286 | 0.375
-- Will | 90000 | 4 | 0.000 | 0.25
-- Vic | 90000 | 4 | 0.000 | 0.25
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT department, count(*) AS n, round(avg(salary), 2) AS average, round(stddev(salary), 2) AS deviation, min(salary), max(salary) FROM employees GROUP BY department HAVING count(*) > 1 ORDER BY average DESC
-- department | n | average | deviation | min(salary) | max(salary)
-- tech | 4 | 133750.0 | 35910.77 | 95000 | 180000
-- sales | 3 | 110000.0 | 34641.02 | 90000 | 150000
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH q AS (SELECT percentile_cont(0.25) WITHIN GROUP (ORDER BY value) AS q1, percentile_cont(0.75) WITHIN GROUP (ORDER BY value) AS q3 FROM readings)
SELECT r.sensor, r.ts, r.value FROM readings r CROSS JOIN q WHERE r.value > q.q3 + 1.5 * (q.q3 - q.q1) OR r.value < q.q1 - 1.5 * (q.q3 - q.q1) ORDER BY r.ts
-- sensor | ts | value
-- b | 2024-06-01 00:45:00 | 99.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sensor, ts, value, round(((value - avg(value) OVER (PARTITION BY sensor)) / nullif(stddev_samp(value) OVER (PARTITION BY sensor), 0))::numeric, 2) AS z FROM readings WHERE value IS NOT NULL ORDER BY sensor, ts
-- sensor | ts | value | z
-- a | 2024-06-01 00:00:00 | 10.0 | -1.21
-- a | 2024-06-01 00:10:00 | 11.5 | -0.36
-- a | 2024-06-01 00:50:00 | 14.0 | 1.07
-- a | 2024-06-01 01:00:00 | 13.0 | 0.50
-- b | 2024-06-01 00:05:00 | 20.5 | -0.50
-- b | 2024-06-01 00:15:00 | 20.5 | -0.50
-- b | 2024-06-01 00:45:00 | 99.0 | 1.50
-- b | 2024-06-01 01:05:00 | 21.0 | -0.49
;
-- As in PostgreSQL
SELECT width_bucket(salary, 0, 300000, 6) AS bucket, count(*) AS n, min(salary), max(salary) FROM employees GROUP BY 1 ORDER BY 1
-- bucket | n | min(salary) | max(salary)
-- 2 | 3 | 90000 | 95000
-- 3 | 2 | 120000 | 140000
-- 4 | 2 | 150000 | 180000
-- 7 | 1 | 300000 | 300000
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT floor(amount / 50) * 50 AS bucket, count(*) AS n, repeat('#', count(*)::int) AS bar FROM orders WHERE amount IS NOT NULL GROUP BY 1 ORDER BY 1
-- bucket | n | bar
-- 0.0 | 6 | ######
-- 50.0 | 2 | ##
-- 250.0 | 1 | #
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT CASE WHEN salary < 100000 THEN '< 100k' WHEN salary BETWEEN 100000 AND 149999 THEN '100k-150k' ELSE '150k+' END AS band, count(*) AS people, round(count(*) * 100.0 / sum(count(*)) OVER (), 1) AS pct FROM employees GROUP BY 1 ORDER BY min(salary)
-- band | people | pct
-- < 100k | 3 | 37.5
-- 100k-150k | 2 | 25.0
-- 150k+ | 3 | 37.5
;
-- As in DuckDB
SELECT avg(score) AS mean, avg(coalesce(score, 0)) AS with_zero, count(*) - count(score) AS missing, sum(score) / count(score) AS by_hand FROM scores
-- mean | with_zero | missing | by_hand
-- 78.83333333333333 | 67.57142857142857 | 1 | 78.83333333333333
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT corr(i.quantity, i.price) IS NOT NULL AS has_corr, regr_slope(i.price, i.quantity) < 100 AS slope_ok FROM items i
-- has_corr | slope_ok
-- true | true
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT student, score, rank() OVER (ORDER BY score DESC) AS rank, dense_rank() OVER (ORDER BY score DESC) AS dense, row_number() OVER (ORDER BY score DESC, student) AS row FROM scores WHERE score IS NOT NULL AND subject = 'math' ORDER BY student
-- student | score | rank | dense | row
-- ann | 90 | 1 | 1 | 1
-- bob | 60 | 3 | 2 | 3
-- cid | 90 | 1 | 1 | 2
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT exp(avg(ln(price))) AS geometric_mean, sqrt(avg(price * price)) AS rms FROM items
-- geometric_mean | rms
-- 24.13403072626577 | 31.295914270076853
