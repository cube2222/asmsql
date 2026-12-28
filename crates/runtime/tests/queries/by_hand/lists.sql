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
;
-- DuckDB: array_agg(substring('abcdefghijklmnopqrstuvwxyz', (o_custkey % 26)::INT + 1, 1)) → array_agg(substring('abcdefghijklmnopqrstuvwxyz', (o_custkey % 26)::INT + 1, 1) ORDER BY o_orderkey)
SELECT array_agg(substring('abcdefghijklmnopqrstuvwxyz', (o_custkey % 26)::INT + 1, 1)) FROM orders
;
-- DuckDB: array_agg(o_custkey) → array_agg(o_custkey ORDER BY o_orderkey)
SELECT o_custkey % 3000 AS k, array_agg(o_custkey) FROM orders GROUP BY k
;
-- DuckDB: array_agg(CASE WHEN o_custkey % 9 = 0 THEN o_comment ELSE o_orderstatus END) → array_agg(CASE WHEN o_custkey % 9 = 0 THEN o_comment ELSE o_orderstatus END ORDER BY o_orderkey)
SELECT o_custkey AS k, array_agg(CASE WHEN o_custkey % 9 = 0 THEN o_comment ELSE o_orderstatus END) FROM orders GROUP BY k
;
-- DuckDB: array_agg(CASE WHEN o_custkey % 3 > 0 THEN o_clerk END) → array_agg(CASE WHEN o_custkey % 3 > 0 THEN o_clerk END ORDER BY o_orderkey)
SELECT o_custkey % 7 AS k, array_agg(CASE WHEN o_custkey % 3 > 0 THEN o_clerk END) FROM orders GROUP BY k
;
-- DuckDB: array_agg(CASE WHEN o_custkey % 2 = 0 THEN '' ELSE 'ab' END) → array_agg(CASE WHEN o_custkey % 2 = 0 THEN '' ELSE 'ab' END ORDER BY o_orderkey)
SELECT k % 1000 AS m, count(*), min(a), max(a) FROM (SELECT o_orderkey AS k, array_agg(CASE WHEN o_custkey % 2 = 0 THEN '' ELSE 'ab' END) AS a FROM orders GROUP BY k) AS g GROUP BY m
;
-- DuckDB: array_agg(o_comment) → array_agg(o_comment ORDER BY o_orderkey)
SELECT k, array_length(a), a[1], a[-1], a[1000:1003] FROM (SELECT o_custkey % 7 AS k, array_agg(o_comment) AS a FROM orders GROUP BY k) AS g
;
-- DuckDB: array_agg(l_partkey) → array_agg(l_partkey ORDER BY l_orderkey, l_linenumber)
SELECT k, array_length(a), a[1], a[2], a[-1], a[array_length(a) // 2 + 1] FROM (SELECT l_linenumber AS k, array_agg(l_partkey) AS a FROM lineitem GROUP BY k) AS g
;
-- DuckDB: array_agg(l_extendedprice) → array_agg(l_extendedprice ORDER BY l_orderkey, l_linenumber)
SELECT k, array_length(a), a[1], a[2], a[-1], a[array_length(a) // 2 + 1] FROM (SELECT l_suppkey AS k, array_agg(l_extendedprice) AS a FROM lineitem GROUP BY k) AS g
;
-- DuckDB: array_agg(CASE WHEN l_quantity > 5 THEN l_partkey END) → array_agg(CASE WHEN l_quantity > 5 THEN l_partkey END ORDER BY l_orderkey, l_linenumber)
SELECT k, array_length(a), a[1], a[2], a[-1], a[array_length(a) // 2 + 1] FROM (SELECT l_suppkey AS k, array_agg(CASE WHEN l_quantity > 5 THEN l_partkey END) AS a FROM lineitem GROUP BY k) AS g
;
-- DuckDB: array_agg(CASE WHEN l_quantity = 5 THEN l_orderkey END) → array_agg(CASE WHEN l_quantity = 5 THEN l_orderkey END ORDER BY l_orderkey, l_linenumber)
SELECT k, array_length(a), a[1], a[2], a[-1], a[array_length(a) // 2 + 1] FROM (SELECT l_partkey AS k, array_agg(CASE WHEN l_quantity = 5 THEN l_orderkey END) AS a FROM lineitem GROUP BY k) AS g
;
SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_shipdate, l_partkey), array_agg(l_shipdate ORDER BY l_linenumber) FROM lineitem WHERE l_orderkey < 200000 GROUP BY k
;
SELECT k, array_length(a), a[1], a[2], a[-1], a[array_length(a) // 2 + 1] FROM (SELECT l_suppkey AS k, array_agg(l_partkey ORDER BY l_shipdate, l_partkey, l_orderkey, l_linenumber) AS a FROM lineitem WHERE l_orderkey > 3000000 GROUP BY k) AS g
;
SELECT k, array_length(a), a[1], a[2], a[-1], a[array_length(a) // 2 + 1] FROM (SELECT l_suppkey AS k, array_agg(l_extendedprice::DOUBLE ORDER BY l_extendedprice DESC, l_orderkey, l_linenumber) AS a FROM lineitem WHERE l_orderkey > 3000000 GROUP BY k) AS g
;
SELECT l_orderkey AS k, array_agg(l_shipmode ORDER BY l_shipmode DESC, l_linenumber), array_agg(l_extendedprice ORDER BY l_extendedprice) FROM lineitem WHERE l_orderkey > 5800000 GROUP BY k
;
SELECT l_suppkey AS k, array_agg(DISTINCT l_quantity ORDER BY l_quantity), array_agg(DISTINCT l_shipmode ORDER BY l_shipmode) FROM lineitem GROUP BY k
;
SELECT k, array_length(a), a[1:3], a[-3:-1] FROM (SELECT l_linenumber AS k, array_agg(DISTINCT l_comment ORDER BY l_comment) AS a FROM lineitem WHERE l_orderkey < 1500000 GROUP BY k) AS g
;
SELECT k, unnest(a), unnest(s) FROM (SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_linenumber) AS a, array_agg(l_shipmode ORDER BY l_linenumber) AS s FROM lineitem WHERE l_orderkey % 128 = 1 GROUP BY l_orderkey) AS g
;
SELECT v, count(*), sum(k), min(o), max(o) FROM (SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_linenumber) AS a, array_agg(l_shipmode ORDER BY l_linenumber) AS s FROM lineitem WHERE l_orderkey < 1500000 GROUP BY l_orderkey) AS g, unnest(g.s) WITH ORDINALITY AS u(v, o) WHERE o % 2 = 1 GROUP BY v
;
SELECT p_name, count(*), sum(k) FROM (SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_linenumber) AS a, array_agg(l_shipmode ORDER BY l_linenumber) AS s FROM lineitem WHERE l_orderkey < 1500000 GROUP BY l_orderkey) AS g, unnest(g.a) AS u(v) JOIN part ON p_partkey = v WHERE v < 5000 GROUP BY p_name
;
SELECT s, count(*), min(k) FROM (SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_linenumber) AS a, array_agg(l_shipmode ORDER BY l_linenumber) AS s FROM lineitem WHERE l_orderkey < 1500000 GROUP BY l_orderkey) AS g GROUP BY s HAVING count(*) > 5
;
SELECT n, k FROM (SELECT row_number() OVER (ORDER BY s DESC, k) AS n, k FROM (SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_linenumber) AS a, array_agg(l_shipmode ORDER BY l_linenumber) AS s FROM lineitem WHERE l_orderkey < 1500000 GROUP BY l_orderkey) AS g) AS t WHERE n % 100 = 1
;
SELECT k, a[2], s[-1], a[2:4], 1000 = ANY(a), array_position(s, 'AIR'), array_length(s) FROM (SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_linenumber) AS a, array_agg(l_shipmode ORDER BY l_linenumber) AS s FROM lineitem WHERE l_orderkey % 128 = 1 GROUP BY l_orderkey) AS g
;
-- DuckDB: a || a → list_concat(a, a)
SELECT k, a::VARCHAR[], a::DOUBLE[], s::VARCHAR, a || a FROM (SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_linenumber) AS a, array_agg(l_shipmode ORDER BY l_linenumber) AS s FROM lineitem WHERE l_orderkey % 320 = 1 GROUP BY l_orderkey) AS g
;
SELECT v % 100 AS m, count(*), sum(k), sum(o) FROM (SELECT l_linenumber AS k, array_agg(l_partkey ORDER BY l_orderkey) AS a, array_agg(l_comment ORDER BY l_orderkey) AS s FROM lineitem GROUP BY l_linenumber) AS g, unnest(g.a) WITH ORDINALITY AS u(v, o) GROUP BY m
;
SELECT k, v, o FROM (SELECT l_linenumber AS k, array_agg(l_partkey ORDER BY l_orderkey) AS a, array_agg(l_comment ORDER BY l_orderkey) AS s FROM lineitem GROUP BY l_linenumber) AS g, unnest(g.s) WITH ORDINALITY AS u(v, o) WHERE o % 100 = 1
;
-- DuckDB: 1000 = ANY(a) → list_contains(a, 1000)
SELECT k, a[2], s[-1], a[2:4], 1000 = ANY(a), array_position(s, 'AIR'), array_length(s) FROM (SELECT l_linenumber AS k, array_agg(l_partkey ORDER BY l_orderkey) AS a, array_agg(l_comment ORDER BY l_orderkey) AS s FROM lineitem WHERE l_orderkey % 32 = 1 GROUP BY l_linenumber) AS g
;
-- DuckDB: a || a → list_concat(a, a)
SELECT k, a::VARCHAR[], a::DOUBLE[], s::VARCHAR, a || a FROM (SELECT l_linenumber AS k, array_agg(l_partkey ORDER BY l_orderkey) AS a, array_agg(l_comment ORDER BY l_orderkey) AS s FROM lineitem WHERE l_orderkey % 320 = 1 GROUP BY l_linenumber) AS g
;
SELECT g.k, g.a, o_custkey FROM orders LEFT JOIN (SELECT l_orderkey AS k, array_agg(l_partkey ORDER BY l_linenumber) AS a, array_agg(l_shipmode ORDER BY l_linenumber) AS s FROM lineitem GROUP BY l_orderkey) AS g ON o_custkey = g.k WHERE o_orderkey % 40 = 0
;
SELECT k, v, count(*) FROM (SELECT l_suppkey % 100 AS k, array_agg(DISTINCT l_shipdate) AS a FROM lineitem GROUP BY 1) AS g, unnest(a) AS u(v) GROUP BY k, v
;
SELECT array_length(a), array_length(b), n, count(*) FROM (SELECT l_orderkey, array_agg(DISTINCT l_shipmode) AS a, array_agg(DISTINCT l_suppkey) FILTER (WHERE l_returnflag = 'R') AS b, count(DISTINCT l_suppkey) AS n FROM lineitem WHERE l_orderkey < 1500000 GROUP BY l_orderkey) AS g GROUP BY 1, 2, 3
;
SELECT o_orderpriority, o_orderstatus, count(*), count(DISTINCT v), max(v) FROM (SELECT o_orderpriority, o_orderstatus, array_agg(DISTINCT o_custkey) AS a FROM orders GROUP BY ROLLUP (o_orderpriority, o_orderstatus)) AS g, unnest(a) AS u(v) GROUP BY 1, 2
;
SELECT k, (SELECT count(DISTINCT v) FROM unnest(g.a) AS u(v)), (SELECT max(v) FROM unnest(g.a) AS u(v) WHERE v % 7 = g.k % 7), (SELECT sum(v) FROM unnest(g.q) AS u(v)) FROM (SELECT l_suppkey AS k, array_agg(l_partkey ORDER BY l_orderkey, l_linenumber) AS a, array_agg(l_quantity ORDER BY l_orderkey, l_linenumber) AS q FROM lineitem GROUP BY l_suppkey) AS g
;
SELECT k, (SELECT count(DISTINCT v) FROM unnest(g.a) AS u(v)), (SELECT v FROM unnest(g.a) AS u(v) ORDER BY v DESC LIMIT 1 OFFSET 5) FROM (SELECT l_linenumber AS k, array_agg(l_partkey ORDER BY l_orderkey) AS a FROM lineitem WHERE l_orderkey < 1500000 GROUP BY l_linenumber) AS g
;
SELECT k, (SELECT count(*) FROM unnest(g.a) AS u(v) WHERE v > (SELECT avg(w) FROM unnest(g.a) AS m(w))) FROM (SELECT l_suppkey AS k, array_agg(l_partkey ORDER BY l_orderkey, l_linenumber) AS a, array_agg(l_quantity ORDER BY l_orderkey, l_linenumber) AS q FROM lineitem WHERE l_suppkey < 200 GROUP BY l_suppkey) AS g
;
SELECT g.k, t.v, t.n, t.of FROM (SELECT l_suppkey AS k, array_agg(l_shipmode ORDER BY l_orderkey, l_linenumber) AS a FROM lineitem WHERE l_suppkey < 200 GROUP BY l_suppkey) AS g, LATERAL (SELECT v, count(*) AS n, array_length(g.a) AS of FROM unnest(g.a) AS u(v) GROUP BY v ORDER BY n DESC, v LIMIT 3) AS t
;
SELECT count(*), sum(k) FROM (SELECT l_suppkey AS k, array_agg(l_partkey ORDER BY l_orderkey, l_linenumber) AS a, array_agg(l_quantity ORDER BY l_orderkey, l_linenumber) AS q FROM lineitem GROUP BY l_suppkey) AS g WHERE EXISTS (SELECT * FROM unnest(g.q) WITH ORDINALITY AS u(v, place) WHERE v = 50 AND place < 10) AND k % 100 NOT IN (SELECT v % 100 FROM unnest(g.a[1:40]) AS u(v))
;
SELECT c_custkey, (SELECT count(DISTINCT w) FROM unnest(string_to_array(c_comment, ' ')) AS u(w)), (SELECT string_agg(w, ' ' ORDER BY w) FROM unnest(string_to_array(c_comment, ' ')) AS u(w) WHERE length(w) > 7) FROM customer WHERE c_custkey % 3 = 0
;
SELECT (SELECT count(DISTINCT w) FROM unnest(string_to_array(g.t, ' ')) AS u(w)), (SELECT count(*) FROM unnest(string_to_array(g.t, ' ')) AS u(w) JOIN part ON p_name >= w AND p_name < w || '~' WHERE p_partkey < 100) FROM (SELECT string_agg(c_comment, ' ' ORDER BY c_custkey) AS t FROM customer WHERE c_custkey < 500) AS g
;
SELECT o_orderpriority, s, (SELECT count(*) FROM unnest(g.s) AS u(v) WHERE v < 'M') AS n, count(*) FROM (SELECT o_orderpriority, array_agg(DISTINCT l_shipmode ORDER BY l_shipmode) AS s FROM orders JOIN lineitem ON l_orderkey = o_orderkey WHERE o_orderkey < 1000000 GROUP BY o_orderkey, o_orderpriority) AS g GROUP BY 1, 2, 3
