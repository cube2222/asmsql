-- As in PostgreSQL, DuckDB and DataFusion
SELECT sku, warehouse, sum(quantity) AS on_hand FROM stock_moves GROUP BY sku, warehouse HAVING sum(quantity) <> 0 ORDER BY sku, warehouse
-- sku | warehouse | on_hand
-- A1 | north | 5
-- A1 | south | 30
-- B2 | north | -2
-- C3 | south | 5
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sku, moved, quantity, sum(quantity) OVER (PARTITION BY sku, warehouse ORDER BY moved, id) AS level, warehouse FROM stock_moves ORDER BY sku, warehouse, moved, id
-- sku | moved | quantity | level | warehouse
-- A1 | 2024-01-01 | 100 | 100 | north
-- A1 | 2024-01-10 | -30 | 70 | north
-- A1 | 2024-02-01 | -60 | 10 | north
-- A1 | 2024-02-05 | 40 | 50 | north
-- A1 | 2024-03-02 | -45 | 5 | north
-- A1 | 2024-01-12 | 50 | 50 | south
-- A1 | 2024-03-01 | -20 | 30 | south
-- B2 | 2024-01-15 | 10 | 10 | north
-- B2 | 2024-02-10 | -12 | -2 | north
-- C3 | 2024-02-11 | 5 | 5 | south
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sku, warehouse, min(moved) AS went_negative FROM (SELECT *, sum(quantity) OVER (PARTITION BY sku, warehouse ORDER BY moved, id) AS level FROM stock_moves) t WHERE level < 0 GROUP BY sku, warehouse
-- sku | warehouse | went_negative
-- B2 | north | 2024-02-10
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT r.sku, coalesce(s.on_hand, 0) AS on_hand, r.minimum, greatest(r.minimum - coalesce(s.on_hand, 0), 0) AS to_order, coalesce(r.supplier, '?') AS supplier, DATE '2024-03-05' + coalesce(r.lead_days, 14) AS expected FROM reorder r LEFT JOIN (SELECT sku, sum(quantity) AS on_hand FROM stock_moves GROUP BY sku) s USING (sku) WHERE coalesce(s.on_hand, 0) < r.minimum ORDER BY r.sku
-- sku | on_hand | minimum | to_order | supplier | expected
-- A1 | 35 | 40 | 5 | Mugs Inc | 2024-03-12
-- B2 | -2 | 5 | 7 | Lamps Co | 2024-03-26
-- D4 | 0 | 1 | 1 | Clocks | 2024-03-08
;
-- As in PostgreSQL and DuckDB
SELECT sku, sum(quantity * unit_cost) / sum(quantity) AS average_cost FROM stock_moves WHERE quantity > 0 GROUP BY sku ORDER BY sku
-- sku | average_cost
-- A1 | 2.1578947368421053
-- B2 | 15.0
-- C3 | 7.75
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT s.sku, s.on_hand, s.on_hand * c.unit_cost AS value FROM (SELECT sku, sum(quantity) AS on_hand FROM stock_moves GROUP BY sku) s JOIN (SELECT DISTINCT ON (sku) sku, unit_cost FROM stock_moves WHERE unit_cost IS NOT NULL ORDER BY sku, moved DESC, id DESC) c ON c.sku = s.sku ORDER BY value DESC, s.sku
-- sku | on_hand | value
-- A1 | 35 | 87.50
-- C3 | 5 | 38.75
-- B2 | -2 | -30.00
;
-- As in PostgreSQL and DuckDB
SELECT date_trunc('month', moved)::date AS month, sum(quantity) FILTER (WHERE quantity > 0) AS received, -sum(quantity) FILTER (WHERE quantity < 0) AS shipped, sum(sum(quantity)) OVER (ORDER BY date_trunc('month', moved)) AS closing FROM stock_moves GROUP BY 1, date_trunc('month', moved) ORDER BY 1
-- month | received | shipped | closing
-- 2024-01-01 | 160 | 30 | 130
-- 2024-02-01 | 45 | 72 | 103
-- 2024-03-01 | NULL | 65 | 38
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sku, max(moved) FILTER (WHERE quantity < 0) AS last_sale, DATE '2024-03-05' - max(moved) FILTER (WHERE quantity < 0) AS days_ago FROM stock_moves GROUP BY sku ORDER BY days_ago DESC NULLS FIRST, sku
-- sku | last_sale | days_ago
-- C3 | NULL | NULL
-- B2 | 2024-02-10 | 24
-- A1 | 2024-03-02 | 3
;
-- As in DuckDB and DataFusion
WITH moves AS (SELECT sku, warehouse, moved, sum(quantity) OVER (PARTITION BY sku, warehouse ORDER BY moved, id) AS level, coalesce(lead(moved) OVER (PARTITION BY sku, warehouse ORDER BY moved, id), DATE '2024-04-01') AS until FROM stock_moves)
SELECT sku, warehouse, sum(level * (until - moved)) / sum(until - moved)::float AS average_level FROM moves GROUP BY sku, warehouse ORDER BY sku, warehouse
-- sku | warehouse | average_level
-- A1 | north | 43.186813
-- A1 | south | 42.25
-- B2 | north | 2.051948
-- C3 | south | 5.0
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sku, sum(CASE warehouse WHEN 'north' THEN quantity ELSE 0 END) AS north, sum(CASE warehouse WHEN 'south' THEN quantity ELSE 0 END) AS south, sum(quantity) AS total FROM stock_moves GROUP BY sku ORDER BY sku
-- sku | north | south | total
-- A1 | 5 | 30 | 35
-- B2 | -2 | 0 | -2
-- C3 | 0 | 5 | 5
;
-- As in PostgreSQL and DuckDB
SELECT d::date AS day, (SELECT coalesce(sum(quantity), 0) FROM stock_moves WHERE sku = 'A1' AND moved <= d) AS a1 FROM generate_series(DATE '2024-01-01', DATE '2024-03-01', INTERVAL '10 days') AS s(d) ORDER BY d
-- day | a1
-- 2024-01-01 | 100
-- 2024-01-11 | 70
-- 2024-01-21 | 120
-- 2024-01-31 | 120
-- 2024-02-10 | 100
-- 2024-02-20 | 100
-- 2024-03-01 | 80
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT p.name, p.category, coalesce(sum(i.quantity), 0) AS sold, rank() OVER (PARTITION BY p.category ORDER BY coalesce(sum(i.quantity), 0) DESC) AS place FROM products p LEFT JOIN items i ON i.product_id = p.id GROUP BY p.id, p.name, p.category ORDER BY p.category, place, p.name
-- name | category | sold | place
-- Old Clock | decor | 0 | 1
-- Red Mug | kitchen | 4 | 1
-- Tea Towel | kitchen | 4 | 1
-- Desk Lamp | office | 7 | 1
-- Notebook A5 | office | 4 | 2
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT count(*) FILTER (WHERE quantity > 0) AS receipts, count(*) FILTER (WHERE quantity < 0) AS issues, count(DISTINCT sku) AS skus, count(DISTINCT (sku, warehouse)) AS places FROM stock_moves
-- receipts | issues | skus | places
-- 5 | 5 | 3 | 4
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT sku FROM reorder EXCEPT SELECT sku FROM stock_moves ORDER BY sku
-- sku
-- D4
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT m.sku, m.moved, m.quantity, r.minimum FROM stock_moves m, reorder r WHERE m.sku = r.sku AND abs(m.quantity) > r.minimum ORDER BY m.id
-- sku | moved | quantity | minimum
-- A1 | 2024-01-01 | 100 | 40
-- A1 | 2024-01-12 | 50 | 40
-- B2 | 2024-01-15 | 10 | 5
-- A1 | 2024-02-01 | -60 | 40
-- B2 | 2024-02-10 | -12 | 5
-- A1 | 2024-03-02 | -45 | 40
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT category, count(*) AS products, sum(price) AS list_value, min(price) || ' - ' || max(price) AS range, avg(price)::numeric(10, 2) AS average FROM products GROUP BY category ORDER BY products DESC, category
-- category | products | list_value | range | average
-- kitchen | 2 | 45.00 | 20.00 - 25.00 | 22.50
-- office | 2 | 62.15 | 12.25 - 49.90 | 31.08
-- decor | 1 | 120.00 | 120.00 - 120.00 | 120.00
;
-- As in PostgreSQL, DuckDB and DataFusion
WITH abc AS (SELECT p.id, p.name, sum(i.quantity * i.price) AS revenue FROM products p JOIN items i ON i.product_id = p.id GROUP BY p.id, p.name)
SELECT name, revenue, CASE ntile(3) OVER (ORDER BY revenue DESC, id) WHEN 1 THEN 'A' WHEN 2 THEN 'B' ELSE 'C' END AS class FROM abc ORDER BY revenue DESC, name
-- name | revenue | class
-- Desk Lamp | 345.00 | A
-- Red Mug | 100.10 | A
-- Tea Towel | 80.00 | B
-- Notebook A5 | 47.75 | C
