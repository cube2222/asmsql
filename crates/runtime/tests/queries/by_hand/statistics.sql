-- Quantiles, the most common value, correlations, and approximate counts, which are exact in ours

-- DuckDB: quantile_cont(l_extendedprice, → quantile_cont(l_extendedprice::DOUBLE,
SELECT l_returnflag, l_linestatus, quantile_cont(l_extendedprice, 0.5), quantile_cont(l_extendedprice, 0.25), quantile_disc(l_quantity, [0.1, 0.5, 0.99]), count(*) FROM lineitem GROUP BY l_returnflag, l_linestatus
;
-- How long orders take, for each month: usually, and for the slowest 5% and 1%.
SELECT date_trunc('month', o_orderdate) AS month, median(days), percentile_disc(0.95) WITHIN GROUP (ORDER BY days), percentile_disc([0.5, 0.99]) WITHIN GROUP (ORDER BY days DESC), max(days) FROM (SELECT o_orderdate, l_receiptdate - o_orderdate AS days FROM orders JOIN lineitem ON l_orderkey = o_orderkey) AS t GROUP BY month
;
SELECT o_custkey, quantile_disc(o_orderdate, 0.75), quantile_cont(o_orderdate, 0.75), quantile_disc(o_clerk, 0.3), median(o_shippriority) FROM orders GROUP BY o_custkey
;
SELECT quantile_disc(o_comment, 0.123), quantile_disc(o_orderdate, [0, 0.001, 0.5, 1]), quantile_cont(o_custkey, 0.0625), quantile_disc(o_orderkey, 0.123456) FILTER (WHERE o_orderstatus = 'P') FROM orders
;
-- Of customers with some orders, those where half of them are larger than what's usual.
-- DuckDB: percentile_cont(0.5) WITHIN GROUP (ORDER BY o_totalprice) → percentile_cont(0.5) WITHIN GROUP (ORDER BY o_totalprice::DOUBLE)
-- DuckDB: quantile_cont(o_totalprice, 0.75) → quantile_cont(o_totalprice::DOUBLE, 0.75)
SELECT o_custkey, count(*), percentile_cont(0.5) WITHIN GROUP (ORDER BY o_totalprice) AS usual FROM orders GROUP BY o_custkey HAVING count(*) > 20 AND percentile_cont(0.5) WITHIN GROUP (ORDER BY o_totalprice) > (SELECT quantile_cont(o_totalprice, 0.75) FROM orders)
;
SELECT l_shipinstruct, l_linenumber, quantile_disc(DISTINCT l_suppkey, 0.9), count(DISTINCT l_suppkey), quantile_disc(l_suppkey, 0.9) FROM lineitem GROUP BY ROLLUP (l_shipinstruct, l_linenumber)
;
SELECT n_name, mode(c_mktsegment), mode(o_orderpriority) FILTER (WHERE o_totalprice > 200000), mode(extract(year FROM o_orderdate)), count(DISTINCT c_custkey) FROM customer JOIN nation ON n_nationkey = c_nationkey JOIN orders ON o_custkey = c_custkey GROUP BY n_name
;
-- DuckDB: mode(l_shipmode) → (list_sort(list_transform(map_entries(histogram(l_shipmode)), lambda e: {'n': -(e.value::BIGINT), 'v': e.key}))[1]).v
SELECT l_partkey % 20000 AS p, mode(l_shipmode), count(*) FROM lineitem GROUP BY p
;
SELECT l_shipmode, round(corr(l_extendedprice, l_quantity), 8), round(corr(l_discount, l_quantity), 8), round(regr_slope(l_extendedprice, l_quantity), 6), round(regr_intercept(l_extendedprice, l_quantity), 5), round(regr_r2(l_extendedprice, l_quantity), 8), regr_count(l_extendedprice, l_quantity) FROM lineitem GROUP BY l_shipmode
;
SELECT round(corr(o_totalprice, n), 8), round(covar_pop(o_totalprice, n), 4), round(covar_samp(n, q), 6), round(regr_sxy(n, q), 0) FROM orders JOIN (SELECT l_orderkey, count(*) AS n, sum(l_quantity) AS q FROM lineitem GROUP BY l_orderkey) AS l ON l_orderkey = o_orderkey
;
SELECT o_orderpriority, bit_xor(o_orderkey), bit_or(o_custkey), bit_and(o_orderkey), product(CASE WHEN o_custkey % 1000 = 0 THEN 1.5 END) FROM (SELECT o_orderpriority, o_custkey, o_orderkey FROM orders WHERE o_orderkey < 200000) AS t GROUP BY o_orderpriority
;
-- DuckDB: approx_count_distinct(l_suppkey) → count(DISTINCT l_suppkey)
-- DuckDB: approx_count_distinct(l_comment) → count(DISTINCT l_comment)
SELECT l_shipmode, approx_count_distinct(l_suppkey), approx_count_distinct(l_comment) FROM lineitem GROUP BY l_shipmode
;
SELECT o_custkey, o_orderkey, round(covar_pop(o_totalprice, o_orderkey) OVER (PARTITION BY o_custkey ORDER BY o_orderkey ROWS BETWEEN 9 PRECEDING AND CURRENT ROW) * 0.7310585786300049, 0), bit_xor(o_orderkey) OVER (PARTITION BY o_custkey ORDER BY o_orderkey), quantile_disc(o_orderdate, 0.9) OVER (PARTITION BY o_custkey) FROM orders WHERE o_custkey < 2000
;
-- How often each priority comes, in total and in each year.
SELECT year(o_orderdate) AS y, histogram(o_orderpriority) AS priorities, histogram(o_orderstatus) FILTER (WHERE o_totalprice > 200000) AS expensive, round(entropy(o_orderstatus), 9) AS bits FROM orders GROUP BY ROLLUP (y) ORDER BY y
;
-- The shape of prices and quantities. Some digits are lost if large numbers are subtracted from each other.
SELECT l_returnflag, round(skewness(l_extendedprice), 6) AS skew, round(kurtosis(l_extendedprice), 6) AS tails, round(kurtosis_pop(l_quantity), 6) AS quantity, round(geomean(l_extendedprice), 4) AS usual FROM lineitem GROUP BY l_returnflag
;
SELECT s_nationkey, list_sort(approx_top_k(s_suppkey % 7, 7)) AS all_of_them, len(approx_top_k(s_suppkey % 7, 2)) AS two FROM supplier GROUP BY s_nationkey
