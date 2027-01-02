-- UUIDs, calculated from the keys of the tables

SELECT md5(c_custkey::VARCHAR)::UUID AS id, count(*), sum(o_totalprice), max(o_orderdate) FROM orders JOIN customer ON c_custkey = o_custkey GROUP BY id ORDER BY id LIMIT 20
;
WITH o AS (SELECT md5(o_orderkey::VARCHAR)::UUID AS id, md5(o_custkey::VARCHAR)::UUID AS customer, o_totalprice FROM orders), c AS (SELECT md5(c_custkey::VARCHAR)::UUID AS id, c_mktsegment, c_nationkey FROM customer) SELECT c_mktsegment, count(*), sum(o_totalprice), min(o.id), max(customer) FROM o JOIN c ON c.id = o.customer WHERE c_nationkey < 10 GROUP BY c_mktsegment
;
WITH o AS (SELECT md5(o_orderkey::VARCHAR)::UUID AS id, md5(o_custkey::VARCHAR)::UUID AS customer, o_orderdate, o_orderkey FROM orders) SELECT customer, id, o_orderdate FROM o WHERE customer IN (upper(md5('7'))::UUID, md5('10')::UUID, md5('11')::UUID) QUALIFY row_number() OVER (PARTITION BY customer ORDER BY o_orderdate DESC, o_orderkey) <= 3
;
SELECT left(id::VARCHAR, 1) AS digit, count(DISTINCT id), min(id) FROM (SELECT md5(l_partkey::VARCHAR)::UUID AS id FROM lineitem WHERE l_shipdate < DATE '1994-01-01') GROUP BY digit ORDER BY digit
;
SELECT id, n FROM (SELECT md5(l_suppkey::VARCHAR)::UUID AS id, count(*) AS n FROM lineitem GROUP BY id HAVING count(*) > 580) WHERE id > '80000000-0000-0000-0000-000000000000' ORDER BY n DESC, id LIMIT 15
;
SELECT count(*), count(n), max(n) FROM (SELECT DISTINCT md5(s_suppkey::VARCHAR)::UUID AS id FROM supplier) AS s LEFT JOIN (SELECT md5(ps_suppkey::VARCHAR) AS text, count(*) AS n FROM partsupp WHERE ps_availqty < 100 GROUP BY text) AS p ON s.id = p.text
