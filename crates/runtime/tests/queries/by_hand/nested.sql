-- Structs in Parquet files, and lists of them: orders with their customer and items, and customers with their orders
-- Tables: nested

SELECT customer.address.region AS region, count(*), sum(total) FROM shop_orders GROUP BY region
;
SELECT id, customer, shipping FROM shop_orders WHERE customer.address.nation = 'FRANCE' AND total > 300000
;
SELECT * FROM shop_orders WHERE id % 1000 = 1
;
SELECT shipping.method, count(*), count(shipping), avg(customer.balance), count(DISTINCT customer.id) FROM shop_orders GROUP BY shipping.method
;
SELECT count(*) FROM shop_orders WHERE shipping IS NULL AND customer.balance IS NULL
;
SELECT customer.address, count(*) AS n FROM shop_orders WHERE day >= '1998-01-01' GROUP BY customer.address HAVING count(*) > 1
;
SELECT customer.* EXCLUDE (address), shipping.* FROM shop_orders WHERE id < 200
;
SELECT DISTINCT shipping FROM shop_orders WHERE id < 5000 AND shipping.method <> 'LOW'
;
SELECT o.customer.name, c.c_phone FROM shop_orders AS o JOIN customer AS c ON c.c_custkey = o.customer.id WHERE o.id < 1000
;
SELECT item.mode, count(*), sum(item.price * (1 - item.discount)), avg(item.quantity) FROM shop_orders, unnest(items) AS u(item) GROUP BY item.mode
;
SELECT item.part, sum(item.quantity) AS sold FROM shop_orders, unnest(items) AS u(item) GROUP BY item.part ORDER BY sold DESC, item.part LIMIT 20
;
SELECT o.id, item.part, item.dates.shipped FROM shop_orders AS o, unnest(o.items) AS u(item) WHERE item.dates.returned = '1994-01-17'
;
SELECT count(*), count(item.dates.returned), count(item.tags), count(item) FROM shop_orders LEFT JOIN unnest(items) AS u(item) ON true
;
SELECT id, len(items), items[1].part, items[-1].mode, items[2].dates, items[1].tags[1] FROM shop_orders WHERE id % 500 = 2
;
SELECT customer.address.nation, sum(len(items)), count(items), count(*) FROM shop_orders GROUP BY ALL
;
SELECT p_brand, count(*), sum(item.price) FROM shop_orders, unnest(items) AS u(item) JOIN part ON p_partkey = item.part WHERE item.mode = 'AIR' GROUP BY p_brand
;
SELECT tag, count(*) FROM shop_orders, unnest(items) AS u(item), unnest(item.tags) AS v(tag) GROUP BY tag
;
SELECT id, (SELECT sum(item.price) FROM unnest(items) AS u(item) WHERE item.quantity > 40) AS large FROM shop_orders WHERE id % 300 = 5
;
SELECT count(*) FROM shop_orders WHERE EXISTS (SELECT 1 FROM unnest(items) AS u(item) WHERE item.mode = 'RAIL' AND item.quantity = 50)
;
SELECT id, list_transform(items, lambda i: i.price * i.quantity) AS totals, [i.part for i in items if i.discount > 0.05] AS cheap FROM shop_orders WHERE id % 200 = 4
;
SELECT sum(list_sum(list_transform(items, lambda i: i.quantity))), sum(len(list_filter(items, lambda i: i.mode = 'SHIP'))) FROM shop_orders
;
SELECT id, list_filter(items, lambda i: i.dates.returned IS NOT NULL AND i.quantity < 3) FROM shop_orders WHERE id % 100 = 7
;
SELECT id, to_json([{'part': i.part, 'dates': i.dates, 'tags': i.tags} for i in items]), items::VARCHAR FROM shop_orders WHERE id % 2000 = 6
;
SELECT id, item FROM (SELECT id, unnest(items) AS item FROM shop_orders WHERE id % 1000 = 33) AS i ORDER BY item.price DESC LIMIT 5
;
SELECT customer.id, array_agg({'id': id, 'total': total, 'method': shipping.method} ORDER BY id) AS orders FROM shop_orders WHERE customer.id % 200 = 1 GROUP BY customer.id
;
SELECT mode, list_sort(array_agg(DISTINCT {'q': quantity // 25, 's': shipped > '1995-06-17'})) FROM (SELECT unnest(items) AS i FROM shop_orders) AS t, LATERAL (SELECT i.mode, i.quantity, i.dates.shipped) AS f GROUP BY mode
;
SELECT max(items), min(customer) FROM shop_orders WHERE day = '1996-01-02'
;
SELECT id, items FROM shop_orders WHERE items IS NOT NULL ORDER BY items, id LIMIT 5
;
SELECT count(*) FROM shop_orders AS a JOIN shop_orders AS b ON a.items = b.items WHERE a.id < 20000 AND b.id < 20000
;
SELECT id, contact.name, len(orders), orders[1].lines[1].part, orders[-1].day FROM shop_customers WHERE id % 100 = 4
;
SELECT o.day, count(*), sum(line.quantity) FROM shop_customers, unnest(orders) AS u(o), unnest(o.lines) AS v(line) WHERE o.day < '1992-02-01' GROUP BY o.day
;
SELECT id, orders[2:3] FROM shop_customers WHERE id % 1000 = 5
;
SELECT count(*), count(o), max(len(o.lines)) FROM shop_customers, unnest(orders) AS u(o)
;
SELECT id, list_transform(orders, lambda o: {'day': o.day, 'parts': list_transform(o.lines, lambda l: l.part)}) FROM shop_customers WHERE id % 1000 = 7
;
SELECT contact, orders IS NULL FROM shop_customers WHERE orders IS NULL AND id < 100
