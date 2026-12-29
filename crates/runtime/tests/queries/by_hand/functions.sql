-- Functions of numbers, text and dates, and `LIKE`

SELECT trim(p_comment), ltrim(p_name, 'abc'), rtrim(p_type, 'LNE'), trim(both 'aeiou ' from p_name), replace(p_name, 'a', '<A>'), left(p_name, 5), right(p_name, 7), left(p_name, -3), right(p_name, -4) FROM part WHERE p_partkey < 20000
;
-- DuckDB: rpad(p_container, 4) → rpad(p_container, 4, ' ')
SELECT position('green' in p_name), strpos(p_type, 'STEEL'), lpad(p_brand, 14, '*-'), rpad(p_container, 4), repeat(p_mfgr, p_size % 4), reverse(p_name), concat_ws('|', p_brand, NULL, p_size, p_type), split_part(p_name, ' ', 2), substring(p_name, p_size % 9 + 1, p_size % 5) FROM part WHERE p_partkey < 20000
;
SELECT count(*), sum(greatest(l_quantity, l_discount * 500)), sum(least(l_partkey, l_suppkey, NULL)), sum(mod(l_partkey, 7)), sum(sign(l_partkey - 1000)), min(greatest(l_shipdate, l_commitdate)), sum(round(sqrt(l_partkey), 6)), sum(round(ln(l_partkey), 6)), sum(round(log10(l_partkey), 6)), sum(round(power(l_linenumber, 3), 6)), sum(round(exp(l_discount), 6)::DECIMAL(18, 6)) FROM lineitem
;
SELECT split_part(p_name, ' ', 1) AS w, count(*), max(replace(p_type, 'STEEL', 'x')) FROM part GROUP BY w ORDER BY count(*) DESC, w FETCH FIRST 10 ROWS ONLY
;
SELECT trim(replace(c_phone, '-', ' ')) AS t, sum(o_totalprice) FROM orders JOIN customer ON c_custkey = o_custkey WHERE right(c_name, 2) = '77' GROUP BY t
;
SELECT left(s_name, 12) AS k, u.w, count(*) FROM (SELECT ps_suppkey AS s, left(ps_comment, 3) AS w FROM partsupp UNION ALL SELECT l_suppkey, reverse(l_shipmode) FROM lineitem) AS u JOIN supplier ON s_suppkey = u.s WHERE position('a' in u.w) > 0 GROUP BY k, u.w
;
SELECT n_name, x, r FROM (SELECT n_name, lpad(s_name, 20, '.') AS x, rank() OVER (PARTITION BY left(n_name, 1) ORDER BY reverse(s_phone), s_suppkey) AS r FROM supplier JOIN nation ON n_nationkey = s_nationkey) AS t WHERE r <= 5
;
SELECT a.p_partkey, b.p_partkey FROM part AS a JOIN part AS b ON split_part(a.p_name, ' ', 1) = split_part(b.p_name, ' ', 5) AND a.p_size = b.p_size AND a.p_brand = replace(b.p_brand, '#1', '#2') WHERE a.p_partkey < 3000
;
SELECT upper('n' || (o_orderkey * 2)) FROM orders ORDER BY o_orderkey OFFSET 5 ROWS FETCH NEXT 7 ROWS ONLY
;
WITH RECURSIVE t AS (SELECT n_name AS a, repeat('ab', n_nationkey) AS b FROM nation) SELECT a, b, length(b), concat_ws(', ', a, nullif(b, ''), 'x') FROM t
;
SELECT strpos('äöüß€', '€'), left('äöüß€', 2), right('äöüß€', 2), reverse('äöüß€'), lpad('ß', 3, 'ä€'), replace('ääa', 'ä', 'ö'), trim('  ä  '), substring('äöüß€', 3, 2), split_part('a,b,,c', ',', 3), split_part('a,b,,c', ',', -1), repeat('€', 3), 2 ^ 10, power(2, 0.5), sqrt(2), greatest('a', 'B', 'ä'), least(1.5, 2)
;
SELECT (SELECT string FROM (SELECT left(c_comment, 10) AS string FROM customer WHERE c_nationkey = n_nationkey ORDER BY c_custkey FETCH FIRST ROW ONLY) AS q) FROM nation
;
SELECT position('green' in p_name), strpos(p_type, 'STEEL'), lpad(p_brand, 14, '*-'), rpad(p_container, 4, ' '), repeat(p_mfgr, p_size % 4), reverse(p_name), concat_ws('|', p_brand, NULL, p_size, p_type), split_part(p_name, ' ', 2), substring(p_name, p_size % 9 + 1, p_size % 5) FROM part WHERE p_partkey < 20000
;
-- DuckDB: btrim('--a-', '-') → trim('--a-', '-')
SELECT trim(leading 'x' from 'xxaxx'), trim(trailing from ' a '), btrim('--a-', '-'), initcap2 FROM (SELECT upper(left('hello wORLD', 1)) AS initcap2) AS t
;
SELECT count(*), sum(length(t)), min(t), max(t) FROM (SELECT concat_ws(p_type, p_brand, p_name, NULLIF(p_size, 7)) AS t FROM part) AS x
;
SELECT p_size, count(*), min(repeat(p_brand, p_size - 20)), max(replace(p_name, split_part(p_name, ' ', 2), p_brand)) FROM part GROUP BY p_size
;
SELECT count(*) FROM lineitem WHERE position(l_shipmode in l_comment) > 0 OR replace(l_comment, 'e', '') LIKE '%quickly%' OR trim(l_shipinstruct) = 'NONE' AND left(l_comment, l_linenumber) = right(l_shipmode, 1)
;
SELECT round(power(o_totalprice, 0.3), 8), round(ln(o_totalprice) * exp(-o_custkey / 100000), 8), round(sqrt(o_custkey) ^ 2, 6) FROM orders WHERE o_orderkey < 100000
;
SELECT count(*) FROM (SELECT p_name AS n, row_number() OVER (PARTITION BY p_partkey % 7 ORDER BY sum(p_retailprice) DESC, p_partkey) AS r FROM part GROUP BY p_partkey, p_name) WHERE r <= 5 AND upper(n) LIKE 'A%'
;
SELECT n, r FROM (SELECT p_name AS n, row_number() OVER (PARTITION BY p_brand ORDER BY p_retailprice DESC, p_partkey) AS r FROM part) WHERE r <= 50 AND replace(n, 'a', 'b') || r LIKE 'b%1' ORDER BY n, r
;
SELECT upper(t), count(*) FROM (SELECT p_type AS t, rank() OVER (PARTITION BY p_brand ORDER BY count(*) DESC, p_type) AS r FROM part GROUP BY p_brand, p_type) WHERE r <= 3 AND lower(t) <> 'x' GROUP BY upper(t) ORDER BY 1
;
SELECT count(*) FROM part WHERE p_name LIKE '%' || 'green' || '%' AND p_type NOT LIKE ('%' || 'BRASS')
;
SELECT count(*), max(date_trunc('mo' || 'nth', o_orderdate)) FROM orders WHERE regexp_matches(o_clerk, '0' || '7$')
;
SELECT count(TRY_CAST(o_orderkey * 1000 AS INTEGER)), sum(TRY_CAST(o_orderkey * 1000 AS INTEGER)), max(TRY_CAST(o_totalprice AS DECIMAL(6, 1))), count(TRY_CAST(o_totalprice::DOUBLE * 1e5 AS INTEGER)) FROM orders
;
SELECT TRY_CAST(l_extendedprice * 10 AS DECIMAL(6, 2)) AS price, count(*), min(l_orderkey) FROM lineitem WHERE TRY_CAST(l_orderkey * 500 AS INTEGER) % 1000 = 0 AND l_quantity < 3 GROUP BY price
;
SELECT count(*), sum(o_custkey) FROM orders WHERE o_custkey = 1 OR o_clerk = 'Clerk#000000951' OR o_clerk = 'Clerk#000000007' OR o_clerk = 'Clerk#000000124' OR o_orderkey % 1000 = 5 OR o_comment = 'nothing'
;
SELECT translate(c_phone, '-0123', ' abc') AS phone, count(*), min(translate(c_name, 'Cr#0', 'K')), sum(length(translate(c_comment, 'aeiou ', ''))) FROM customer GROUP BY phone ORDER BY phone LIMIT 20
;
SELECT chr(ascii(p_name) - 32) || substring(p_name, 2) AS n, sha256(p_name), overlay(p_type PLACING p_brand FROM 3 FOR p_size % 5), bit_length(p_comment) FROM part WHERE p_partkey % 100 = 7
;
SELECT left(sha256(o_orderkey::VARCHAR || E'\t' || o_comment), 2) AS digits, count(*), max(o_totalprice) FROM orders GROUP BY digits
;
SELECT p_brand, count(*), string_agg(DISTINCT chr(p_size + 64), $$'$$ ORDER BY chr(p_size + 64)) FROM part WHERE p_type SIMILAR TO '(STANDARD|SMALL) [A-Z]+ (TIN|BRASS)' GROUP BY p_brand
;
-- The distance between two points on earth, as many people calculate it.
SELECT round(2 * 6371 * asin(sqrt(sin(radians(a.lat - b.lat) / 2) ^ 2 + cos(radians(a.lat)) * cos(radians(b.lat)) * sin(radians(a.lon - b.lon) / 2) ^ 2)), 6) AS km, count(*)
FROM (SELECT c_custkey % 180 - 90 AS lat, c_nationkey * 14.4 - 180 AS lon FROM customer WHERE c_custkey <= 200) a, (SELECT s_suppkey % 90 AS lat, s_nationkey * 7.2 AS lon FROM supplier WHERE s_suppkey <= 50) b GROUP BY km
;
SELECT o_custkey % 1000 AS k, round(sum(sin(o_totalprice)), 6), round(max(tan(o_orderkey)), 4), round(avg(atan2(o_totalprice, o_custkey)), 10), round(min(cosh(o_custkey / 100000)), 10), round(sum(cbrt(-o_totalprice)), 6), round(min(log2(o_orderkey)), 10) FROM orders GROUP BY k
;
SELECT gcd(l_partkey, l_suppkey) AS g, count(*), max(lcm(l_partkey, l_quantity::INTEGER)), sum(gcd(l_orderkey, 5040)) FROM lineitem GROUP BY g
;
SELECT levenshtein(p_name, p_type) AS d, count(*), min(p_partkey) FROM part WHERE p_partkey < 20000 GROUP BY d
;
SELECT count(*), sum(array_length(regexp_split_to_array(o_comment, '[^a-z]+'))), max(regexp_split_to_array(o_comment, '\s+')) FROM orders
;
-- DuckDB: to_base64(c_address) → to_base64(c_address::BLOB)
-- DuckDB: to_base64(c_comment) → to_base64(c_comment::BLOB)
SELECT max(to_base64(c_address)), min(to_base64(c_comment)), count(*) FILTER (WHERE c_name ^@ 'Customer#00001' AND (c_nationkey, c_custkey % 3) IN ((1, 2), (7, 0))) FROM customer
;
SELECT count(*), sum(l_orderkey), bool_and(r >= 0 AND r < 1), count(DISTINCT r) FROM (SELECT l_orderkey, random() AS r FROM lineitem WHERE random() >= 0)
;
WITH q AS (SELECT o_orderkey, o_totalprice, random() AS r FROM orders WHERE o_orderpriority = '1-URGENT') SELECT count(*), sum(a.o_totalprice) FROM q AS a JOIN q AS b ON a.o_orderkey = b.o_orderkey AND a.r = b.r
;
SELECT n_name, count(*), count(DISTINCT id), max(length(id)) FROM (SELECT n_name, uuid()::TEXT AS id FROM nation JOIN customer ON c_nationkey = n_nationkey) GROUP BY n_name
;
SELECT count(*), max(n) FROM (SELECT row_number() OVER (PARTITION BY s_nationkey ORDER BY x) AS n FROM (SELECT s_nationkey, random() AS x FROM supplier))
;
SELECT count(*), min(p_size) >= 1 FROM (SELECT p_size FROM part ORDER BY random() LIMIT 100)
;
SELECT count(*), count(s) FROM (SELECT o_orderkey, (SELECT l_linenumber FROM lineitem WHERE l_orderkey = o_orderkey ORDER BY random() LIMIT 1) AS s FROM orders WHERE o_orderkey < 1000)
;
SELECT count(*) FROM (SELECT * FROM region CROSS JOIN nation TABLESAMPLE 100%)
