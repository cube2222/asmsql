-- Maps in a Parquet file: products with their attributes, how often they were sold in each year, and by which suppliers
-- Tables: nested

SELECT attributes['brand'] AS brand, count(*), avg(attributes['size']::INTEGER) FROM shop_products GROUP BY brand
;
SELECT id, name, attributes, sales FROM shop_products WHERE attributes['type'] LIKE '%BRASS' AND attributes['size'] = '15'
;
SELECT * FROM shop_products WHERE id % 1000 = 1
;
SELECT id, sales[1995], sales[1998], suppliers[1].last FROM shop_products WHERE sales[1995] > 2 * sales[1994] ORDER BY id LIMIT 50
;
SELECT sum(sales[1992]), sum(sales[1993]), count(sales[1999]), count(sales), count(attributes) FROM shop_products
;
SELECT year, sum(sold), count(*), max(sold) FROM (SELECT unnest(map_keys(sales)) AS year, unnest(map_values(sales)) AS sold FROM shop_products) GROUP BY year ORDER BY year
;
SELECT e.key, count(*), count(e.value), count(DISTINCT e.value) FROM (SELECT unnest(map_entries(attributes)) AS e FROM shop_products) GROUP BY e.key
;
SELECT cardinality(attributes) AS n, count(*) FROM shop_products GROUP BY n
;
SELECT id, map_keys(attributes), map_values(sales) FROM shop_products WHERE NOT map_contains(attributes, 'brand') AND id < 2000
;
SELECT attributes['container'] IS NULL, map_contains(attributes, 'container'), count(*) FROM shop_products GROUP BY ALL
;
SELECT p.id, p.attributes['brand'], s.supplier, s.orders FROM shop_products AS p, (SELECT id, unnest(map_keys(suppliers)) AS supplier, unnest(map_values(suppliers)).orders AS orders FROM shop_products) AS s WHERE s.id = p.id AND s.orders > 12
;
SELECT a.id, b.id FROM shop_products AS a JOIN shop_products AS b ON a.attributes = b.attributes AND a.id < b.id
;
SELECT attributes, count(*) AS n FROM shop_products GROUP BY attributes HAVING count(*) > 2
;
SELECT id, sales FROM shop_products ORDER BY sales DESC, id LIMIT 20
;
SELECT id, list_sum(map_values(sales)) AS sold, list_filter(map_keys(sales), lambda y: sales[y] > 100) AS good_years FROM shop_products ORDER BY sold DESC NULLS LAST, id LIMIT 30
;
SELECT id, to_json(attributes), map_concat(attributes, map {'id': id::VARCHAR}) FROM shop_products WHERE id BETWEEN 100 AND 200
;
SELECT s_name, count(*) FROM shop_products, supplier WHERE map_contains(suppliers, s_suppkey) AND s_suppkey < 20 GROUP BY s_name
;
SELECT max(sales[y]) FROM shop_products, (VALUES (1993), (1997)) AS t(y)
