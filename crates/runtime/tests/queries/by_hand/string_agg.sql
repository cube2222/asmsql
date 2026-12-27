-- `string_agg`

SELECT o_custkey, string_agg(o_orderpriority, ', ' ORDER BY o_orderkey), string_agg(DISTINCT o_orderstatus, '' ORDER BY o_orderstatus), count(*) FROM orders GROUP BY o_custkey
;
SELECT n_name, string_agg(s_name, '; ' ORDER BY s_acctbal DESC, s_suppkey), string_agg(DISTINCT left(s_phone, 2), ',' ORDER BY left(s_phone, 2)) FROM supplier JOIN nation ON n_nationkey = s_nationkey GROUP BY n_name
;
SELECT l_returnflag, length(string_agg(l_comment, '')), length(string_agg(l_orderkey, ',')), length(string_agg(DISTINCT l_shipmode, '|')) FROM lineitem GROUP BY l_returnflag
;
SELECT r_name, n_name, string_agg(c_name, ',' ORDER BY c_custkey) FILTER (WHERE c_acctbal > 9990) FROM customer JOIN nation ON n_nationkey = c_nationkey JOIN region ON r_regionkey = n_regionkey GROUP BY ROLLUP (r_name, n_name)
;
SELECT p_brand, string_agg(DISTINCT p_container, ', ' ORDER BY p_container DESC), max(p_size) FROM part WHERE p_size < 3 GROUP BY p_brand HAVING count(*) > 100
;
SELECT s_suppkey, string_agg(s_name, ',') OVER (PARTITION BY s_nationkey % 2, s_suppkey // 10) IS NULL, length(string_agg(s_name, ',') OVER (PARTITION BY s_nationkey)) FROM supplier
;
SELECT string_agg(t, ' ' ORDER BY k), string_agg(DISTINCT t, ' ' ORDER BY t) FROM (SELECT n_nationkey AS k, n_name AS t FROM nation UNION ALL SELECT r_regionkey + 100, r_name FROM region UNION ALL SELECT 200, NULL) AS u
;
SELECT c_nationkey, (SELECT string_agg(o_clerk, ',' ORDER BY o_orderkey) FROM orders WHERE o_custkey = c_custkey AND o_totalprice > 300000) FROM customer WHERE c_custkey < 20000
;
SELECT k, string_agg(v, '-' ORDER BY v) FROM (SELECT o_orderdate AS v, o_custkey % 5000 AS k FROM orders WHERE o_orderstatus = 'P') AS t GROUP BY k ORDER BY k LIMIT 500
;
SELECT string_agg(x, ','), string_agg(DISTINCT x, ',' ORDER BY length(x)) FROM (VALUES ('a')) AS t(x) WHERE x = 'b'
;
-- DuckDB: string_agg(substring('abcdefghijklmnopqrstuvwxyz', (o_custkey % 26)::INT + 1, 1), '|') → string_agg(substring('abcdefghijklmnopqrstuvwxyz', (o_custkey % 26)::INT + 1, 1), '|' ORDER BY o_orderkey)
SELECT string_agg(substring('abcdefghijklmnopqrstuvwxyz', (o_custkey % 26)::INT + 1, 1), '|') FROM orders
;
-- DuckDB: string_agg(o_custkey, '|') → string_agg(o_custkey, '|' ORDER BY o_orderkey)
SELECT o_custkey % 7 AS k, string_agg(o_custkey, '|') FROM orders GROUP BY k
;
-- DuckDB: string_agg(CASE WHEN o_custkey % 9 = 0 THEN o_comment ELSE o_orderstatus END, '|') → string_agg(CASE WHEN o_custkey % 9 = 0 THEN o_comment ELSE o_orderstatus END, '|' ORDER BY o_orderkey)
SELECT o_custkey AS k, string_agg(CASE WHEN o_custkey % 9 = 0 THEN o_comment ELSE o_orderstatus END, '|') FROM orders GROUP BY k
;
-- DuckDB: string_agg(o_comment, '|') → string_agg(o_comment, '|' ORDER BY o_orderkey)
SELECT k, length(s), left(s, 100), right(s, 100) FROM (SELECT o_custkey % 3000 AS k, string_agg(o_comment, '|') AS s FROM orders GROUP BY k) AS g
;
-- DuckDB: string_agg(CASE WHEN o_custkey % 2 = 0 THEN '' ELSE 'ab' END, '|') → string_agg(CASE WHEN o_custkey % 2 = 0 THEN '' ELSE 'ab' END, '|' ORDER BY o_orderkey)
SELECT o_custkey % 3000 AS k, string_agg(CASE WHEN o_custkey % 2 = 0 THEN '' ELSE 'ab' END, '|') FROM orders GROUP BY k
;
-- DuckDB: string_agg(CASE WHEN o_custkey % 3 > 0 THEN o_clerk END, '|') → string_agg(CASE WHEN o_custkey % 3 > 0 THEN o_clerk END, '|' ORDER BY o_orderkey)
SELECT k % 1000 AS m, count(*), count(s), min(s), max(s) FROM (SELECT o_orderkey AS k, string_agg(CASE WHEN o_custkey % 3 > 0 THEN o_clerk END, '|') AS s FROM orders GROUP BY k) AS g GROUP BY m
