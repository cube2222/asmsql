-- Text that's put together within a CASE, where something in it can't be calculated for other rows. Such a row must not make the query fail.

SELECT CASE WHEN l_quantity < 50 THEN 'n' || (9223372036854775807 - 49 + CAST(l_quantity AS BIGINT)) ELSE 'most' END AS t, count(*) FROM lineitem GROUP BY 1 ORDER BY 1
;
SELECT CASE WHEN o_orderkey % 2 = 0 THEN 'half: ' || (o_orderkey * 4611686018427387 // 1000000) ELSE 'odd' END AS t, count(*) FROM orders WHERE o_orderkey < 500 GROUP BY 1 ORDER BY 1
