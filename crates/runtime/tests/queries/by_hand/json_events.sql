-- Tables: events
-- DuckDB: unnest(items) → unnest(items::JSON[])
SELECT i->>'mode' AS mode, count(*), sum((i->>'quantity')::INT), max((i->>'price')::DOUBLE) FROM events, unnest(items) AS u(i) GROUP BY mode ORDER BY mode
;
-- DuckDB: unnest(e.items) → unnest(e.items::JSON[])
SELECT e.id, i->>'part', (i->>'quantity')::INT, (i->>'price')::DOUBLE, (i->>'returned')::DATE FROM events e, unnest(e.items) AS u(i) WHERE e.id < 3000
;
-- DuckDB: unnest(e.items) → unnest(e.items::JSON[])
SELECT customer->>'nation' AS nation, date_trunc('year', moment) AS year, sum((i->>'price')::DECIMAL(12, 2)) AS revenue FROM events e, unnest(e.items) AS u(i) WHERE i->>'mode' IN ('AIR', 'REG AIR') GROUP BY nation, year ORDER BY revenue DESC LIMIT 20
;
-- DuckDB: json_array_elements_text(tags) → unnest(tags::VARCHAR[])
SELECT tag, count(*), min(moment) FROM events, json_array_elements_text(tags) AS t(tag) GROUP BY tag ORDER BY tag
;
SELECT json_contains(tags, '"large"') AS is_large, json_contains(tags, '"say \"hi\""') AS has_quotes, count(*), avg(json_array_length(items)) FROM events GROUP BY ALL
;
SELECT id, (items->>'$[*].mode'), (items->'$[0].returned'), len(items->'$[*].part') FROM events WHERE id < 2000
;
SELECT id, (items->'$[*].quantity')::INT[] AS quantities FROM events WHERE list_contains(items->>'$[*].mode', 'MAIL') ORDER BY len(items->'$[*]') DESC, id LIMIT 30
;
SELECT key, count(*), count(DISTINCT value), min(value) FROM events, json_each(customer) GROUP BY key ORDER BY key
;
SELECT j.key, count(*), count(j.value->>'$') FROM events e, json_each(e.items, '$[0]') AS j WHERE e.id % 3 = 0 GROUP BY j.key
;
SELECT json_object('id', id, 'items', json_array_length(items), 'part', (items->0->'part'), 'who', json_array((customer->>'name'), (customer->'nation'), NULL), 'note', note) FROM events WHERE id < 5000
;
-- DuckDB: unnest(items) → unnest(items::JSON[])
SELECT place, count(*), sum((i->>'price')::DOUBLE) > 0 FROM events, unnest(items) WITH ORDINALITY AS u(i, place) WHERE i->>'returned' IS NOT NULL GROUP BY place ORDER BY place
;
-- DuckDB: unnest(e.items) → unnest(e.items::JSON[])
SELECT e.id, i->>'mode' FROM events e LEFT JOIN unnest(e.items) AS u(i) ON true WHERE e.id BETWEEN 60 AND 200
;
-- DuckDB: unnest(items) → unnest(items::JSON[])
SELECT id, (SELECT max((i->>'price')::DOUBLE) FROM unnest(items) AS u(i) WHERE (i->>'quantity')::INT < 20) AS price FROM events WHERE id < 4000
;
-- DuckDB: unnest(items) → unnest(items::JSON[])
SELECT p_type, count(*), sum((i->>'quantity')::INT) FROM events, unnest(items) AS u(i) JOIN part ON p_partkey = (i->>'part')::INT WHERE p_size = 15 GROUP BY p_type
;
SELECT json_keys(customer) AS keys, json_keys(items, '$[0]') AS of_item, count(*) FROM events GROUP BY ALL
;
SELECT k, count(*) FROM (SELECT unnest(customer->>'$..*') AS k FROM events WHERE id < 20000) GROUP BY k HAVING count(*) > 300
;
SELECT o_orderkey, json_object('date', o_orderdate, 'total', o_totalprice::DOUBLE, 'comment', o_comment, 'urgent', o_orderpriority = '1-URGENT') FROM orders WHERE o_orderkey < 1000
;
SELECT o_custkey, to_json(list(o_orderkey ORDER BY o_orderkey)), to_json(list(o_orderstatus ORDER BY o_orderkey)) FROM orders WHERE o_custkey < 200 GROUP BY o_custkey
;
-- DuckDB: jsonb_to_recordset(e.items) AS x(mode TEXT, quantity INT, returned DATE) → (SELECT i->>'mode' AS mode, (i->>'quantity')::INT AS quantity, (i->>'returned')::DATE AS returned FROM (SELECT unnest(e.items::JSON[]) AS i)) AS x
SELECT x.mode, count(*), sum(x.quantity), min(x.returned) FROM events e, jsonb_to_recordset(e.items) AS x(mode TEXT, quantity INT, returned DATE) WHERE x.quantity > 10 GROUP BY x.mode ORDER BY x.mode
;
-- DuckDB: JSON_TABLE(items, '$[*]' COLUMNS (nr FOR ORDINALITY, part INT PATH '$.part', price DOUBLE PATH '$.price')) AS j → (SELECT unnest(range(1, len(items::JSON[]) + 1)) AS nr, unnest((items->>'$[*].part')::INT[]) AS part, unnest((items->>'$[*].price')::DOUBLE[]) AS price) AS j
SELECT id, nr, part, price FROM events, JSON_TABLE(items, '$[*]' COLUMNS (nr FOR ORDINALITY, part INT PATH '$.part', price DOUBLE PATH '$.price')) AS j WHERE id < 2000 AND nr > 2
;
-- DuckDB: unnest(e.items) → unnest(e.items::JSON[])
SELECT e.id, x.mode, x.total FROM events e LEFT JOIN LATERAL (SELECT i->>'mode' AS mode, (i->>'price')::DOUBLE * (i->>'quantity')::INT AS total FROM unnest(e.items) AS u(i)) x ON true WHERE e.id < 1500
;
-- DuckDB: items @> '[{"mode": "MAIL"}]' → list_contains(items->>'$[*].mode', 'MAIL')
-- DuckDB: customer ? 'nation' → json_exists(customer, '$.nation')
SELECT count(*), min(id), max(id) FROM events WHERE items @> '[{"mode": "MAIL"}]' AND customer ? 'nation'
;
-- DuckDB: json_group_array(n ORDER BY n_nationkey) → to_json(list(n ORDER BY n_nationkey))
SELECT n_regionkey, json_group_array(n ORDER BY n_nationkey) FROM (SELECT n_nationkey, n_regionkey, n_name FROM nation) n GROUP BY n_regionkey ORDER BY n_regionkey
;
SELECT r_name, (SELECT to_json(list(n_name ORDER BY n_name)) FROM nation WHERE n_regionkey = r_regionkey) AS nations, to_json({'key': r_regionkey, 'name': r_name}) AS region FROM region ORDER BY r_name
;
-- DuckDB: unnest(e.items) → unnest(e.items::JSON[])
SELECT e.id, ARRAY(SELECT i->>'mode' FROM unnest(e.items) AS u(i) WHERE (i->>'quantity')::INT > 25 ORDER BY (i->>'price')::DOUBLE DESC) AS modes FROM events e WHERE e.id < 3000
;
SELECT c_custkey, ARRAY(SELECT o_orderkey FROM orders WHERE o_custkey = c_custkey ORDER BY o_orderdate DESC, o_orderkey LIMIT 3) AS latest FROM customer WHERE c_custkey < 500 ORDER BY c_custkey
;
SELECT o_custkey, string_agg(o_orderstatus, ''), first(o_orderkey) FROM (SELECT * FROM orders ORDER BY o_orderdate, o_orderkey) WHERE o_custkey < 300 GROUP BY o_custkey
;
-- DuckDB: (customer - 'name') || jsonb_build_object → json_merge_patch(json_remove(customer, '$.name'), json_object
-- DuckDB: 0)) FROM → 0))) FROM
SELECT id, (customer - 'name') || jsonb_build_object('id', id, 'items', coalesce(json_array_length(items), 0)) FROM events WHERE id < 2000
;
-- DuckDB: jsonb_set(customer, '{nation}', to_jsonb → json_set(customer, '$.nation', to_json
SELECT jsonb_set(customer, '{nation}', to_jsonb(upper(customer->>'nation')))->>'nation' AS nation, count(*) FROM events GROUP BY nation ORDER BY nation
;
-- DuckDB: items @? '$[*] ? (@.mode == "MAIL" && @.quantity > 45)' → len(list_filter(items::JSON[], lambda i: i->>'mode' = 'MAIL' AND (i->>'quantity')::INT > 45)) > 0
SELECT count(*), max(id) FROM events WHERE items @? '$[*] ? (@.mode == "MAIL" && @.quantity > 45)'
;
-- The latest event of each customer, with conditions about some fields, and other fields of the same objects
SELECT id, (customer->>'name') AS name, (customer->'phones'->>0) AS phone, note, upper(note) FROM (SELECT * FROM events QUALIFY row_number() OVER (PARTITION BY (customer->>'name') ORDER BY moment DESC, id DESC) = 1) AS latest WHERE (customer->>'nation') IN ('FRANCE', 'PERU') AND length(note) % 3 = 1
;
SELECT (customer->>'segment') AS segment, count(*), min(customer->>'name'), max(customer->>'nation'), sum(json_array_length(items)) FROM (SELECT * FROM events QUALIFY row_number() OVER (PARTITION BY (customer->>'name') ORDER BY moment DESC, id DESC) = 1) AS latest WHERE (items->0->>'mode') = 'MAIL' GROUP BY segment
;
SELECT e.id, n_regionkey, (customer->>'segment') AS segment, (items->0->>'part') AS part, (items->0->>'price')::DOUBLE AS price FROM (SELECT DISTINCT ON (customer->>'name') * FROM events ORDER BY (customer->>'name'), id) AS e JOIN nation ON n_name = (e.customer->>'nation') WHERE (e.customer->>'segment') LIKE 'A%' AND (items->0->>'quantity')::INT > 10
