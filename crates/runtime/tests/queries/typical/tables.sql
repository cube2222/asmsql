CREATE VIEW users AS SELECT CAST(id AS INTEGER) AS id, CAST(name AS VARCHAR) AS name, CAST(email AS VARCHAR) AS email, CAST(country AS VARCHAR) AS country, CAST(signed_up AS DATE) AS signed_up, CAST(plan AS VARCHAR) AS plan, CAST(referrer_id AS INTEGER) AS referrer_id FROM (VALUES
    (1, 'Ann Lee', 'ann@example.com', 'PL', '2024-01-03', 'free', NULL),
    (2, 'Bob Stone', 'bob@Example.com', 'US', '2024-01-15', 'pro', 1),
    (3, 'Cid', 'cid@mail.test', 'US', '2024-02-01', 'pro', 1),
    (4, 'Dora Mae Fox', 'dora@mail.test', 'DE', '2024-02-11', 'free', 2),
    (5, 'Eve', NULL, 'PL', '2024-02-28', 'team', NULL),
    (6, 'Finn O''Hara', 'finn@example.com', NULL, '2024-03-05', 'free', 4),
    (7, 'Gus', 'gus@corp.test', 'DE', '2024-03-31', 'pro', 4)
) AS v(id, name, email, country, signed_up, plan, referrer_id)
;
CREATE VIEW events AS SELECT CAST(id AS INTEGER) AS id, CAST(user_id AS INTEGER) AS user_id, CAST(ts AS TIMESTAMP) AS ts, CAST(event AS VARCHAR) AS event, CAST(url AS VARCHAR) AS url FROM (VALUES
    (1, 1, '2024-03-01 09:00:00', 'view', 'https://shop.test/products/7?utm_source=mail&utm_campaign=spring'),
    (2, 1, '2024-03-01 09:05:30', 'cart', 'https://shop.test/cart'),
    (3, 1, '2024-03-01 09:10:00', 'purchase', 'https://shop.test/checkout?step=3'),
    (4, 1, '2024-03-01 11:00:00', 'view', 'https://shop.test/'),
    (5, 2, '2024-03-01 23:50:00', 'view', 'https://shop.test/products/8?utm_source=ads'),
    (6, 2, '2024-03-02 00:10:00', 'cart', 'https://shop.test/cart'),
    (7, 3, '2024-03-02 08:00:00', 'view', 'http://blog.test/posts/hello-world#comments'),
    (8, 3, '2024-03-05 08:00:00', 'view', 'https://shop.test/products/7'),
    (9, 3, '2024-03-05 08:20:00', 'purchase', 'https://shop.test/checkout?step=1&coupon='),
    (10, 4, '2024-03-05 10:00:00', 'view', NULL),
    (11, 4, '2024-03-06 10:00:00', 'view', 'https://shop.test/products/9?utm_source=ads&x=1'),
    (12, 4, '2024-03-07 10:29:59', 'cart', 'https://shop.test/cart'),
    (13, 2, '2024-03-09 12:00:00', 'purchase', 'https://shop.test/checkout?step=2'),
    (14, 5, '2024-03-31 23:59:59', 'view', 'https://shop.test/products/7')
) AS v(id, user_id, ts, event, url)
;
CREATE VIEW orders AS SELECT CAST(id AS INTEGER) AS id, CAST(user_id AS INTEGER) AS user_id, CAST(ordered_at AS TIMESTAMP) AS ordered_at, CAST(status AS VARCHAR) AS status, CAST(amount AS DECIMAL(10,2)) AS amount FROM (VALUES
    (101, 1, '2024-01-05 10:00:00', 'paid', 25.00),
    (102, 1, '2024-01-20 11:30:00', 'paid', 99.90),
    (103, 2, '2024-01-31 23:59:00', 'refunded', 15.50),
    (104, 2, '2024-02-02 08:00:00', 'paid', 250.00),
    (105, 3, '2024-02-14 12:00:00', 'paid', 12.25),
    (106, 3, '2024-03-01 12:00:00', 'cancelled', 80.00),
    (107, 1, '2024-03-15 09:00:00', 'paid', 45.10),
    (108, 4, '2024-03-15 10:00:00', 'paid', 45.10),
    (109, 4, '2024-05-01 00:00:00', 'pending', NULL),
    (110, 9, '2024-05-02 18:45:00', 'paid', 5.00)
) AS v(id, user_id, ordered_at, status, amount)
;
CREATE VIEW items AS SELECT CAST(order_id AS INTEGER) AS order_id, CAST(product_id AS INTEGER) AS product_id, CAST(quantity AS INTEGER) AS quantity, CAST(price AS DECIMAL(8,2)) AS price FROM (VALUES
    (101, 7, 1, 25.00),
    (102, 7, 2, 25.00),
    (102, 8, 1, 49.90),
    (103, 9, 1, 15.50),
    (104, 8, 5, 50.00),
    (105, 9, 1, 12.25),
    (106, 10, 4, 20.00),
    (107, 7, 1, 25.10),
    (107, 9, 2, 10.00),
    (108, 8, 1, 45.10)
) AS v(order_id, product_id, quantity, price)
;
CREATE VIEW products AS SELECT CAST(id AS INTEGER) AS id, CAST(name AS VARCHAR) AS name, CAST(category AS VARCHAR) AS category, CAST(price AS DECIMAL(8,2)) AS price, CAST(tags AS VARCHAR) AS tags FROM (VALUES
    (7, 'Red Mug', 'kitchen', 25.00, 'red,mug,gift'),
    (8, 'Desk Lamp', 'office', 49.90, 'lamp,desk'),
    (9, 'Notebook A5', 'office', 12.25, 'paper'),
    (10, 'Tea Towel', 'kitchen', 20.00, NULL),
    (11, 'Old Clock', 'decor', 120.00, 'clock,gift')
) AS v(id, name, category, price, tags)
;
CREATE VIEW employees AS SELECT CAST(id AS INTEGER) AS id, CAST(name AS VARCHAR) AS name, CAST(manager_id AS INTEGER) AS manager_id, CAST(department AS VARCHAR) AS department, CAST(salary AS INTEGER) AS salary, CAST(hired AS DATE) AS hired FROM (VALUES
    (1, 'Zoe', NULL, 'board', 300000, '2010-01-01'),
    (2, 'Yan', 1, 'sales', 150000, '2012-06-15'),
    (3, 'Xia', 1, 'tech', 180000, '2013-03-01'),
    (4, 'Will', 2, 'sales', 90000, '2019-11-20'),
    (5, 'Vic', 2, 'sales', 90000, '2020-02-29'),
    (6, 'Uma', 3, 'tech', 140000, '2018-07-07'),
    (7, 'Tom', 3, 'tech', 120000, '2021-01-10'),
    (8, 'Sue', 6, 'tech', 95000, '2023-09-30')
) AS v(id, name, manager_id, department, salary, hired)
;
CREATE VIEW readings AS SELECT CAST(sensor AS VARCHAR) AS sensor, CAST(ts AS TIMESTAMP) AS ts, CAST(value AS DOUBLE PRECISION) AS value FROM (VALUES
    ('a', '2024-06-01 00:00:00', 10.0),
    ('a', '2024-06-01 00:10:00', 11.5),
    ('a', '2024-06-01 00:20:00', NULL),
    ('a', '2024-06-01 00:50:00', 14.0),
    ('a', '2024-06-01 01:00:00', 13.0),
    ('b', '2024-06-01 00:05:00', 20.5),
    ('b', '2024-06-01 00:15:00', 20.5),
    ('b', '2024-06-01 00:45:00', 99.0),
    ('b', '2024-06-01 01:05:00', 21.0)
) AS v(sensor, ts, value)
;
CREATE VIEW logs AS SELECT CAST(id AS INTEGER) AS id, CAST(line AS VARCHAR) AS line FROM (VALUES
    (1, '10.0.0.1 - - [01/Mar/2024:10:00:01 +0000] "GET /index.html HTTP/1.1" 200 1024'),
    (2, '10.0.0.2 - bob [01/Mar/2024:10:00:02 +0000] "POST /api/login HTTP/1.1" 401 57'),
    (3, '10.0.0.1 - - [01/Mar/2024:10:01:00 +0000] "GET /api/users?id=5&full=true HTTP/1.1" 200 2048'),
    (4, '192.168.1.77 - - [01/Mar/2024:11:15:09 +0000] "GET /missing HTTP/1.1" 404 -'),
    (5, '2024-03-01T12:00:00Z ERROR db: connection timed out after 3000 ms (attempt=2)'),
    (6, '2024-03-01T12:00:05Z INFO web: started')
) AS v(id, line)
;
CREATE VIEW subscriptions AS SELECT CAST(user_id AS INTEGER) AS user_id, CAST(started AS DATE) AS started, CAST(ended AS DATE) AS ended, CAST(mrr AS DECIMAL(8,2)) AS mrr FROM (VALUES
    (1, '2024-01-01', '2024-03-01', 10.00),
    (1, '2024-03-01', NULL, 20.00),
    (2, '2024-01-15', '2024-02-10', 10.00),
    (2, '2024-02-05', '2024-04-01', 15.00),
    (3, '2024-02-01', NULL, 30.00),
    (4, '2024-02-20', '2024-02-25', 10.00)
) AS v(user_id, started, ended, mrr)
;
CREATE VIEW contacts AS SELECT CAST(id AS INTEGER) AS id, CAST(name AS VARCHAR) AS name, CAST(email AS VARCHAR) AS email, CAST(phone AS VARCHAR) AS phone, CAST(updated AS TIMESTAMP) AS updated FROM (VALUES
    (1, 'Ann Lee', 'ANN@example.com', '+48 600-100-200', '2024-01-01 10:00:00'),
    (2, 'ann lee', 'ann@example.com', '48600100200', '2024-02-01 10:00:00'),
    (3, 'Bob  Stone', 'bob@example.com', NULL, '2024-01-05 09:00:00'),
    (4, 'Bob Stone', 'bob@example.com', '(555) 010-9999', '2024-01-05 09:00:00'),
    (5, 'Cid', 'not an email', 'n/a', '2024-03-01 00:00:00'),
    (6, NULL, NULL, '123', NULL)
) AS v(id, name, email, phone, updated)
;
CREATE VIEW hooks AS SELECT CAST(id AS INTEGER) AS id, CAST(received AS TIMESTAMP) AS received, CAST(payload AS VARCHAR) AS payload FROM (VALUES
    (1, '2024-04-01 10:00:00', '{"type": "order.created", "data": {"id": 101, "customer": {"name": "Ann", "tags": ["vip", "new"]}, "items": [{"sku": "A1", "qty": 2, "price": 9.5}, {"sku": "B2", "qty": 1, "price": 20}]}}'),
    (2, '2024-04-01 10:05:00', '{"type": "order.created", "data": {"id": 102, "customer": {"name": "Bob", "tags": []}, "items": [{"sku": "A1", "qty": 1, "price": 9.5}]}}'),
    (3, '2024-04-01 10:06:00', '{"type": "order.paid", "data": {"id": 101, "amount": "39.00"}}'),
    (4, '2024-04-02 08:00:00', '{"type": "ping", "data": null}')
) AS v(id, received, payload)
;
CREATE VIEW scores AS SELECT CAST(student AS VARCHAR) AS student, CAST(subject AS VARCHAR) AS subject, CAST(score AS INTEGER) AS score, CAST(taken AS DATE) AS taken FROM (VALUES
    ('ann', 'math', 90, '2024-01-10'),
    ('ann', 'art', 75, '2024-01-11'),
    ('bob', 'math', 60, '2024-01-10'),
    ('bob', 'art', 88, '2024-01-12'),
    ('bob', 'music', 70, '2024-02-01'),
    ('cid', 'math', 90, '2024-01-10'),
    ('cid', 'art', NULL, '2024-01-11')
) AS v(student, subject, score, taken)
;
CREATE VIEW accounts AS SELECT CAST(code AS INTEGER) AS code, CAST(name AS VARCHAR) AS name, CAST(kind AS VARCHAR) AS kind, CAST(parent AS INTEGER) AS parent FROM (VALUES
    (1000, 'Assets', 'asset', NULL),
    (1100, 'Cash', 'asset', 1000),
    (1200, 'Receivables', 'asset', 1000),
    (2000, 'Liabilities', 'liability', NULL),
    (2100, 'Payables', 'liability', 2000),
    (3000, 'Equity', 'equity', NULL),
    (4000, 'Sales', 'income', NULL),
    (4100, 'Online sales', 'income', 4000),
    (5000, 'Rent', 'expense', NULL),
    (5100, 'Wages', 'expense', NULL)
) AS v(code, name, kind, parent)
;
CREATE VIEW journal AS SELECT CAST(id AS INTEGER) AS id, CAST(entry AS INTEGER) AS entry, CAST(booked AS DATE) AS booked, CAST(account AS INTEGER) AS account, CAST(debit AS DECIMAL(12,2)) AS debit, CAST(credit AS DECIMAL(12,2)) AS credit, CAST(memo AS VARCHAR) AS memo FROM (VALUES
    (1, 1, '2024-01-01', 1100, 10000.00, NULL, 'opening'),
    (2, 1, '2024-01-01', 3000, NULL, 10000.00, 'opening'),
    (3, 2, '2024-01-15', 5000, 1200.00, NULL, 'rent january'),
    (4, 2, '2024-01-15', 1100, NULL, 1200.00, 'rent january'),
    (5, 3, '2024-01-31', 1200, 2500.50, NULL, 'invoice 17'),
    (6, 3, '2024-01-31', 4100, NULL, 2500.50, 'invoice 17'),
    (7, 4, '2024-02-10', 1100, 2500.50, NULL, 'invoice 17 paid'),
    (8, 4, '2024-02-10', 1200, NULL, 2500.50, 'invoice 17 paid'),
    (9, 5, '2024-02-15', 5000, 1200.00, NULL, 'rent february'),
    (10, 5, '2024-02-15', 1100, NULL, 1200.00, 'rent february'),
    (11, 6, '2024-02-28', 5100, 3000.00, NULL, 'wages'),
    (12, 6, '2024-02-28', 2100, NULL, 3000.00, 'wages'),
    (13, 7, '2024-03-05', 1100, 99.99, NULL, 'cash sale'),
    (14, 7, '2024-03-05', 4000, NULL, 99.90, 'cash sale')
) AS v(id, entry, booked, account, debit, credit, memo)
;
CREATE VIEW prices AS SELECT CAST(symbol AS VARCHAR) AS symbol, CAST(day AS DATE) AS day, CAST(open AS DECIMAL(10,2)) AS open, CAST(high AS DECIMAL(10,2)) AS high, CAST(low AS DECIMAL(10,2)) AS low, CAST(close AS DECIMAL(10,2)) AS close, CAST(volume AS BIGINT) AS volume FROM (VALUES
    ('ACME', '2024-01-02', 100.00, 105.00, 99.00, 104.00, 1000),
    ('ACME', '2024-01-03', 104.00, 104.50, 100.00, 101.00, 1500),
    ('ACME', '2024-01-04', 101.00, 110.00, 101.00, 109.50, 3000),
    ('ACME', '2024-01-05', 109.00, 109.00, 103.00, 103.00, 2500),
    ('ACME', '2024-01-08', 103.50, 108.00, 103.00, 107.25, 1200),
    ('ACME', '2024-01-09', 107.25, 107.50, 106.00, 107.25, 800),
    ('BOLT', '2024-01-02', 20.00, 21.00, 19.50, 20.50, 5000),
    ('BOLT', '2024-01-03', 20.50, 20.75, 18.00, 18.25, 9000),
    ('BOLT', '2024-01-05', 18.25, 19.00, 18.00, 19.00, 4000),
    ('BOLT', '2024-01-08', 19.00, 22.00, 19.00, 21.75, 7000)
) AS v(symbol, day, open, high, low, close, volume)
;
CREATE VIEW trades AS SELECT CAST(id AS INTEGER) AS id, CAST(symbol AS VARCHAR) AS symbol, CAST(at_day AS DATE) AS at_day, CAST(side AS VARCHAR) AS side, CAST(quantity AS INTEGER) AS quantity, CAST(price AS DECIMAL(10,2)) AS price FROM (VALUES
    (1, 'ACME', '2024-01-02', 'buy', 10, 100.00),
    (2, 'ACME', '2024-01-04', 'buy', 5, 108.00),
    (3, 'BOLT', '2024-01-03', 'buy', 100, 19.00),
    (4, 'ACME', '2024-01-05', 'sell', 8, 105.00),
    (5, 'BOLT', '2024-01-06', 'sell', 40, 18.90),
    (6, 'ACME', '2024-01-09', 'sell', 7, 107.00)
) AS v(id, symbol, at_day, side, quantity, price)
;
CREATE VIEW rates AS SELECT CAST(currency AS VARCHAR) AS currency, CAST(day AS DATE) AS day, CAST(rate AS DOUBLE PRECISION) AS rate FROM (VALUES
    ('EUR', '2024-01-01', 1.10),
    ('EUR', '2024-02-01', 1.08),
    ('PLN', '2024-01-01', 0.25),
    ('PLN', '2024-02-15', 0.24)
) AS v(currency, day, rate)
;
CREATE VIEW devices AS SELECT CAST(id AS INTEGER) AS id, CAST(name AS VARCHAR) AS name, CAST(room AS VARCHAR) AS room, CAST(installed AS DATE) AS installed, CAST(max_temp AS DOUBLE PRECISION) AS max_temp FROM (VALUES
    (1, 'kitchen-1', 'kitchen', '2023-05-01', 30),
    (2, 'kitchen-2', 'kitchen', '2023-06-01', 30),
    (3, 'cellar', 'cellar', '2023-07-15', 18),
    (4, 'roof', 'outside', '2024-01-01', NULL)
) AS v(id, name, room, installed, max_temp)
;
CREATE VIEW measurements AS SELECT CAST(device AS INTEGER) AS device, CAST(ts AS TIMESTAMP) AS ts, CAST(temp AS DOUBLE PRECISION) AS temp, CAST(humidity AS INTEGER) AS humidity, CAST(battery AS DOUBLE PRECISION) AS battery FROM (VALUES
    (1, '2024-07-01 00:00:00', 21.5, 40, 0.99),
    (1, '2024-07-01 00:15:00', 21.75, 41, 0.98),
    (1, '2024-07-01 00:30:00', 31.0, 42, 0.98),
    (1, '2024-07-01 00:45:00', 32.5, 43, 0.97),
    (1, '2024-07-01 01:00:00', 22.0, 44, 0.97),
    (1, '2024-07-01 02:00:00', 22.25, NULL, 0.96),
    (2, '2024-07-01 00:00:00', 20.0, 50, 0.50),
    (2, '2024-07-01 00:30:00', 20.5, 50, 0.40),
    (2, '2024-07-01 01:30:00', 20.5, 51, 0.19),
    (3, '2024-07-01 00:05:00', 17.0, 70, 0.80),
    (3, '2024-07-01 00:20:00', 18.5, 71, 0.80),
    (3, '2024-07-01 00:35:00', 19.0, 72, 0.79),
    (3, '2024-07-01 00:50:00', 17.5, 73, 0.79)
) AS v(device, ts, temp, humidity, battery)
;
CREATE VIEW pageviews AS SELECT CAST(visitor AS VARCHAR) AS visitor, CAST(ts AS TIMESTAMP) AS ts, CAST(path AS VARCHAR) AS path, CAST(referrer AS VARCHAR) AS referrer, CAST(agent AS VARCHAR) AS agent, CAST(duration_ms AS INTEGER) AS duration_ms, CAST(status AS INTEGER) AS status FROM (VALUES
    ('v1', '2024-05-06 08:00:00', '/', 'https://www.google.com/search?q=mugs', 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) Version/17.4 Mobile/15E148 Safari/604.1', 320, 200),
    ('v1', '2024-05-06 08:00:40', '/products', NULL, 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) Version/17.4 Mobile/15E148 Safari/604.1', 150, 200),
    ('v1', '2024-05-06 08:02:10', '/products/7', NULL, 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) Version/17.4 Mobile/15E148 Safari/604.1', 95, 200),
    ('v2', '2024-05-06 09:30:00', '/blog/hello', 'https://news.ycombinator.com/', 'Mozilla/5.0 (X11; Linux x86_64; rv:125.0) Gecko/20100101 Firefox/125.0', 1200, 200),
    ('v3', '2024-05-06 23:59:30', '/', 'https://t.co/abc', 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/124.0.0.0 Safari/537.36', 80, 200),
    ('v3', '2024-05-07 00:00:20', '/missing', NULL, 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/124.0.0.0 Safari/537.36', 15, 404),
    ('v4', '2024-05-07 10:00:00', '/products/8', 'https://www.google.de/', 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/123.0.0.0 Safari/537.36', 210, 200),
    ('v4', '2024-05-07 10:20:00', '/products/8/', NULL, 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/123.0.0.0 Safari/537.36', 190, 500),
    ('v1', '2024-05-13 07:00:00', '/', 'https://shop.test/newsletter?utm_medium=email', 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) Version/17.4 Mobile/15E148 Safari/604.1', 300, 200),
    ('bot', '2024-05-13 07:00:01', '/robots.txt', NULL, 'Googlebot/2.1 (+http://www.google.com/bot.html)', 5, 200)
) AS v(visitor, ts, path, referrer, agent, duration_ms, status)
;
CREATE VIEW invoices AS SELECT CAST(id AS INTEGER) AS id, CAST(customer AS VARCHAR) AS customer, CAST(issued AS DATE) AS issued, CAST(due AS DATE) AS due, CAST(total AS DECIMAL(10,2)) AS total, CAST(currency AS VARCHAR) AS currency FROM (VALUES
    (1, 'Acme Ltd', '2024-01-01', '2024-01-31', 120.00, 'USD'),
    (2, 'Acme Ltd', '2024-02-01', '2024-03-02', 120.00, 'USD'),
    (3, 'Bolt SA', '2024-01-15', '2024-02-14', 80.00, 'EUR'),
    (4, 'Bolt SA', '2024-02-15', '2024-03-16', 95.50, 'EUR'),
    (5, 'Cog GmbH', '2024-02-20', '2024-03-21', 1000.00, 'EUR'),
    (6, 'Dynamo', '2024-03-01', '2024-03-31', 49.99, 'USD')
) AS v(id, customer, issued, due, total, currency)
;
CREATE VIEW payments AS SELECT CAST(id AS INTEGER) AS id, CAST(invoice_id AS INTEGER) AS invoice_id, CAST(paid AS DATE) AS paid, CAST(amount AS DECIMAL(10,2)) AS amount FROM (VALUES
    (1, 1, '2024-01-30', 120.00),
    (2, 2, '2024-03-10', 60.00),
    (3, 2, '2024-03-20', 60.00),
    (4, 3, '2024-02-10', 80.00),
    (5, 4, '2024-04-01', 50.00),
    (6, 5, '2024-03-01', 1000.00),
    (7, 5, '2024-03-02', -100.00)
) AS v(id, invoice_id, paid, amount)
;
CREATE VIEW usage_log AS SELECT CAST(customer AS VARCHAR) AS customer, CAST(day AS DATE) AS day, CAST(calls AS INTEGER) AS calls, CAST(storage_gb AS DOUBLE PRECISION) AS storage_gb FROM (VALUES
    ('Acme Ltd', '2024-03-01', 900, 1.5),
    ('Acme Ltd', '2024-03-02', 1200, 1.5),
    ('Acme Ltd', '2024-03-15', 500, 2.0),
    ('Bolt SA', '2024-03-01', 10, 0.1),
    ('Bolt SA', '2024-03-31', 15000, 0.2),
    ('Dynamo', '2024-03-10', 0, 0)
) AS v(customer, day, calls, storage_gb)
;
CREATE VIEW tiers AS SELECT CAST(up_to AS INTEGER) AS up_to, CAST(price AS DOUBLE PRECISION) AS price FROM (VALUES
    (1000, 0),
    (10000, 0.01),
    (NULL, 0.005)
) AS v(up_to, price)
;
CREATE VIEW stock_moves AS SELECT CAST(id AS INTEGER) AS id, CAST(sku AS VARCHAR) AS sku, CAST(warehouse AS VARCHAR) AS warehouse, CAST(moved AS DATE) AS moved, CAST(quantity AS INTEGER) AS quantity, CAST(unit_cost AS DECIMAL(8,2)) AS unit_cost FROM (VALUES
    (1, 'A1', 'north', '2024-01-01', 100, 2.00),
    (2, 'A1', 'north', '2024-01-10', -30, NULL),
    (3, 'A1', 'south', '2024-01-12', 50, 2.20),
    (4, 'B2', 'north', '2024-01-15', 10, 15.00),
    (5, 'A1', 'north', '2024-02-01', -60, NULL),
    (6, 'A1', 'north', '2024-02-05', 40, 2.50),
    (7, 'B2', 'north', '2024-02-10', -12, NULL),
    (8, 'C3', 'south', '2024-02-11', 5, 7.75),
    (9, 'A1', 'south', '2024-03-01', -20, NULL),
    (10, 'A1', 'north', '2024-03-02', -45, NULL)
) AS v(id, sku, warehouse, moved, quantity, unit_cost)
;
CREATE VIEW reorder AS SELECT CAST(sku AS VARCHAR) AS sku, CAST(minimum AS INTEGER) AS minimum, CAST(supplier AS VARCHAR) AS supplier, CAST(lead_days AS INTEGER) AS lead_days FROM (VALUES
    ('A1', 40, 'Mugs Inc', 7),
    ('B2', 5, 'Lamps Co', 21),
    ('C3', 5, NULL, NULL),
    ('D4', 1, 'Clocks', 3)
) AS v(sku, minimum, supplier, lead_days)
;
CREATE VIEW salary_history AS SELECT CAST(employee AS INTEGER) AS employee, CAST(valid_from AS DATE) AS valid_from, CAST(valid_to AS DATE) AS valid_to, CAST(salary AS INTEGER) AS salary FROM (VALUES
    (4, '2019-11-20', '2020-12-31', 70000),
    (4, '2021-01-01', '2022-12-31', 80000),
    (4, '2023-01-01', NULL, 90000),
    (5, '2020-02-29', '2021-06-30', 75000),
    (5, '2021-07-01', NULL, 90000),
    (7, '2021-01-10', NULL, 120000),
    (8, '2023-09-30', NULL, 95000)
) AS v(employee, valid_from, valid_to, salary)
;
CREATE VIEW absences AS SELECT CAST(employee AS INTEGER) AS employee, CAST(kind AS VARCHAR) AS kind, CAST(first_day AS DATE) AS first_day, CAST(last_day AS DATE) AS last_day FROM (VALUES
    (4, 'holiday', '2024-03-01', '2024-03-08'),
    (4, 'sick', '2024-03-18', '2024-03-18'),
    (5, 'holiday', '2024-03-29', '2024-04-05'),
    (7, 'parental', '2024-01-15', NULL),
    (8, 'holiday', '2024-02-28', '2024-03-04')
) AS v(employee, kind, first_day, last_day)
;
CREATE VIEW tickets AS SELECT CAST(id AS INTEGER) AS id, CAST(customer AS VARCHAR) AS customer, CAST(opened AS TIMESTAMP) AS opened, CAST(first_reply AS TIMESTAMP) AS first_reply, CAST(closed AS TIMESTAMP) AS closed, CAST(priority AS VARCHAR) AS priority, CAST(team AS VARCHAR) AS team, CAST(subject AS VARCHAR) AS subject FROM (VALUES
    (1, 'Acme Ltd', '2024-04-01 09:00:00', '2024-04-01 09:20:00', '2024-04-01 15:00:00', 'high', 'web', 'Login fails with error 500'),
    (2, 'Bolt SA', '2024-04-01 16:30:00', '2024-04-02 09:00:00', '2024-04-05 12:00:00', 'low', 'web', 'Dark mode?'),
    (3, 'Acme Ltd', '2024-04-03 11:00:00', '2024-04-03 11:05:00', NULL, 'high', 'api', 'API returns 429 too often'),
    (4, 'Cog GmbH', '2024-04-05 17:45:00', NULL, '2024-04-05 18:00:00', 'normal', 'billing', 'Wrong VAT on invoice #5'),
    (5, 'Dynamo', '2024-04-08 08:00:00', '2024-04-08 10:30:00', '2024-04-09 08:00:00', 'normal', 'billing', 'Refund please'),
    (6, 'Bolt SA', '2024-04-08 09:00:00', '2024-04-08 09:10:00', '2024-04-08 09:30:00', 'urgent', 'web', 'Site is DOWN'),
    (7, 'Bolt SA', '2024-04-09 13:00:00', NULL, NULL, 'normal', NULL, 're: Site is DOWN')
) AS v(id, customer, opened, first_reply, closed, priority, team, subject)
;
CREATE VIEW ticket_changes AS SELECT CAST(ticket AS INTEGER) AS ticket, CAST(ts AS TIMESTAMP) AS ts, CAST(field AS VARCHAR) AS field, CAST(old AS VARCHAR) AS old, CAST(new AS VARCHAR) AS new FROM (VALUES
    (1, '2024-04-01 09:20:00', 'status', 'new', 'open'),
    (1, '2024-04-01 15:00:00', 'status', 'open', 'closed'),
    (2, '2024-04-02 09:00:00', 'status', 'new', 'open'),
    (2, '2024-04-03 09:00:00', 'status', 'open', 'waiting'),
    (2, '2024-04-04 09:00:00', 'status', 'waiting', 'open'),
    (2, '2024-04-05 12:00:00', 'status', 'open', 'closed'),
    (3, '2024-04-03 11:05:00', 'status', 'new', 'open'),
    (3, '2024-04-03 12:00:00', 'priority', 'normal', 'high')
) AS v(ticket, ts, field, old, new)
;
CREATE VIEW assignments AS SELECT CAST(visitor AS INTEGER) AS visitor, CAST(experiment AS VARCHAR) AS experiment, CAST(variant AS VARCHAR) AS variant, CAST(assigned AS TIMESTAMP) AS assigned FROM (VALUES
    (1, 'button', 'a', '2024-06-01 10:00:00'),
    (2, 'button', 'b', '2024-06-01 11:00:00'),
    (3, 'button', 'a', '2024-06-01 12:00:00'),
    (4, 'button', 'b', '2024-06-02 10:00:00'),
    (5, 'button', 'b', '2024-06-02 11:00:00'),
    (6, 'button', 'a', '2024-06-02 12:00:00'),
    (6, 'button', 'b', '2024-06-03 12:00:00'),
    (7, 'button', 'a', '2024-06-03 13:00:00'),
    (8, 'button', 'b', '2024-06-03 14:00:00'),
    (1, 'price', 'low', '2024-06-01 10:00:00'),
    (2, 'price', 'high', '2024-06-01 11:00:00')
) AS v(visitor, experiment, variant, assigned)
;
CREATE VIEW conversions AS SELECT CAST(visitor AS INTEGER) AS visitor, CAST(ts AS TIMESTAMP) AS ts, CAST(value AS DECIMAL(8,2)) AS value FROM (VALUES
    (1, '2024-06-01 10:30:00', 20.00),
    (2, '2024-06-01 11:10:00', 35.00),
    (2, '2024-06-02 09:00:00', 5.00),
    (4, '2024-06-02 10:01:00', 50.00),
    (5, '2024-06-01 09:00:00', 10.00),
    (8, '2024-06-10 14:00:00', 12.50)
) AS v(visitor, ts, value)
;
CREATE VIEW places AS SELECT CAST(id AS INTEGER) AS id, CAST(name AS VARCHAR) AS name, CAST(lat AS DOUBLE PRECISION) AS lat, CAST(lon AS DOUBLE PRECISION) AS lon, CAST(city AS VARCHAR) AS city FROM (VALUES
    (1, 'Central Station', 52.2288, 21.0033, 'Warsaw'),
    (2, 'Old Town', 52.2497, 21.0122, 'Warsaw'),
    (3, 'Airport', 52.1657, 20.9671, 'Warsaw'),
    (4, 'Brandenburg Gate', 52.5163, 13.3777, 'Berlin'),
    (5, 'Alexanderplatz', 52.5219, 13.4132, 'Berlin'),
    (6, 'Eiffel Tower', 48.8584, 2.2945, 'Paris'),
    (7, 'Null Island', 0, 0, NULL)
) AS v(id, name, lat, lon, city)
;
CREATE VIEW tracks AS SELECT CAST(trip AS INTEGER) AS trip, CAST(ts AS TIMESTAMP) AS ts, CAST(lat AS DOUBLE PRECISION) AS lat, CAST(lon AS DOUBLE PRECISION) AS lon FROM (VALUES
    (1, '2024-05-01 12:00:00', 52.2288, 21.0033),
    (1, '2024-05-01 12:05:00', 52.2350, 21.0080),
    (1, '2024-05-01 12:12:00', 52.2497, 21.0122),
    (2, '2024-05-01 08:00:00', 52.5163, 13.3777),
    (2, '2024-05-01 08:30:00', 52.5219, 13.4132)
) AS v(trip, ts, lat, lon)
;
CREATE VIEW articles AS SELECT CAST(id AS INTEGER) AS id, CAST(title AS VARCHAR) AS title, CAST(body AS VARCHAR) AS body, CAST(published AS DATE) AS published, CAST(author AS VARCHAR) AS author, CAST(topics AS VARCHAR) AS topics FROM (VALUES
    (1, 'How to clean a mug', 'A mug is easy to clean. Use warm water, soap and a brush. Never use bleach!', '2024-01-10', 'Ann', 'cleaning,kitchen'),
    (2, 'Lamps for small desks', 'The best lamp is one that fits. Our desk lamps start at $49.90.', '2024-02-01', 'Bob', 'office'),
    (3, 'Clean code, clean desk', 'Clean up your desk, and then clean up your code. Clean!', '2024-02-20', 'Ann', 'office,cleaning'),
    (4, 'Über Tee und Kaffee', 'Tee trinkt man aus einer Tasse. Kaffee auch.', '2024-03-01', 'Cid', 'kitchen'),
    (5, 'Untitled', NULL, '2024-03-05', NULL, NULL)
) AS v(id, title, body, published, author, topics)
;
CREATE VIEW legacy AS SELECT CAST(cust_no AS VARCHAR) AS cust_no, CAST(cust_name AS VARCHAR) AS cust_name, CAST(created AS VARCHAR) AS created, CAST(balance AS VARCHAR) AS balance, CAST(active AS VARCHAR) AS active, CAST(flags AS INTEGER) AS flags, CAST(notes AS VARCHAR) AS notes FROM (VALUES
    ('000123', 'MÜLLER, Hans', '31.12.2019', '1.234,50', 'Y', 5, 'vip;newsletter'),
    ('000124', 'smith, john', '01.02.2020', '-17,00', 'N', 0, NULL),
    ('000125', 'O''NEIL, Pat', '15.06.2021', '0,00', 'Y', 3, 'newsletter'),
    ('A00126', 'kowalska, ewa', '29.02.2020', NULL, 'y', 8, 'call back; vip'),
    ('000127', NULL, '00.00.0000', '12,5', '1', 1, NULL)
) AS v(cust_no, cust_name, created, balance, active, flags, notes)
