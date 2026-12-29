-- As in PostgreSQL
SELECT id, payload::json ->> 'type' AS type, payload::json -> 'data' ->> 'id' AS order_id, payload::json #>> '{data,customer,name}' AS customer FROM hooks ORDER BY id
-- id | type | order_id | customer
-- 1 | order.created | 101 | Ann
-- 2 | order.created | 102 | Bob
-- 3 | order.paid | 101 | NULL
-- 4 | ping | NULL | NULL
;
-- As in PostgreSQL
SELECT id, (payload::jsonb -> 'data' ->> 'id')::int AS order_id, item ->> 'sku' AS sku, (item ->> 'qty')::int * (item ->> 'price')::numeric AS total
FROM hooks CROSS JOIN LATERAL jsonb_array_elements(payload::jsonb -> 'data' -> 'items') AS item WHERE payload::jsonb ->> 'type' = 'order.created' ORDER BY id, sku
-- id | order_id | sku | total
-- 1 | 101 | A1 | 19.000
-- 1 | 101 | B2 | 20.000
-- 2 | 102 | A1 | 9.500
;
-- As in PostgreSQL
SELECT payload::jsonb ->> 'type' AS type, count(*) AS n, min(received) AS first, max(received) AS last FROM hooks GROUP BY 1 ORDER BY n DESC, type
-- type | n | first | last
-- order.created | 2 | 2024-04-01 10:00:00 | 2024-04-01 10:05:00
-- order.paid | 1 | 2024-04-01 10:06:00 | 2024-04-01 10:06:00
-- ping | 1 | 2024-04-02 08:00:00 | 2024-04-02 08:00:00
;
-- As in PostgreSQL
SELECT id, jsonb_array_length(payload::jsonb -> 'data' -> 'customer' -> 'tags') AS tags, payload::jsonb -> 'data' -> 'customer' -> 'tags' ? 'vip' AS is_vip FROM hooks WHERE payload::jsonb -> 'data' -> 'customer' IS NOT NULL ORDER BY id
-- id | tags | is_vip
-- 1 | 2 | true
-- 2 | 0 | false
;
-- As in PostgreSQL
SELECT id FROM hooks WHERE payload::jsonb @> '{"type": "order.created", "data": {"customer": {"name": "Bob"}}}'
-- id
-- 2
;
-- As in PostgreSQL
SELECT i.sku, sum(i.qty) AS qty, sum(i.qty * i.price) AS revenue FROM hooks h, jsonb_to_recordset(h.payload::jsonb -> 'data' -> 'items') AS i(sku text, qty int, price numeric) GROUP BY i.sku ORDER BY i.sku
-- sku | qty | revenue
-- A1 | 3 | 28.500
-- B2 | 1 | 20.000
;
-- As in PostgreSQL
SELECT id, key, value FROM hooks, LATERAL jsonb_each_text(payload::jsonb) ORDER BY id, key
-- id | key | value
-- 1 | data | {"id": 101, "customer": {"name": "Ann", "tags": ["vip", "new"]}, "items": [{"sku": "A1", "qty": 2, "price": 9.5}, {"sku": "B2", "qty": 1, "price": 20}]}
-- 1 | type | order.created
-- 2 | data | {"id": 102, "customer": {"name": "Bob", "tags": []}, "items": [{"sku": "A1", "qty": 1, "price": 9.5}]}
-- 2 | type | order.created
-- 3 | data | {"id": 101, "amount": "39.00"}
-- 3 | type | order.paid
-- 4 | data | NULL
-- 4 | type | ping
;
-- As in PostgreSQL
SELECT id, string_agg(tag, ',' ORDER BY tag) AS tags FROM hooks, jsonb_array_elements_text(payload::jsonb #> '{data,customer,tags}') AS tag GROUP BY id ORDER BY id
-- id | tags
-- 1 | new,vip
;
-- As in PostgreSQL
SELECT u.id, json_build_object('name', u.name, 'orders', count(o.id)) AS doc FROM users u LEFT JOIN orders o ON o.user_id = u.id GROUP BY u.id, u.name ORDER BY u.id
-- id | doc
-- 1 | {"name":"Ann Lee","orders":3}
-- 2 | {"name":"Bob Stone","orders":2}
-- 3 | {"name":"Cid","orders":2}
-- 4 | {"name":"Dora Mae Fox","orders":2}
-- 5 | {"name":"Eve","orders":0}
-- 6 | {"name":"Finn O'Hara","orders":0}
-- 7 | {"name":"Gus","orders":0}
;
-- As in PostgreSQL
SELECT json_agg(json_build_object('id', id, 'status', status) ORDER BY id) AS docs FROM orders WHERE user_id = 1
-- docs
-- [{"id":101,"status":"paid"},{"id":102,"status":"paid"},{"id":107,"status":"paid"}]
;
-- As in DuckDB
SELECT id, json_extract_string(payload, '$.data.customer.name') AS customer, json_extract(payload, '$.data.items[0].sku') AS sku, json_array_length(payload, '$.data.items') AS n FROM hooks ORDER BY id
-- id | customer | sku | n
-- 1 | Ann | "A1" | 2
-- 2 | Bob | "A1" | 1
-- 3 | NULL | NULL | NULL
-- 4 | NULL | NULL | NULL
;
-- As in DuckDB
SELECT id, unnest(json_extract(payload, '$.data.items[*].sku')) AS sku FROM hooks ORDER BY id, sku
-- id | sku
-- 1 | "A1"
-- 1 | "B2"
-- 2 | "A1"
;
-- As in PostgreSQL
SELECT jsonb_object_agg(id, status) AS all_of_them FROM orders WHERE user_id = 1
-- all_of_them
-- {"101":"paid","102":"paid","107":"paid"}
;
-- As in PostgreSQL
SELECT coalesce((SELECT json_agg(t) FROM (SELECT id, status FROM orders WHERE user_id = 77) t), '[]'::json) AS docs
-- docs
-- []
;
-- As in PostgreSQL
SELECT id, jsonb_set(payload::jsonb, '{type}', '"seen"') ->> 'type' AS type, (payload::jsonb - 'data')::text AS rest FROM hooks ORDER BY id
-- id | type | rest
-- 1 | seen | {"type":"order.created"}
-- 2 | seen | {"type":"order.created"}
-- 3 | seen | {"type":"order.paid"}
-- 4 | seen | {"type":"ping"}
;
-- As in PostgreSQL
SELECT (payload::jsonb #>> '{data,amount}')::numeric AS amount FROM hooks WHERE payload::jsonb ->> 'type' = 'order.paid'
-- amount
-- 39.000
;
-- As in PostgreSQL
SELECT id, payload::json ->> 'type' = 'ping' AS is_ping, payload::json -> 'data' IS NULL AS sql_null, json_typeof(payload::json -> 'data') AS kind FROM hooks ORDER BY id
-- id | is_ping | sql_null | kind
-- 1 | false | false | object
-- 2 | false | false | object
-- 3 | false | false | object
-- 4 | true | false | null
