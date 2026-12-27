-- Lists, `array_agg` and `unnest`

SELECT o_custkey % 5000 AS k, array_agg(o_orderkey ORDER BY o_orderkey) AS a, array_agg(DISTINCT o_orderpriority ORDER BY o_orderpriority) AS b FROM orders WHERE o_orderkey < 60000 GROUP BY 1
;
SELECT k, a[1], a[-1], a[2:3], a[100], array_length(a), array_length(a, 1), cardinality(a) FROM (SELECT o_custkey AS k, array_agg(o_totalprice ORDER BY o_totalprice, o_orderkey) AS a FROM orders GROUP BY o_custkey) AS t WHERE k < 3000
;
SELECT array_length([]::INTEGER[]), array_length([]::INTEGER[], 1), array_length(NULL::INTEGER[]), array_length(NULL::INTEGER[], 1), array_length([NULL]::INTEGER[], 1)
;
SELECT n, count(*), sum(x) FROM (SELECT o_custkey % 7 AS n, unnest(array_agg(o_orderkey)) AS x FROM orders GROUP BY o_custkey) AS t GROUP BY n
;
SELECT c_nationkey, w, count(*) FROM (SELECT c_nationkey, unnest(string_to_array(c_comment, ' ')) AS w FROM customer) AS t WHERE w LIKE 'pa%' GROUP BY 1, 2
;
SELECT count(*), sum(array_length(a)), min(a), max(a) FROM (SELECT string_to_array(p_name, ' ') AS a FROM part) AS t
;
SELECT a, count(*) AS n FROM (SELECT o_custkey, array_agg(DISTINCT o_orderstatus ORDER BY o_orderstatus) AS a FROM orders GROUP BY o_custkey) AS t GROUP BY a
;
SELECT count(*) FROM (SELECT array_agg(l_partkey ORDER BY l_partkey) AS a FROM lineitem GROUP BY l_orderkey) AS t WHERE 155190 = ANY(a) OR array_contains(a, 7706)
;
SELECT x.k, x.a, y.a FROM (SELECT o_custkey AS k, array_agg(o_orderkey ORDER BY o_orderkey) AS a FROM orders WHERE o_orderkey < 9000 GROUP BY 1) AS x LEFT JOIN (SELECT o_custkey AS k, array_agg(o_orderkey ORDER BY o_orderkey) AS a FROM orders WHERE o_orderkey BETWEEN 5000 AND 12000 GROUP BY 1) AS y ON x.a = y.a
;
SELECT p_brand, sum(l_quantity), count(DISTINCT l_suppkey), array_length(array_agg(DISTINCT l_shipmode)), array_agg(DISTINCT l_shipmode ORDER BY l_shipmode) FROM lineitem JOIN part ON p_partkey = l_partkey WHERE p_size < 10 GROUP BY p_brand
;
SELECT r_name, array_agg(n_name ORDER BY n_name DESC) AS n, array_agg(CASE WHEN n_nationkey % 3 = 0 THEN n_nationkey END ORDER BY n_nationkey) AS m FROM nation JOIN region ON r_regionkey = n_regionkey GROUP BY r_name
;
WITH RECURSIVE r(path, k) AS (SELECT [n_nationkey], n_nationkey FROM nation WHERE n_nationkey < 3 UNION ALL SELECT array_append(path, n_nationkey), n_nationkey FROM r JOIN nation ON n_regionkey = k % 5 AND NOT array_contains(path, n_nationkey) WHERE array_length(path) < 3) SELECT path FROM r
;
SELECT array_to_string(array_agg(o_clerk ORDER BY o_clerk, o_orderkey), '|') FROM orders WHERE o_custkey < 200 GROUP BY o_custkey
;
SELECT array_agg(a ORDER BY a) FROM (SELECT o_custkey % 3 AS g, array_agg(o_orderkey ORDER BY o_orderkey) AS a FROM orders WHERE o_orderkey < 2000 GROUP BY o_custkey) AS t GROUP BY g
;
SELECT k, x FROM (SELECT o_custkey AS k, array_agg(o_orderdate ORDER BY o_orderdate) AS d FROM orders WHERE o_custkey < 100 GROUP BY 1) AS t, unnest(d) AS u(x) WHERE x >= DATE '1995-01-01'
;
SELECT count(*), count(x), sum(x) FROM (SELECT unnest([1, NULL, 3]) + n_nationkey AS x FROM nation) AS t
;
SELECT a, a || [n_nationkey], [n_nationkey, NULL] = [n_nationkey, NULL], [1, 2] < [1, n_nationkey] FROM (SELECT n_nationkey, [n_regionkey, n_nationkey * 2] AS a FROM nation) AS t
;
SELECT p, count(*) FROM (SELECT o_custkey, array_position(array_agg(o_orderpriority ORDER BY o_orderkey), '1-URGENT') AS p FROM orders GROUP BY o_custkey) AS t GROUP BY p
