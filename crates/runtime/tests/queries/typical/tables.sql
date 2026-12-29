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
