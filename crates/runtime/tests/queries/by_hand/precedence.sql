-- Which operator comes first

SELECT 'a' || 1 + 2, 'a' || 7 % 4, 'a' || 2 * 3 = 'a6', 1 + 1 || 'b' || 3 - 1, 'x' || 'y' LIKE 'xy', -1 || 'c'
;
SELECT s_suppkey, string_agg(a, ',' ORDER BY z, s_suppkey) OVER (PARTITION BY k), count(*) OVER (PARTITION BY k), sum(s_suppkey) OVER (PARTITION BY z) FROM (SELECT s_suppkey, s_nationkey % 3 AS k, left(s_name, 3) || s_suppkey % 10 AS a, n_regionkey AS z FROM supplier JOIN nation ON n_nationkey = s_nationkey WHERE s_suppkey < 200) AS t
;
SELECT l_linestatus, string_agg(l_comment, '|') LIKE '%quickly%', length(string_agg(l_comment, '|')), count(*) FROM lineitem GROUP BY l_linestatus
;
SELECT count(*), sum(length(t)), min(t), max(t) FROM (SELECT o_custkey, string_agg(o_orderkey, '-') AS t FROM orders GROUP BY o_custkey) AS x
;
SELECT k, string_agg(o_orderkey, '+'), string_agg(o_clerk, ''), max(o_totalprice), avg(o_custkey) FROM (SELECT o_custkey % 1000 AS k, * FROM orders WHERE o_orderkey % 50 < 8) AS t GROUP BY k
;
SELECT string_agg(o_orderkey, ',') FROM orders WHERE o_custkey < 3000
;
SELECT s_suppkey, s_name LIKE '%5' = true, true = s_name LIKE '%5', NOT s_name LIKE '%5' = false, s_name ~ '5' || '$' = (s_name LIKE '%5'), s_name LIKE '%5' IS NULL, s_name || 'x' ~ '5x' FROM supplier WHERE s_suppkey < 20
