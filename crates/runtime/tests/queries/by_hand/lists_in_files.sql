-- Lists in Parquet files: the lines of orders, the keywords and companies of films, and very long lists that go on over many pages
-- Tables: lists

SELECT * FROM orders_with_lines WHERE o_orderkey % 100 = 1
;
SELECT count(*), count(parts), count(returned), sum(array_length(parts)), min(array_length(returned)), max(array_length(returned)) FROM orders_with_lines
;
SELECT o_custkey % 100 AS k, count(*), count(v), min(v), max(v) FROM orders_with_lines, unnest(returned) AS u(v) GROUP BY k
;
SELECT p_brand, count(*), sum(price) FROM (SELECT unnest(parts) AS part, unnest(prices) AS price FROM orders_with_lines) AS l JOIN part ON p_partkey = part GROUP BY p_brand
;
SELECT modes, count(*), min(o_orderkey) FROM orders_with_lines GROUP BY modes HAVING count(*) > 20
;
SELECT o_orderkey, modes, v, o FROM orders_with_lines, unnest(modes) WITH ORDINALITY AS u(v, o) WHERE o_orderkey % 64 = 1
;
SELECT o_orderkey, parts[1], parts[-1], parts[2:3], modes[3], returned[1] FROM orders_with_lines WHERE o_orderdate = DATE '1995-06-17'
;
SELECT o_orderkey, 'AIR' = ANY(modes), DATE '1995-06-17' = ANY(returned), array_position(modes, 'RAIL') FROM orders_with_lines WHERE o_orderkey % 32 = 1
;
SELECT count(*) FROM orders_with_lines AS a JOIN (SELECT o_orderkey AS k, array_agg(v ORDER BY o) AS again FROM orders_with_lines, unnest(parts) WITH ORDINALITY AS u(v, o) GROUP BY o_orderkey) AS b ON a.o_orderkey = b.k AND a.parts = b.again
;
SELECT v, count(*), min(title) FROM films, unnest(keywords) AS u(v) GROUP BY v HAVING count(*) > 500
;
SELECT production_year, count(*), count(keywords), count(companies), sum(array_length(keywords)), max(array_length(companies)) FROM films GROUP BY production_year
;
SELECT id, title, keywords FROM films WHERE 'murder' = ANY(keywords) AND NOT 'police' = ANY(keywords) AND production_year > 2000
;
SELECT words[1], words[-1], count(*) FROM films WHERE array_length(words) > 1 GROUP BY 1, 2 HAVING count(*) > 20
;
SELECT id, v FROM films LEFT JOIN unnest(keywords) AS u(v) ON true WHERE id % 50 = 0
;
SELECT id, keywords IS NULL, words FROM films WHERE keywords IS NULL AND array_length(words) > 12
;
SELECT id, keywords FROM films WHERE keywords IS NOT NULL ORDER BY keywords DESC, id LIMIT 100
;
SELECT c_custkey, array_length(orders), orders[1], orders[-1][1], orders[2:3], orders[1][-1] FROM customers WHERE c_custkey % 7 = 0
;
SELECT c_nationkey, count(*), count(o), sum(array_length(o)), max(o) FROM customers, unnest(orders) AS u(o) GROUP BY c_nationkey
;
SELECT part % 1000 AS k, count(*), min(c_custkey) FROM (SELECT c_custkey, unnest(o) AS part FROM (SELECT c_custkey, unnest(orders) AS o FROM customers) AS t) AS t GROUP BY k
;
SELECT c_custkey, orders FROM customers WHERE array_length(orders) = 0 OR array_length(orders) > 28
;
SELECT n_name, array_length(keys), keys[1], keys[-1], keys[2999:3002] FROM nations
;
-- DuckDB: 1000 = ANY(keys) → list_contains(keys, 1000)
SELECT n_name, 1000 = ANY(keys), array_position(keys, 77777) FROM nations
;
SELECT n_name, comments[-2:-1], comments[1] FROM nations
;
SELECT n_name, v, o FROM nations, unnest(comments) WITH ORDINALITY AS u(v, o) WHERE o % 100 = 0
;
SELECT n_name, keys FROM nations WHERE n_name LIKE 'I%'
;
SELECT o_custkey % 100 AS k, max(list_sum(prices)), sum(list_max(parts)), min(list_min(modes)), max(list_count(returned)), round(avg(list_avg(prices)), 6) FROM orders_with_lines GROUP BY k
;
SELECT o_orderkey, list_sort(parts), list_reverse(modes), list_sort(list_distinct(modes)), list_reverse_sort(returned), list_median(parts) FROM orders_with_lines WHERE o_orderkey % 97 = 1
;
SELECT count(*), sum(list_unique(modes)), count(*) FILTER (WHERE list_has_any(modes, ['AIR', 'MAIL'])), count(*) FILTER (WHERE list_has_all(modes, ['AIR', 'MAIL'])) FROM orders_with_lines
;
SELECT list_sort(list_intersect(a.keywords, b.keywords)) AS common, count(*) FROM films AS a JOIN films AS b ON b.id = a.id + 8 WHERE list_has_any(a.keywords, b.keywords) GROUP BY common ORDER BY count(*) DESC, common LIMIT 20
;
SELECT id, list_sort(words), list_max(words), list_aggregate(words, 'string_agg', '-'), list_sort(companies, 'DESC') FROM films WHERE id % 1000 = 0
;
SELECT c_nationkey, count(*), sum(len(flatten(orders))), max(list_sum(flatten(orders))), max(list_max(orders)) FROM customers GROUP BY c_nationkey
;
SELECT o_custkey % 50 AS k, sum(list_sum(list_transform(parts, lambda p, i: p * i))), max(len(list_filter(modes, lambda m: m IN ('AIR', 'MAIL')))) FROM orders_with_lines GROUP BY k
;
SELECT id, list_transform(list_filter(words, lambda w: length(w) > 3), lambda w: upper(left(w, 1)) || substring(w, 2)), [k for k in keywords if starts_with(k, lower(left(title, 1)))] FROM films WHERE id % 500 = 0
;
SELECT o_orderkey, list_reduce(modes, lambda r, m: r || '/' || m), list_reduce(parts, lambda r, p: (r * 31 + p) % 1000003, 7) FROM orders_with_lines WHERE o_orderkey % 101 = 1
;
SELECT c_custkey, list_transform(orders, lambda o: list_max(o)), list_filter(orders, lambda o: len(o) > 5), [[p + c_nationkey for p in o if p % 2 = 0] for o in orders] FROM customers WHERE c_custkey % 200 = 0
;
SELECT count(*), sum(len(list_filter(returned, lambda r: r IS NOT NULL AND r < o_orderdate + 60))) FROM orders_with_lines WHERE len(list_filter(prices, lambda p: p > 50000)) >= 2
