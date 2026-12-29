-- As in PostgreSQL and DataFusion
SELECT cust_no, initcap(trim(split_part(cust_name, ',', 2))) || ' ' || initcap(trim(split_part(cust_name, ',', 1))) AS name FROM legacy ORDER BY cust_no
-- cust_no | name
-- 000123 | Hans Müller
-- 000124 | John Smith
-- 000125 | Pat O'Neil
-- 000127 | NULL
-- A00126 | Ewa Kowalska
;
-- As in PostgreSQL
SELECT cust_no, to_date(created, 'DD.MM.YYYY') AS created FROM legacy WHERE created <> '00.00.0000' ORDER BY cust_no
-- cust_no | created
-- 000123 | 2019-12-31
-- 000124 | 2020-02-01
-- 000125 | 2021-06-15
-- A00126 | 2020-02-29
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT cust_no, CASE WHEN balance = '' THEN NULL ELSE replace(replace(balance, '.', ''), ',', '.')::numeric(12, 2) END AS balance FROM legacy ORDER BY cust_no
-- cust_no | balance
-- 000123 | 1234.50
-- 000124 | -17.00
-- 000125 | 0.00
-- 000127 | 12.50
-- A00126 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT cust_no, upper(active) IN ('Y', '1', 'T') AS is_active, active::boolean AS as_boolean FROM legacy ORDER BY cust_no
-- cust_no | is_active | as_boolean
-- 000123 | true | true
-- 000124 | false | false
-- 000125 | true | true
-- 000127 | true | true
-- A00126 | true | true
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT cust_no, flags & 1 = 1 AS is_vip, flags & 2 > 0 AS has_newsletter, flags >> 2 AS rest FROM legacy ORDER BY cust_no
-- cust_no | is_vip | has_newsletter | rest
-- 000123 | true | false | 1
-- 000124 | false | false | 0
-- 000125 | true | true | 0
-- 000127 | true | false | 0
-- A00126 | false | false | 2
;
-- As in PostgreSQL and DuckDB
SELECT cust_no, trim(note) AS note FROM legacy CROSS JOIN LATERAL unnest(string_to_array(notes, ';')) AS n(note) ORDER BY cust_no, note
-- cust_no | note
-- 000123 | newsletter
-- 000123 | vip
-- 000125 | newsletter
-- A00126 | call back
-- A00126 | vip
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT nullif(trim(cust_name), '') AS name, count(*) AS n FROM legacy GROUP BY 1 HAVING nullif(trim(cust_name), '') IS NULL
-- name | n
-- NULL | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT count(*) AS total, count(*) FILTER (WHERE cust_no ~ '^\d+$') AS numeric_ids, count(*) FILTER (WHERE created ~ '^\d{2}\.\d{2}\.\d{4}$' AND created <> '00.00.0000') AS dates, count(*) FILTER (WHERE balance = '') AS no_balance FROM legacy
-- total | numeric_ids | dates | no_balance
-- 5 | 4 | 4 | 0
;
-- As in DuckDB and DataFusion
SELECT cust_no, TRY_CAST(ltrim(cust_no, '0') AS INTEGER) AS id FROM legacy ORDER BY cust_no
-- cust_no | id
-- 000123 | 123
-- 000124 | 124
-- 000125 | 125
-- 000127 | 127
-- A00126 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT coalesce(nullif(notes, ''), '-') AS notes, length(cust_name) AS len, cust_no FROM legacy ORDER BY cust_no
-- notes | len | cust_no
-- vip;newsletter | 12 | 000123
-- - | 11 | 000124
-- newsletter | 11 | 000125
-- - | NULL | 000127
-- call back; vip | 13 | A00126
;
-- As in DuckDB and DataFusion
SELECT ifnull(notes, 'none') AS notes, cust_no FROM legacy ORDER BY cust_no
-- notes | cust_no
-- vip;newsletter | 000123
-- none | 000124
-- newsletter | 000125
-- none | 000127
-- call back; vip | A00126
;
-- Differs: `nvl` is from Oracle, and only DataFusion has it as well
-- As in DataFusion
SELECT nvl(notes, 'none') AS notes, cust_no FROM legacy ORDER BY cust_no
-- notes | cust_no
-- vip;newsletter | 000123
-- none | 000124
-- newsletter | 000125
-- none | 000127
-- call back; vip | A00126
;
-- As in DuckDB
SELECT name, if(salary > 100000, 'high', 'normal') AS band FROM employees ORDER BY id
-- name | band
-- Zoe | high
-- Yan | high
-- Xia | high
-- Will | normal
-- Vic | normal
-- Uma | high
-- Tom | high
-- Sue | normal
;
-- Differs: a function of SQL Server and Snowflake
SELECT name, iif(salary > 100000, 'high', 'normal') AS band FROM employees ORDER BY id
-- name | band
-- Zoe | high
-- Yan | high
-- Xia | high
-- Will | normal
-- Vic | normal
-- Uma | high
-- Tom | high
-- Sue | normal
;
-- Differs: a function of Oracle, Snowflake and Spark
SELECT name, decode(department, 'sales', 1, 'tech', 2, 0) AS code FROM employees ORDER BY id
-- name | code
-- Zoe | 0
-- Yan | 1
-- Xia | 2
-- Will | 1
-- Vic | 1
-- Uma | 2
-- Tom | 2
-- Sue | 2
;
-- Differs: an aggregate of Oracle, Snowflake and Redshift
SELECT department, listagg(name, ', ') WITHIN GROUP (ORDER BY name) AS names FROM employees GROUP BY department ORDER BY department
-- department | names
-- board | Zoe
-- sales | Vic, Will, Yan
-- tech | Sue, Tom, Uma, Xia
;
-- Differs: as in SQL Server
SELECT department, string_agg(name, ', ') WITHIN GROUP (ORDER BY name) AS names FROM employees GROUP BY department ORDER BY department
-- department | names
-- board | Zoe
-- sales | Vic, Will, Yan
-- tech | Sue, Tom, Uma, Xia
;
-- As in DuckDB
SELECT department, group_concat(name, ', ' ORDER BY name) AS names FROM employees GROUP BY department ORDER BY department
-- department | names
-- board | Zoe
-- sales | Vic, Will, Yan
-- tech | Sue, Tom, Uma, Xia
;
-- Differs: `dateadd` is from SQL Server, Snowflake and Redshift
SELECT DATEDIFF('day', hired, DATE '2024-01-01') AS days, dateadd('month', 3, hired) AS later FROM employees ORDER BY id
-- days | later
-- 5113 | 2010-04-01
-- 4217 | 2012-09-15
-- 3958 | 2013-06-01
-- 1503 | 2020-02-20
-- 1402 | 2020-05-29
-- 2004 | 2018-10-07
-- 1086 | 2021-04-10
-- 93 | 2023-12-30
;
-- As in DuckDB
SELECT date_diff('day', hired, DATE '2024-01-01') AS days, date_add(hired, INTERVAL 3 MONTH) AS later FROM employees ORDER BY id
-- days | later
-- 5113 | 2010-04-01
-- 4217 | 2012-09-15
-- 3958 | 2013-06-01
-- 1503 | 2020-02-20
-- 1402 | 2020-05-29
-- 2004 | 2018-10-07
-- 1086 | 2021-04-10
-- 93 | 2023-12-30
;
-- Differs: `date_format` is from MySQL, and only DataFusion has it as well
-- As in DataFusion
SELECT date_format(hired, '%Y-%m') AS month FROM employees ORDER BY id
-- month
-- 2010-01
-- 2012-06
-- 2013-03
-- 2019-11
-- 2020-02
-- 2018-07
-- 2021-01
-- 2023-09
;
-- As in DuckDB
SELECT strftime(hired, '%Y-%m') AS month, strftime('%d.%m.%Y', hired) AS german FROM employees ORDER BY id
-- month | german
-- 2010-01 | 01.01.2010
-- 2012-06 | 15.06.2012
-- 2013-03 | 01.03.2013
-- 2019-11 | 20.11.2019
-- 2020-02 | 29.02.2020
-- 2018-07 | 07.07.2018
-- 2021-01 | 10.01.2021
-- 2023-09 | 30.09.2023
;
-- As in DuckDB
SELECT substr(name, 1, 1) AS first, instr(name, 'a') AS a_at, len(name) AS size, char_length(name) AS characters FROM employees ORDER BY id
-- first | a_at | size | characters
-- Z | 0 | 3 | 3
-- Y | 2 | 3 | 3
-- X | 3 | 3 | 3
-- W | 0 | 4 | 4
-- V | 0 | 3 | 3
-- U | 3 | 3 | 3
-- T | 0 | 3 | 3
-- S | 0 | 3 | 3
;
-- Differs: functions of SQL Server
SELECT charindex('a', name) AS a_at, replicate('-', 3) AS line, name FROM employees ORDER BY id
-- a_at | line | name
-- 0 | --- | Zoe
-- 2 | --- | Yan
-- 3 | --- | Xia
-- 0 | --- | Will
-- 0 | --- | Vic
-- 3 | --- | Uma
-- 0 | --- | Tom
-- 0 | --- | Sue
;
-- As in DuckDB
SELECT name, year(hired) AS y, month(hired) AS m, day(hired) AS d, dayofweek(hired) AS dow, quarter(hired) AS q, week(hired) AS w FROM employees ORDER BY id
-- name | y | m | d | dow | q | w
-- Zoe | 2010 | 1 | 1 | 5 | 1 | 53
-- Yan | 2012 | 6 | 15 | 5 | 2 | 24
-- Xia | 2013 | 3 | 1 | 5 | 1 | 9
-- Will | 2019 | 11 | 20 | 3 | 4 | 47
-- Vic | 2020 | 2 | 29 | 6 | 1 | 9
-- Uma | 2018 | 7 | 7 | 6 | 3 | 27
-- Tom | 2021 | 1 | 10 | 0 | 1 | 1
-- Sue | 2023 | 9 | 30 | 6 | 3 | 39
;
-- Differs: as in SQL Server
SELECT TOP 3 name, salary FROM employees ORDER BY salary DESC, id
-- name | salary
-- Zoe | 300000
-- Xia | 180000
-- Yan | 150000
;
-- Differs: as in MySQL, and DataFusion returns the same
-- As in DataFusion
SELECT name FROM employees ORDER BY salary DESC, id LIMIT 2, 3
-- name
-- Yan
-- Uma
-- Tom
;
-- As in PostgreSQL and DuckDB
SELECT name FROM employees ORDER BY id OFFSET 2 ROWS FETCH NEXT 3 ROWS ONLY
-- name
-- Xia
-- Will
-- Vic
;
-- Differs: `MINUS` is `EXCEPT` in Oracle
SELECT name, salary FROM employees MINUS SELECT name, salary FROM employees WHERE department = 'sales' ORDER BY name
-- name | salary
-- Sue | 95000
-- Tom | 120000
-- Uma | 140000
-- Xia | 180000
-- Zoe | 300000
;
-- Differs: as in BigQuery, and DataFusion returns the same
-- As in DataFusion
SELECT safe_cast(balance AS INTEGER) AS balance FROM legacy ORDER BY cust_no
-- balance
-- NULL
-- NULL
-- NULL
-- NULL
-- NULL
;
-- As in DuckDB
SELECT countif(salary > 100000) AS high, count_if(salary <= 100000) AS others FROM employees
-- high | others
-- 5 | 3
;
-- As in DuckDB and DataFusion
SELECT * REPLACE (upper(name) AS name) FROM employees ORDER BY id LIMIT 2
-- id | name | manager_id | department | salary | hired
-- 1 | ZOE | NULL | board | 300000 | 2010-01-01
-- 2 | YAN | 1 | sales | 150000 | 2012-06-15
;
-- As in DuckDB and DataFusion
SELECT * EXCEPT (manager_id, hired) FROM employees ORDER BY id LIMIT 2
-- id | name | department | salary
-- 1 | Zoe | board | 300000
-- 2 | Yan | sales | 150000
;
-- As in DuckDB
SELECT any_value(name) IS NOT NULL AS has_name, approx_count_distinct(department) AS departments, max_by(name, salary) AS top, min_by(name, hired) AS first FROM employees
-- has_name | departments | top | first
-- true | 3 | Zoe | Zoe
;
-- Differs: functions of Snowflake and Teradata
SELECT zeroifnull(amount) AS amount, nullifzero(user_id) AS user_id FROM orders ORDER BY id LIMIT 3
-- amount | user_id
-- 25.00 | 1
-- 99.90 | 1
-- 15.50 | 2
;
-- Differs: `truncate` is from MySQL
SELECT name, greatest(salary, 100000) AS at_least, sign(salary - 100000) AS sign, ceiling(salary / 7.0) AS up, round(salary / 7.0, 2) AS rounded, truncate(salary / 7.0, 1) AS cut FROM employees ORDER BY id LIMIT 3
-- name | at_least | sign | up | rounded | cut
-- Zoe | 300000 | 1 | 42858.0 | 42857.14 | 42857.1
-- Yan | 150000 | 1 | 21429.0 | 21428.57 | 21428.5
-- Xia | 180000 | 1 | 25715.0 | 25714.29 | 25714.2
;
-- As in DuckDB
SELECT split(notes, ';')[1] AS first_note, cust_no FROM legacy ORDER BY cust_no
-- first_note | cust_no
-- vip | 000123
-- NULL | 000124
-- newsletter | 000125
-- NULL | 000127
-- call back | A00126
;
-- Differs: a function of SQL Server
SELECT name, isnull(manager_id, 0) AS manager FROM employees ORDER BY id
-- name | manager
-- Zoe | 0
-- Yan | 1
-- Xia | 1
-- Will | 2
-- Vic | 2
-- Uma | 3
-- Tom | 3
-- Sue | 6
;
-- As in DuckDB
SELECT concat_ws(' / ', name, department, NULL) AS label, concat(name, NULL, '!') AS shout, lcase(name) AS low, ucase(name) AS up FROM employees ORDER BY id LIMIT 2
-- label | shout | low | up
-- Zoe / board | Zoe! | zoe | ZOE
-- Yan / sales | Yan! | yan | YAN
;
-- As in DuckDB and DataFusion
SELECT TRY_CAST('2024-02-30' AS DATE) IS NULL AS broken
-- broken
-- true
;
-- As in DuckDB and DataFusion
SELECT `name` FROM employees ORDER BY `id` LIMIT 1
-- name
-- Zoe
;
-- As in DuckDB and DataFusion
SELECT date_part('dow', hired) AS dow, datepart('year', hired) AS y, date_trunc('quarter', hired) AS q, hired::timestamp AS ts FROM employees ORDER BY id LIMIT 2
-- dow | y | q | ts
-- 5 | 2010 | 2010-01-01 00:00:00 | 2010-01-01 00:00:00
-- 5 | 2012 | 2012-04-01 00:00:00 | 2012-06-15 00:00:00
;
-- Differs: `add_months` keeps the last day of a month, as in Oracle and Snowflake
SELECT name, add_months(hired, 3) AS later, last_day(hired) AS month_end, eomonth(hired, 1) AS next_end FROM employees ORDER BY id
-- name | later | month_end | next_end
-- Zoe | 2010-04-01 | 2010-01-31 | 2010-02-28
-- Yan | 2012-09-15 | 2012-06-30 | 2012-07-31
-- Xia | 2013-06-01 | 2013-03-31 | 2013-04-30
-- Will | 2020-02-20 | 2019-11-30 | 2019-12-31
-- Vic | 2020-05-31 | 2020-02-29 | 2020-03-31
-- Uma | 2018-10-07 | 2018-07-31 | 2018-08-31
-- Tom | 2021-04-10 | 2021-01-31 | 2021-02-28
-- Sue | 2023-12-31 | 2023-09-30 | 2023-10-31
;
-- Differs: as in MySQL
SELECT name, date_format(hired, '%W, %e %M %Y') AS day, date_format(TIMESTAMP '2024-01-02 03:04:05', '%Y-%m-%d %H:%i:%s') AS moment FROM employees ORDER BY id LIMIT 3
-- name | day | moment
-- Zoe | Friday, 1 January 2010 | 2024-01-02 03:04:05
-- Yan | Friday, 15 June 2012 | 2024-01-02 03:04:05
-- Xia | Friday, 1 March 2013 | 2024-01-02 03:04:05
;
-- Differs: as in SQL Server
SELECT DATEDIFF(day, hired, DATE '2024-01-01') AS days, DATEADD(year, 1, hired) AS anniversary, DATEPART(quarter, hired) AS q, DATETRUNC(month, hired)::DATE AS month, DATEDIFF(yy, hired, '2024-06-01') AS years FROM employees ORDER BY id
-- days | anniversary | q | month | years
-- 5113 | 2011-01-01 | 1 | 2010-01-01 | 14
-- 4217 | 2013-06-15 | 2 | 2012-06-01 | 12
-- 3958 | 2014-03-01 | 1 | 2013-03-01 | 11
-- 1503 | 2020-11-20 | 4 | 2019-11-01 | 5
-- 1402 | 2021-02-28 | 1 | 2020-02-01 | 4
-- 2004 | 2019-07-07 | 3 | 2018-07-01 | 6
-- 1086 | 2022-01-10 | 1 | 2021-01-01 | 3
-- 93 | 2024-09-30 | 3 | 2023-09-01 | 1
;
-- Differs: as in MySQL, where the later day comes first
SELECT name, datediff(DATE '2024-01-01', hired) AS days, date_sub(hired, INTERVAL 1 MONTH) AS before FROM employees ORDER BY id
-- name | days | before
-- Zoe | 5113 | 2009-12-01
-- Yan | 4217 | 2012-05-15
-- Xia | 3958 | 2013-02-01
-- Will | 1503 | 2019-10-20
-- Vic | 1402 | 2020-01-29
-- Uma | 2004 | 2018-06-07
-- Tom | 1086 | 2020-12-10
-- Sue | 93 | 2023-08-30
;
-- Differs: as in SQL Server
SELECT TOP (2) department, count(*) AS n, stdev(salary) AS deviation, isnull(string_agg(name, ', ') WITHIN GROUP (ORDER BY name DESC), '-') AS names FROM employees GROUP BY department ORDER BY n DESC, department
-- department | n | deviation | names
-- tech | 4 | 35910.7690440254 | Xia, Uma, Tom, Sue
-- sales | 3 | 34641.016151377546 | Yan, Will, Vic
;
-- Differs: as in Snowflake
SELECT department, listagg(DISTINCT left(name, 1), '') WITHIN GROUP (ORDER BY left(name, 1)) AS letters, div0(sum(manager_id), count(*) - count(*)) AS nothing, booland_agg(salary > 90000) AS all_high FROM employees GROUP BY department ORDER BY department
-- department | letters | nothing | all_high
-- board | Z | NULL | true
-- sales | VWY | 0.0 | false
-- tech | STUX | 0.0 | true
;
-- Differs: as in Oracle and Snowflake
-- As in DataFusion
SELECT name, nvl(m, 'nobody') AS manager, nvl2(m, 'has one', 'has none') AS state FROM (SELECT e.id, e.name, m.name AS m FROM employees e LEFT JOIN employees m ON m.id = e.manager_id) t ORDER BY id
-- name | manager | state
-- Zoe | nobody | has none
-- Yan | Zoe | has one
-- Xia | Zoe | has one
-- Will | Yan | has one
-- Vic | Yan | has one
-- Uma | Xia | has one
-- Tom | Xia | has one
-- Sue | Uma | has one
;
-- Differs: null is the same as null, as in Oracle
SELECT name, decode(manager_id, NULL, 'top', 1, 'below the top', 'further down') AS level FROM employees ORDER BY id
-- name | level
-- Zoe | top
-- Yan | below the top
-- Xia | below the top
-- Will | further down
-- Vic | further down
-- Uma | further down
-- Tom | further down
-- Sue | further down
;
-- Differs: as in BigQuery
SELECT format_date('%b %Y', hired) AS month, count(*) AS n, logical_or(salary > 100000) AS any_high, safe_divide(sum(salary), count(manager_id)) AS per_report FROM employees GROUP BY month, date_trunc('month', hired) ORDER BY date_trunc('month', hired)
-- month | n | any_high | per_report
-- Jan 2010 | 1 | true | NULL
-- Jun 2012 | 1 | true | 150000.0
-- Mar 2013 | 1 | true | 180000.0
-- Jul 2018 | 1 | true | 140000.0
-- Nov 2019 | 1 | false | 90000.0
-- Feb 2020 | 1 | false | 90000.0
-- Jan 2021 | 1 | true | 120000.0
-- Sep 2023 | 1 | false | 95000.0
;
-- Differs: as in BigQuery
SELECT parse_date('%d.%m.%Y', nullif(created, '00.00.0000')) AS created, regexp_contains(cust_no, '^\d+$') AS is_number FROM legacy ORDER BY cust_no
-- created | is_number
-- 2019-12-31 | true
-- 2020-02-01 | true
-- 2021-06-15 | true
-- NULL | true
-- 2020-02-29 | false
;
-- Differs: as in SQL Server and MySQL
SELECT name, locate('a', name) AS at, mid(name, 2, 2) AS inner_part, '[' || space(2) || ']' AS spaces, char(65) AS letter FROM employees ORDER BY id LIMIT 3
-- name | at | inner_part | spaces | letter
-- Zoe | 0 | oe | [  ] | A
-- Yan | 2 | an | [  ] | A
-- Xia | 3 | ia | [  ] | A
;
-- As in PostgreSQL and DataFusion
SELECT name FROM employees WHERE hired >= '20200101' AND name != 'Tom' ORDER BY id
-- name
-- Vic
-- Sue
;
-- As in DuckDB
SELECT year(hired) AS year, group_concat(name) AS names FROM (SELECT * FROM employees ORDER BY id) AS e GROUP BY year ORDER BY year
-- year | names
-- 2010 | Zoe
-- 2012 | Yan
-- 2013 | Xia
-- 2018 | Uma
-- 2019 | Will
-- 2020 | Vic
-- 2021 | Tom
-- 2023 | Sue
;
-- As in PostgreSQL
SELECT to_char(DATE '20240131', 'YYYY-MM') AS month, '20240131 10:20'::TIMESTAMP AS moment
-- month | moment
-- 2024-01 | 2024-01-31 10:20:00
