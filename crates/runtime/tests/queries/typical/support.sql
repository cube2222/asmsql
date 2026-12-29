-- As in PostgreSQL and DuckDB
SELECT priority, count(*) AS tickets, avg(first_reply - opened) AS first_reply, percentile_cont(0.5) WITHIN GROUP (ORDER BY extract(epoch FROM closed - opened) / 3600) AS median_hours FROM tickets GROUP BY priority ORDER BY priority
-- priority | tickets | first_reply | median_hours
-- high | 2 | 00:12:30 | 6.0
-- low | 1 | 16:30:00 | 91.5
-- normal | 3 | 02:30:00 | 12.125
-- urgent | 1 | 00:10:00 | 0.5
;
-- As in PostgreSQL and DuckDB
SELECT id, subject, coalesce(closed, TIMESTAMP '2024-04-10 00:00:00') - opened AS age, closed IS NULL AS is_open FROM tickets ORDER BY age DESC
-- id | subject | age | is_open
-- 3 | API returns 429 too often | 6 days 13:00:00 | true
-- 2 | Dark mode? | 3 days 19:30:00 | false
-- 5 | Refund please | 1 day | false
-- 7 | re: Site is DOWN | 11:00:00 | true
-- 1 | Login fails with error 500 | 06:00:00 | false
-- 6 | Site is DOWN | 00:30:00 | false
-- 4 | Wrong VAT on invoice #5 | 00:15:00 | false
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, priority, first_reply - opened > CASE priority WHEN 'urgent' THEN INTERVAL '15 minutes' WHEN 'high' THEN INTERVAL '1 hour' ELSE INTERVAL '8 hours' END AS is_late FROM tickets ORDER BY id
-- id | priority | is_late
-- 1 | high | false
-- 2 | low | true
-- 3 | high | false
-- 4 | normal | NULL
-- 5 | normal | false
-- 6 | urgent | false
-- 7 | normal | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT d::date AS day, count(t.id) AS open_at_night FROM generate_series(DATE '2024-04-01', DATE '2024-04-09', INTERVAL '1 day') AS s(d) LEFT JOIN tickets t ON t.opened < d + INTERVAL '1 day' AND (t.closed IS NULL OR t.closed >= d + INTERVAL '1 day') GROUP BY d ORDER BY d
-- day | open_at_night
-- 2024-04-01 | 1
-- 2024-04-02 | 1
-- 2024-04-03 | 2
-- 2024-04-04 | 2
-- 2024-04-05 | 1
-- 2024-04-06 | 1
-- 2024-04-07 | 1
-- 2024-04-08 | 2
-- 2024-04-09 | 2
;
-- As in DuckDB and DataFusion
SELECT coalesce(team, 'nobody') AS team, count(*) AS total, count(closed) AS closed, round(100.0 * count(closed) / count(*), 0) || '%' AS done FROM tickets GROUP BY team ORDER BY total DESC, team NULLS LAST
-- team | total | closed | done
-- web | 3 | 3 | 100.0%
-- billing | 2 | 2 | 100.0%
-- api | 1 | 0 | 0.0%
-- nobody | 1 | 0 | 0.0%
;
-- As in PostgreSQL
WITH c AS (SELECT ticket, new AS status, ts, lead(ts) OVER (PARTITION BY ticket ORDER BY ts) AS until FROM ticket_changes WHERE field = 'status')
SELECT status, sum(until - ts) AS total, count(DISTINCT ticket) AS tickets FROM c WHERE until IS NOT NULL GROUP BY status ORDER BY status
-- status | total | tickets
-- open | 2 days 08:40:00 | 2
-- waiting | 1 day | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT DISTINCT ON (ticket, field) ticket, field, new, ts FROM ticket_changes ORDER BY ticket, field, ts DESC
-- ticket | field | new | ts
-- 1 | status | closed | 2024-04-01 15:00:00
-- 2 | status | closed | 2024-04-05 12:00:00
-- 3 | priority | high | 2024-04-03 12:00:00
-- 3 | status | open | 2024-04-03 11:05:00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT ticket, max(CASE WHEN field = 'status' THEN new END) AS any_status, string_agg(field || ': ' || old || ' -> ' || new, '; ' ORDER BY ts) AS history FROM ticket_changes GROUP BY ticket ORDER BY ticket
-- ticket | any_status | history
-- 1 | open | status: new -> open; status: open -> closed
-- 2 | waiting | status: new -> open; status: open -> waiting; status: waiting -> open; status: open -> closed
-- 3 | open | status: new -> open; priority: normal -> high
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT customer, count(*) AS tickets, min(opened) AS first, max(opened) AS last, count(*) FILTER (WHERE priority IN ('high', 'urgent')) AS serious FROM tickets GROUP BY customer HAVING count(*) > 1 ORDER BY tickets DESC, customer
-- customer | tickets | first | last | serious
-- Bolt SA | 3 | 2024-04-01 16:30:00 | 2024-04-09 13:00:00 | 1
-- Acme Ltd | 2 | 2024-04-01 09:00:00 | 2024-04-03 11:00:00 | 2
;
-- As in PostgreSQL and DuckDB
SELECT trim(regexp_replace(subject, '^(re|fwd?):\s*', '', 'i')) AS thread, count(*) AS n, array_agg(id ORDER BY id) AS ids FROM tickets GROUP BY 1 HAVING count(*) > 1
-- thread | n | ids
-- Site is DOWN | 2 | [6, 7]
;
-- As in PostgreSQL
SELECT id, substring(subject FROM '#(\d+)')::int AS invoice, substring(subject FROM 'error (\d+)') AS code, subject ~ '[A-Z]{3,}' AS shouts, subject LIKE '%?' AS is_question FROM tickets ORDER BY id
-- id | invoice | code | shouts | is_question
-- 1 | NULL | 500 | false | false
-- 2 | NULL | NULL | false | true
-- 3 | NULL | NULL | true | false
-- 4 | 5 | NULL | true | false
-- 5 | NULL | NULL | false | false
-- 6 | NULL | NULL | true | false
-- 7 | NULL | NULL | true | false
;
-- As in PostgreSQL and DuckDB
SELECT word, count(*) AS n FROM tickets, unnest(string_to_array(lower(regexp_replace(subject, '[^A-Za-z ]', '', 'g')), ' ')) AS w(word) WHERE length(word) > 2 AND word NOT IN ('the', 'with', 'too') GROUP BY word ORDER BY n DESC, word LIMIT 6
-- word | n
-- down | 2
-- site | 2
-- api | 1
-- dark | 1
-- error | 1
-- fails | 1
;
-- As in PostgreSQL
SELECT to_char(opened, 'Day') AS weekday, extract(isodow FROM opened) AS nr, count(*) FROM tickets GROUP BY 1, 2 ORDER BY 2
-- weekday | nr | count(*)
-- Monday    | 1 | 4
-- Tuesday   | 2 | 1
-- Wednesday | 3 | 1
-- Friday    | 5 | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, opened, CASE WHEN opened::time BETWEEN TIME '09:00' AND TIME '17:00' AND extract(isodow FROM opened) < 6 THEN 'office' ELSE 'after hours' END AS hours FROM tickets ORDER BY id
-- id | opened | hours
-- 1 | 2024-04-01 09:00:00 | office
-- 2 | 2024-04-01 16:30:00 | office
-- 3 | 2024-04-03 11:00:00 | office
-- 4 | 2024-04-05 17:45:00 | after hours
-- 5 | 2024-04-08 08:00:00 | after hours
-- 6 | 2024-04-08 09:00:00 | office
-- 7 | 2024-04-09 13:00:00 | office
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT t.id, count(c.ts) FILTER (WHERE c.new = 'open' AND c.old <> 'new') AS reopened FROM tickets t LEFT JOIN ticket_changes c ON c.ticket = t.id AND c.field = 'status' GROUP BY t.id ORDER BY reopened DESC, t.id
-- id | reopened
-- 2 | 1
-- 1 | 0
-- 3 | 0
-- 4 | 0
-- 5 | 0
-- 6 | 0
-- 7 | 0
;
-- As in PostgreSQL and DuckDB
SELECT a.id, b.id AS next, b.opened - a.closed AS after FROM tickets a JOIN LATERAL (SELECT id, opened FROM tickets b WHERE b.customer = a.customer AND b.opened > a.closed ORDER BY b.opened LIMIT 1) b ON true ORDER BY a.id
-- id | next | after
-- 1 | 3 | 1 day 20:00:00
-- 2 | 6 | 2 days 21:00:00
-- 6 | 7 | 1 day 03:30:00
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT date_trunc('week', opened)::date AS week, count(*) AS opened, count(*) FILTER (WHERE date_trunc('week', closed) = date_trunc('week', opened)) AS closed_same_week FROM tickets GROUP BY 1 ORDER BY 1
-- week | opened | closed_same_week
-- 2024-04-01 | 4 | 3
-- 2024-04-08 | 3 | 2
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, md5(customer || '|' || subject) = md5(concat(customer, '|', subject)) AS same, left(subject, 12) || CASE WHEN length(subject) > 12 THEN '...' ELSE '' END AS short FROM tickets ORDER BY id
-- id | same | short
-- 1 | true | Login fails ...
-- 2 | true | Dark mode?
-- 3 | true | API returns ...
-- 4 | true | Wrong VAT on...
-- 5 | true | Refund pleas...
-- 6 | true | Site is DOWN
-- 7 | true | re: Site is ...
