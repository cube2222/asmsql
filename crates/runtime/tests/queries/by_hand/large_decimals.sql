SELECT l_returnflag, l_linestatus, sum(l_quantity), sum(l_extendedprice) AS price, sum(l_extendedprice * (1 - l_discount)), sum(l_extendedprice * 100 * (1 - l_discount) * (1 + l_tax)) AS charge, avg(l_quantity), avg(l_extendedprice * 100 * (1 - l_discount) * (1 + l_tax)), count(*) FROM lineitem WHERE l_shipdate <= DATE '1998-09-02' GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus
;
SELECT sum(l_extendedprice * 1000 * l_discount * l_tax * l_quantity) FROM lineitem
;
SELECT l_shipmode, sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) AS charge FROM lineitem GROUP BY l_shipmode ORDER BY charge DESC LIMIT 3
;
SELECT o_custkey, sum(o_totalprice * 100 * o_totalprice) AS total FROM orders GROUP BY o_custkey ORDER BY total DESC, o_custkey LIMIT 20
;
SELECT ps_partkey, sum(ps_supplycost * ps_availqty) AS value FROM partsupp JOIN supplier ON ps_suppkey = s_suppkey GROUP BY ps_partkey HAVING sum(ps_supplycost * ps_availqty) > (SELECT sum(ps_supplycost * ps_availqty) * 0.0000100000 FROM partsupp) ORDER BY value DESC LIMIT 20
;
SELECT sum(ps_supplycost * ps_availqty) * 0.0001000000, sum(ps_supplycost * ps_availqty) * 0.00000001 + 5 FROM partsupp
;
SELECT 100.00 * sum(CASE WHEN p_type LIKE 'PROMO%' THEN l_extendedprice * (1 - l_discount) ELSE 0 END) / sum(l_extendedprice * (1 - l_discount)) AS promo_revenue FROM lineitem JOIN part ON l_partkey = p_partkey
;
SELECT flag, max(charge), min(charge), count(charge) FROM (SELECT l_returnflag AS flag, l_shipmode, sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) AS charge FROM lineitem GROUP BY l_returnflag, l_shipmode) GROUP BY flag ORDER BY flag
;
SELECT l_shipmode, round(sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)), 2) AS charge, 100.0 * sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) / sum(sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax))) OVER () AS percent, rank() OVER (ORDER BY sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) DESC) AS place FROM lineitem GROUP BY l_shipmode ORDER BY place
;
WITH months AS (SELECT date_trunc('month', l_shipdate) AS month, sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) AS charge FROM lineitem GROUP BY 1) SELECT month, charge, sum(charge) OVER (ORDER BY month) AS so_far, charge - lag(charge) OVER (ORDER BY month) AS change, avg(charge) OVER (ORDER BY month ROWS 2 PRECEDING) AS smooth FROM months ORDER BY month LIMIT 30
;
SELECT l_returnflag, l_linestatus, sum(charge), avg(charge), max(charge), min(charge)::DECIMAL(38, 2) FROM (SELECT l_returnflag, l_linestatus, l_shipmode, sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) AS charge FROM lineitem GROUP BY ALL) GROUP BY ROLLUP (l_returnflag, l_linestatus) ORDER BY ALL
;
SELECT kind, total, abs(total), total::VARCHAR FROM (SELECT 'charged' AS kind, sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) AS total FROM lineitem UNION ALL SELECT 'discount', -sum(l_extendedprice * 1000 * l_discount * (1 + l_tax)) FROM lineitem UNION ALL SELECT 'cost', sum(ps_supplycost * ps_availqty)::DECIMAL(38, 6) FROM partsupp) ORDER BY total
;
SELECT s_nationkey, sum(ps_supplycost * ps_availqty) * 1000000 AS cost FROM partsupp JOIN supplier ON ps_suppkey = s_suppkey GROUP BY s_nationkey HAVING sum(ps_supplycost * ps_availqty) * 1000000 > (SELECT sum(ps_supplycost * ps_availqty) * 1000000 / 25 FROM partsupp) ORDER BY cost DESC
;
-- DuckDB: l_extendedprice * l_extendedprice → l_extendedprice::DECIMAL(38, 2) * l_extendedprice
SELECT l_shipmode, sum(l_extendedprice * l_extendedprice), max(l_extendedprice * l_extendedprice * l_quantity * 100000) FROM lineitem GROUP BY l_shipmode ORDER BY 2 DESC
;
WITH ids AS (SELECT (o_orderkey || lpad(o_custkey::VARCHAR, 15, '0'))::DECIMAL(38, 0) AS id, o_orderstatus AS status FROM orders) SELECT status, count(*), min(id), max(id), count(DISTINCT id % 1000003) FROM ids WHERE id > 1234567000000000012345 GROUP BY status
;
SELECT o_orderpriority, sum((o_totalprice::DOUBLE * 1e12)::DECIMAL(38, 4)) AS total, round(max(o_totalprice) * 123456789012345.678901, 3) AS largest FROM orders GROUP BY o_orderpriority ORDER BY o_orderpriority
;
SELECT c_custkey, c_acctbal, TRY_CAST(replace(c_phone, '-', '') || c_custkey || '.25' AS DECIMAL(38, 1)) AS number, TRY_CAST(c_name AS DECIMAL(38, 1)) FROM customer WHERE c_acctbal * 10000000000000000000 > 99990000000000000000000 ORDER BY number LIMIT 20
;
SELECT n_regionkey, sum(DISTINCT total), avg(DISTINCT total), count(*) FROM (SELECT n_regionkey, c_mktsegment, sum(c_acctbal::DECIMAL(30, 10) * 1000000000) AS total FROM customer JOIN nation ON c_nationkey = n_nationkey GROUP BY ROLLUP (n_regionkey, c_mktsegment)) AS t GROUP BY n_regionkey
