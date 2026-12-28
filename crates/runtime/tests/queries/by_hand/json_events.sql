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
