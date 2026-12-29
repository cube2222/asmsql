-- What makes writing queries by hand comfortable, such as names from the same `SELECT`.
SELECT l_returnflag, l_extendedprice * (1 - l_discount) AS net, net * (1 + l_tax) AS gross, gross - net AS tax
FROM lineitem WHERE net > 100000 AND l_shipdate < DATE '1992-06-01'
;
SELECT l_returnflag, l_linestatus, sum(l_extendedprice * (1 - l_discount)) AS revenue, count(*) AS n, revenue / n AS average, rank() OVER (ORDER BY revenue DESC) AS place
FROM lineitem WHERE l_shipdate <= DATE '1998-09-02' GROUP BY ALL
;
SELECT year(o_orderdate) AS year, o_orderpriority AS priority, count(*) AS orders, sum(o_totalprice) AS total FROM orders GROUP BY ALL HAVING total > 100000000 ORDER BY ALL
;
SELECT * EXCLUDE (o_comment, o_clerk) REPLACE (o_totalprice * 2 AS o_totalprice) FROM orders WHERE o_totalprice > 480000
;
SELECT * EXCLUDE (c_comment, c_address, c_phone, n_comment) RENAME (n_name AS country) FROM customer JOIN nation ON c_nationkey = n_nationkey WHERE c_acctbal > 9980
;
SELECT * LIKE '%key%' FROM lineitem WHERE l_quantity = 50 AND l_discount = 0.1 AND l_shipmode = 'AIR' AND l_tax = 0
;
SELECT max(COLUMNS('^o_.*(date|priority)$')), count(DISTINCT COLUMNS(* EXCLUDE (o_comment))) FROM orders
;
SELECT s_nationkey, min(COLUMNS(* EXCLUDE (s_nationkey, s_comment))) FROM supplier GROUP BY ALL
;
SELECT count(*) FROM part WHERE COLUMNS('^p_(name|type|container)$') LIKE '%e%'
;
SELECT * EXCLUDE (p_comment, p_partkey, p_name, p_retailprice, p_size, p_container), count(*) AS n, avg(p_retailprice) AS price FROM part GROUP BY ALL HAVING n > 60
;
FROM nation JOIN region ON n_regionkey = r_regionkey SELECT r_name, count(*) AS n, min(n_name) GROUP BY r_name
;
FROM region
;
WITH large AS (FROM orders WHERE o_totalprice > 450000) FROM large SELECT year(o_orderdate) AS y, count(*) AS n, max(o_totalprice) GROUP BY y ORDER BY y LIMIT 3
;
SELECT c_mktsegment AS segment, (SELECT count(*) FROM orders WHERE o_custkey = c_custkey) AS orders, count(*) AS customers FROM customer WHERE c_nationkey = 3 GROUP BY ALL
;
-- The name is about the line, and the subquery needs it as well.
SELECT l_orderkey, l_quantity * 2 AS wanted, (SELECT count(*) FROM partsupp WHERE ps_partkey = l_partkey AND ps_availqty > wanted) AS enough
FROM lineitem WHERE wanted = 100 AND l_shipdate BETWEEN DATE '1995-03-01' AND DATE '1995-03-03'
;
SELECT if(o_totalprice > 300000, 'large', if(o_totalprice > 100000, 'medium', 'small')) AS size, count(*), sum(o_totalprice) FROM orders GROUP BY size
;
SELECT md5(n_name), md5(n_comment) AS h FROM nation WHERE h < '8'
;
-- DuckDB: count(DISTINCT hash(o_custkey, o_orderstatus, o_orderpriority)) → (SELECT count(*) FROM (SELECT DISTINCT o_custkey, o_orderstatus, o_orderpriority FROM orders))
SELECT count(DISTINCT hash(o_custkey, o_orderstatus, o_orderpriority)) AS n FROM orders LIMIT 1
;
SELECT count(*), sum(l_quantity) FROM lineitem WHERE l_orderkey BETWEEN 1_000 AND 1_000_000
;
SELECT L_RETURNFLAG, count(*), sum(l_quantity) FROM lineitem WHERE l_quantity = '5' OR l_linenumber IN ('6', '7') AND l_discount BETWEEN '0.02' AND '0.04' GROUP BY l_returnflag
;
SELECT p_size, count(*), max(p_name ORDER BY p_partkey), coalesce(nullif(p_size, '7'), '0') AS size FROM part WHERE '45' < p_size OR p_size < '9' GROUP BY p_size
;
WITH big AS MATERIALIZED (SELECT * FROM orders WHERE o_totalprice > '400000'), small AS NOT MATERIALIZED (SELECT * FROM big WHERE extract('year' FROM o_orderdate) = 1995) SELECT count(*), sum(ALL o_custkey) FROM small
;
TABLE region ORDER BY r_name COLLATE "C" DESC
