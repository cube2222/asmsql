-- As in PostgreSQL and DataFusion
SELECT id, split_part(line, ' ', 1) AS ip, (regexp_match(line, '"([A-Z]+) ([^ ]+)'))[1] AS method, (regexp_match(line, '"([A-Z]+) ([^ ]+)'))[2] AS path, (regexp_match(line, '" (\d{3}) '))[1]::int AS status FROM logs WHERE line LIKE '%HTTP/%' ORDER BY id
-- id | ip | method | path | status
-- 1 | 10.0.0.1 | GET | /index.html | 200
-- 2 | 10.0.0.2 | POST | /api/login | 401
-- 3 | 10.0.0.1 | GET | /api/users?id=5&full=true | 200
-- 4 | 192.168.1.77 | GET | /missing | 404
;
-- As in DuckDB
SELECT id, regexp_extract(line, '^(\S+)', 1) AS ip, regexp_extract(line, '"(\w+) (\S+)', 1) AS method, regexp_extract(line, '"(\w+) (\S+)', 2) AS path, CAST(regexp_extract(line, '" (\d+) ', 1) AS INTEGER) AS status FROM logs WHERE line LIKE '%HTTP/%' ORDER BY id
-- id | ip | method | path | status
-- 1 | 10.0.0.1 | GET | /index.html | 200
-- 2 | 10.0.0.2 | POST | /api/login | 401
-- 3 | 10.0.0.1 | GET | /api/users?id=5&full=true | 200
-- 4 | 192.168.1.77 | GET | /missing | 404
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT status, count(*) AS hits, sum(bytes) AS bytes FROM (
  SELECT split_part(split_part(line, '" ', 2), ' ', 1) AS status, nullif(split_part(split_part(line, '" ', 2), ' ', 2), '-')::bigint AS bytes FROM logs WHERE line LIKE '%HTTP/1.1"%') t GROUP BY status ORDER BY hits DESC, status
-- status | hits | bytes
-- 200 | 2 | 3072
-- 401 | 1 | 57
-- 404 | 1 | NULL
;
-- As in PostgreSQL
SELECT id, to_timestamp(substring(line FROM '\[([^\] ]+)'), 'DD/Mon/YYYY:HH24:MI:SS') AT TIME ZONE 'UTC' AS ts FROM logs WHERE line LIKE '%[%]%' ORDER BY id
-- id | ts
-- 1 | 2024-03-01 10:00:01
-- 2 | 2024-03-01 10:00:02
-- 3 | 2024-03-01 10:01:00
-- 4 | 2024-03-01 11:15:09
;
-- As in PostgreSQL
SELECT id, substring(line FROM '\d+\.\d+\.\d+\.\d+') AS ip, line ~ 'ERROR|WARN' AS is_problem, line ~* 'timed out' AS timed_out FROM logs ORDER BY id
-- id | ip | is_problem | timed_out
-- 1 | 10.0.0.1 | false | false
-- 2 | 10.0.0.2 | false | false
-- 3 | 10.0.0.1 | false | false
-- 4 | 192.168.1.77 | false | false
-- 5 | NULL | true | true
-- 6 | NULL | false | false
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, split_part(line, ' ', 1)::timestamptz AT TIME ZONE 'UTC' AS ts, split_part(line, ' ', 2) AS level, rtrim(split_part(line, ' ', 3), ':') AS component, substring(line FROM position(': ' IN line) + 2) AS message FROM logs WHERE line NOT LIKE '%HTTP/%' ORDER BY id
-- id | ts | level | component | message
-- 5 | 2024-03-01 12:00:00 | ERROR | db | connection timed out after 3000 ms (attempt=2)
-- 6 | 2024-03-01 12:00:05 | INFO | web | started
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT regexp_replace(line, '\d+', 'N', 'g') AS shape, count(*) AS n FROM logs GROUP BY 1 ORDER BY n DESC, shape
-- shape | n
-- N-N-NTN:N:NZ ERROR db: connection timed out after N ms (attempt=N) | 1
-- N-N-NTN:N:NZ INFO web: started | 1
-- N.N.N.N - - [N/Mar/N:N:N:N +N] "GET /api/users?id=N&full=true HTTP/N.N" N N | 1
-- N.N.N.N - - [N/Mar/N:N:N:N +N] "GET /index.html HTTP/N.N" N N | 1
-- N.N.N.N - - [N/Mar/N:N:N:N +N] "GET /missing HTTP/N.N" N - | 1
-- N.N.N.N - bob [N/Mar/N:N:N:N +N] "POST /api/login HTTP/N.N" N N | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, split_part(split_part(url, '://', 2), '/', 1) AS host, '/' || split_part(split_part(split_part(url, '://', 2), '/', 2) || '/' || split_part(split_part(url, '://', 2), '/', 3), '?', 1) AS path FROM events WHERE url IS NOT NULL ORDER BY id
-- id | host | path
-- 1 | shop.test | /products/7
-- 2 | shop.test | /cart/
-- 3 | shop.test | /checkout
-- 4 | shop.test | //
-- 5 | shop.test | /products/8
-- 6 | shop.test | /cart/
-- 7 | blog.test | /posts/hello-world#comments
-- 8 | shop.test | /products/7
-- 9 | shop.test | /checkout
-- 11 | shop.test | /products/9
-- 12 | shop.test | /cart/
-- 13 | shop.test | /checkout
-- 14 | shop.test | /products/7
;
-- As in PostgreSQL
SELECT id, substring(url FROM '^(?:https?://)?([^/?#]+)') AS host, substring(url FROM 'utm_source=([^&]*)') AS source, substring(url FROM '[?&]step=(\d+)')::int AS step FROM events ORDER BY id
-- id | host | source | step
-- 1 | shop.test | mail | NULL
-- 2 | shop.test | NULL | NULL
-- 3 | shop.test | NULL | 3
-- 4 | shop.test | NULL | NULL
-- 5 | shop.test | ads | NULL
-- 6 | shop.test | NULL | NULL
-- 7 | blog.test | NULL | NULL
-- 8 | shop.test | NULL | NULL
-- 9 | shop.test | NULL | 1
-- 10 | NULL | NULL | NULL
-- 11 | shop.test | ads | NULL
-- 12 | shop.test | NULL | NULL
-- 13 | shop.test | NULL | 2
-- 14 | shop.test | NULL | NULL
;
-- As in PostgreSQL
SELECT coalesce(substring(url FROM 'utm_source=([^&#]+)'), 'direct') AS source, count(*) AS views, count(DISTINCT user_id) AS visitors FROM events GROUP BY 1 ORDER BY 2 DESC, 1
-- source | views | visitors
-- direct | 11 | 5
-- ads | 2 | 2
-- mail | 1 | 1
;
-- As in PostgreSQL and DuckDB
SELECT id, split_part(p, '=', 1) AS name, split_part(p, '=', 2) AS value FROM events CROSS JOIN LATERAL unnest(string_to_array(split_part(url, '?', 2), '&')) AS u(p) WHERE url LIKE '%?%' ORDER BY id, name
-- id | name | value
-- 1 | utm_campaign | spring
-- 1 | utm_source | mail
-- 3 | step | 3
-- 5 | utm_source | ads
-- 9 | coupon | 
-- 9 | step | 1
-- 11 | utm_source | ads
-- 11 | x | 1
-- 13 | step | 2
;
-- As in PostgreSQL and DuckDB
SELECT id, regexp_split_to_table(split_part(url, '?', 2), '&') AS param FROM events WHERE strpos(url, '?') > 0 ORDER BY 1, 2
-- id | param
-- 1 | utm_campaign=spring
-- 1 | utm_source=mail
-- 3 | step=3
-- 5 | utm_source=ads
-- 9 | coupon=
-- 9 | step=1
-- 11 | utm_source=ads
-- 11 | x=1
-- 13 | step=2
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT lower(split_part(email, '@', 2)) AS domain, count(*) AS n FROM users WHERE email IS NOT NULL GROUP BY 1 ORDER BY n DESC, domain
-- domain | n
-- example.com | 3
-- mail.test | 2
-- corp.test | 1
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT date_trunc('minute', ts) AS minute, count(*) AS n FROM events GROUP BY 1 HAVING count(*) >= 1 ORDER BY n DESC, minute LIMIT 3
-- minute | n
-- 2024-03-01 09:00:00 | 1
-- 2024-03-01 09:05:00 | 1
-- 2024-03-01 09:10:00 | 1
;
-- As in PostgreSQL and DataFusion
SELECT name, initcap(lower(name)) AS title, split_part(name, ' ', 1) AS first, CASE WHEN position(' ' IN name) > 0 THEN split_part(name, ' ', -1) END AS last, length(name) - length(replace(name, ' ', '')) + 1 AS words, upper(left(name, 1)) || '.' AS initial FROM users ORDER BY id
-- name | title | first | last | words | initial
-- Ann Lee | Ann Lee | Ann | Lee | 2 | A.
-- Bob Stone | Bob Stone | Bob | Stone | 2 | B.
-- Cid | Cid | Cid | NULL | 1 | C.
-- Dora Mae Fox | Dora Mae Fox | Dora | Fox | 3 | D.
-- Eve | Eve | Eve | NULL | 1 | E.
-- Finn O'Hara | Finn O'Hara | Finn | O'Hara | 2 | F.
-- Gus | Gus | Gus | NULL | 1 | G.
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT word, count(*) AS n FROM (SELECT unnest(string_to_array(lower(name), ' ')) AS word FROM products) w WHERE length(word) > 2 GROUP BY word ORDER BY n DESC, word
-- word | n
-- clock | 1
-- desk | 1
-- lamp | 1
-- mug | 1
-- notebook | 1
-- old | 1
-- red | 1
-- tea | 1
-- towel | 1
;
-- As in PostgreSQL and DuckDB
SELECT p.name, t.tag FROM products p, unnest(string_to_array(p.tags, ',')) AS t(tag) ORDER BY p.name, t.tag
-- name | tag
-- Desk Lamp | desk
-- Desk Lamp | lamp
-- Notebook A5 | paper
-- Old Clock | clock
-- Old Clock | gift
-- Red Mug | gift
-- Red Mug | mug
-- Red Mug | red
;
-- As in PostgreSQL and DuckDB
SELECT p.name, t.tag, t.nr FROM products p LEFT JOIN LATERAL unnest(string_to_array(p.tags, ',')) WITH ORDINALITY AS t(tag, nr) ON true ORDER BY p.name, t.nr
-- name | tag | nr
-- Desk Lamp | lamp | 1
-- Desk Lamp | desk | 2
-- Notebook A5 | paper | 1
-- Old Clock | clock | 1
-- Old Clock | gift | 2
-- Red Mug | red | 1
-- Red Mug | mug | 2
-- Red Mug | gift | 3
-- Tea Towel | NULL | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT tag, count(*) AS products, string_agg(name, ', ' ORDER BY name) AS names FROM (SELECT name, unnest(string_to_array(tags, ',')) AS tag FROM products) t GROUP BY tag ORDER BY products DESC, tag
-- tag | products | names
-- gift | 2 | Old Clock, Red Mug
-- clock | 1 | Old Clock
-- desk | 1 | Desk Lamp
-- lamp | 1 | Desk Lamp
-- mug | 1 | Red Mug
-- paper | 1 | Notebook A5
-- red | 1 | Red Mug
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT name FROM products WHERE 'gift' = ANY(string_to_array(tags, ',')) ORDER BY name
-- name
-- Old Clock
-- Red Mug
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT name FROM products WHERE ',' || tags || ',' LIKE '%,mug,%' OR name ILIKE '%lamp%' ORDER BY name
-- name
-- Desk Lamp
-- Red Mug
