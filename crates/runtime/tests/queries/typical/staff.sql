-- As in PostgreSQL, DuckDB and DataFusion
SELECT e.name, h.salary, h.valid_from FROM employees e JOIN salary_history h ON h.employee = e.id AND DATE '2022-06-01' BETWEEN h.valid_from AND coalesce(h.valid_to, DATE '9999-12-31') ORDER BY e.name
-- name | salary | valid_from
-- Tom | 120000 | 2021-01-10
-- Vic | 90000 | 2021-07-01
-- Will | 80000 | 2021-01-01
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT employee, valid_from, salary, salary - lag(salary) OVER (PARTITION BY employee ORDER BY valid_from) AS raise, round(100.0 * (salary - lag(salary) OVER (PARTITION BY employee ORDER BY valid_from)) / lag(salary) OVER (PARTITION BY employee ORDER BY valid_from), 1) AS pct FROM salary_history ORDER BY employee, valid_from
-- employee | valid_from | salary | raise | pct
-- 4 | 2019-11-20 | 70000 | NULL | NULL
-- 4 | 2021-01-01 | 80000 | 10000 | 14.3
-- 4 | 2023-01-01 | 90000 | 10000 | 12.5
-- 5 | 2020-02-29 | 75000 | NULL | NULL
-- 5 | 2021-07-01 | 90000 | 15000 | 20.0
-- 7 | 2021-01-10 | 120000 | NULL | NULL
-- 8 | 2023-09-30 | 95000 | NULL | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.employee, a.valid_to, b.valid_from FROM salary_history a JOIN salary_history b ON b.employee = a.employee AND b.valid_from > a.valid_from WHERE b.valid_from <> a.valid_to + 1 ORDER BY 1, 2
-- employee | valid_to | valid_from
-- 4 | 2020-12-31 | 2023-01-01
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT date_trunc('year', hired)::date AS year, count(*) AS hired, sum(count(*)) OVER (ORDER BY date_trunc('year', hired)) AS headcount FROM employees GROUP BY date_trunc('year', hired) ORDER BY year
-- year | hired | headcount
-- 2010-01-01 | 1 | 1
-- 2012-01-01 | 1 | 2
-- 2013-01-01 | 1 | 3
-- 2018-01-01 | 1 | 4
-- 2019-01-01 | 1 | 5
-- 2020-01-01 | 1 | 6
-- 2021-01-01 | 1 | 7
-- 2023-01-01 | 1 | 8
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT name, department, salary, avg(salary) OVER (PARTITION BY department) AS average, salary - avg(salary) OVER (PARTITION BY department) AS difference, rank() OVER (PARTITION BY department ORDER BY salary DESC) AS place FROM employees ORDER BY department, place, name
-- name | department | salary | average | difference | place
-- Zoe | board | 300000 | 300000.0 | 0.0 | 1
-- Yan | sales | 150000 | 110000.0 | 40000.0 | 1
-- Vic | sales | 90000 | 110000.0 | -20000.0 | 2
-- Will | sales | 90000 | 110000.0 | -20000.0 | 2
-- Xia | tech | 180000 | 133750.0 | 46250.0 | 1
-- Uma | tech | 140000 | 133750.0 | 6250.0 | 2
-- Tom | tech | 120000 | 133750.0 | -13750.0 | 3
-- Sue | tech | 95000 | 133750.0 | -38750.0 | 4
;
-- As in PostgreSQL and DuckDB
SELECT department, max(salary) - min(salary) AS spread, max(salary)::numeric / min(salary) AS ratio FROM employees GROUP BY department HAVING count(*) > 1 ORDER BY department
-- department | spread | ratio
-- sales | 60000 | 1.6666666666666667
-- tech | 85000 | 1.894736842105263
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT e.name FROM employees e WHERE e.salary > (SELECT avg(salary) FROM employees x WHERE x.department = e.department) ORDER BY e.name
-- name
-- Uma
-- Xia
-- Yan
;
-- As in PostgreSQL and DuckDB
SELECT e.name, a.kind, a.first_day, a.last_day, (SELECT count(*) FROM generate_series(a.first_day, coalesce(a.last_day, DATE '2024-03-31'), INTERVAL '1 day') AS d WHERE extract(isodow FROM d) < 6) AS workdays FROM absences a JOIN employees e ON e.id = a.employee ORDER BY e.name, a.first_day
-- name | kind | first_day | last_day | workdays
-- Sue | holiday | 2024-02-28 | 2024-03-04 | 4
-- Tom | parental | 2024-01-15 | NULL | 55
-- Vic | holiday | 2024-03-29 | 2024-04-05 | 6
-- Will | holiday | 2024-03-01 | 2024-03-08 | 6
-- Will | sick | 2024-03-18 | 2024-03-18 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT d::date AS day, count(a.employee) AS away, string_agg(e.name, ', ' ORDER BY e.name) AS who FROM generate_series(DATE '2024-02-28', DATE '2024-03-05', INTERVAL '1 day') AS s(d) LEFT JOIN absences a ON d BETWEEN a.first_day AND coalesce(a.last_day, d) LEFT JOIN employees e ON e.id = a.employee GROUP BY d ORDER BY d
-- day | away | who
-- 2024-02-28 | 2 | Sue, Tom
-- 2024-02-29 | 2 | Sue, Tom
-- 2024-03-01 | 3 | Sue, Tom, Will
-- 2024-03-02 | 3 | Sue, Tom, Will
-- 2024-03-03 | 3 | Sue, Tom, Will
-- 2024-03-04 | 3 | Sue, Tom, Will
-- 2024-03-05 | 2 | Tom, Will
;
-- As in PostgreSQL
SELECT a.employee, b.employee AS other, greatest(a.first_day, b.first_day) AS from_day, least(coalesce(a.last_day, DATE '2024-12-31'), coalesce(b.last_day, DATE '2024-12-31')) AS to_day FROM absences a JOIN absences b ON a.employee < b.employee AND (a.first_day, coalesce(a.last_day, DATE '2024-12-31') + 1) OVERLAPS (b.first_day, coalesce(b.last_day, DATE '2024-12-31') + 1) ORDER BY 1, 2, 3
-- employee | other | from_day | to_day
-- 4 | 7 | 2024-03-01 | 2024-03-08
-- 4 | 7 | 2024-03-18 | 2024-03-18
-- 4 | 8 | 2024-03-01 | 2024-03-04
-- 5 | 7 | 2024-03-29 | 2024-04-05
-- 7 | 8 | 2024-02-28 | 2024-03-04
;
-- As in PostgreSQL
SELECT name, hired, extract(year FROM age(DATE '2024-07-07', hired))::int AS years, CASE WHEN extract(month FROM hired) = 7 AND extract(day FROM hired) = 7 THEN 'today' ELSE to_char(hired, 'DD Mon') END AS anniversary FROM employees ORDER BY hired
-- name | hired | years | anniversary
-- Zoe | 2010-01-01 | 14 | 01 Jan
-- Yan | 2012-06-15 | 12 | 15 Jun
-- Xia | 2013-03-01 | 11 | 01 Mar
-- Uma | 2018-07-07 | 6 | today
-- Will | 2019-11-20 | 4 | 20 Nov
-- Vic | 2020-02-29 | 4 | 29 Feb
-- Tom | 2021-01-10 | 3 | 10 Jan
-- Sue | 2023-09-30 | 0 | 30 Sep
;
-- As in PostgreSQL
SELECT width_bucket(salary, 80000, 200000, 4) AS band, count(*) AS n, min(salary), max(salary), array_agg(name ORDER BY name) AS names FROM employees GROUP BY band ORDER BY band
-- band | n | min(salary) | max(salary) | names
-- 1 | 3 | 90000 | 95000 | [Sue, Vic, Will]
-- 2 | 1 | 120000 | 120000 | [Tom]
-- 3 | 2 | 140000 | 150000 | [Uma, Yan]
-- 4 | 1 | 180000 | 180000 | [Xia]
-- 5 | 1 | 300000 | 300000 | [Zoe]
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT name, salary, sum(salary) OVER (ORDER BY hired) AS payroll, count(*) OVER (ORDER BY hired) AS people, avg(salary) OVER (ORDER BY hired ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS around FROM employees ORDER BY hired
-- name | salary | payroll | people | around
-- Zoe | 300000 | 300000 | 1 | 225000.0
-- Yan | 150000 | 450000 | 2 | 210000.0
-- Xia | 180000 | 630000 | 3 | 156666.66666666666
-- Uma | 140000 | 770000 | 4 | 136666.66666666666
-- Will | 90000 | 860000 | 5 | 106666.66666666667
-- Vic | 90000 | 950000 | 6 | 100000.0
-- Tom | 120000 | 1070000 | 7 | 101666.66666666667
-- Sue | 95000 | 1165000 | 8 | 107500.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT m.name AS manager, count(e.id) AS direct, coalesce(sum(e.salary), 0) AS cost FROM employees m LEFT JOIN employees e ON e.manager_id = m.id GROUP BY m.id, m.name ORDER BY direct DESC, m.name
-- manager | direct | cost
-- Xia | 2 | 260000
-- Yan | 2 | 180000
-- Zoe | 2 | 330000
-- Uma | 1 | 95000
-- Sue | 0 | 0
-- Tom | 0 | 0
-- Vic | 0 | 0
-- Will | 0 | 0
;
-- Differs: the fraction counts as it's written, so 0.9 * 7 is exactly 6.3
SELECT percentile_cont(ARRAY[0.1, 0.5, 0.9]) WITHIN GROUP (ORDER BY salary) AS deciles, mode() WITHIN GROUP (ORDER BY department) AS largest FROM employees
-- deciles | largest
-- [90000.0, 130000.0, 216000.0] | tech
;
-- As in PostgreSQL
SELECT name, split_part(name, ' ', 1), hired + INTERVAL '6 months' AS end_of_trial, (date_trunc('month', hired + INTERVAL '6 months') + INTERVAL '1 month - 1 day')::date AS last_of_month FROM employees WHERE hired > '2020-01-01' ORDER BY hired
-- name | split_part(name, ' ', 1) | end_of_trial | last_of_month
-- Vic | Vic | 2020-08-29 | 2020-08-31
-- Tom | Tom | 2021-07-10 | 2021-07-31
-- Sue | Sue | 2024-03-30 | 2024-03-31
;
-- As in DuckDB and DataFusion
SELECT department, count(*) FILTER (WHERE hired >= DATE '2020-01-01') AS recent, count(*) AS total, (count(*) FILTER (WHERE hired >= DATE '2020-01-01'))::float / count(*) AS share FROM employees GROUP BY department ORDER BY share DESC, department
-- department | recent | total | share
-- tech | 2 | 4 | 0.5
-- sales | 1 | 3 | 0.33333334
-- board | 0 | 1 | 0.0
;
-- As in PostgreSQL and DuckDB
SELECT employee, count(*) AS days, count(DISTINCT kind) AS kinds FROM absences, generate_series(first_day, coalesce(last_day, first_day), INTERVAL '1 day') AS d WHERE extract(year FROM d) = 2024 GROUP BY employee ORDER BY employee
-- employee | days | kinds
-- 4 | 9 | 2
-- 5 | 8 | 1
-- 7 | 1 | 1
-- 8 | 6 | 1
