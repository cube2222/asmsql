-- `LIKE` with patterns that are calculated, and `~`

-- The number of a customer is at the end of the name, and the country is at the start of the phone number.
SELECT count(*), count(*) FILTER (WHERE c_name LIKE '%' || c_custkey), count(*) FILTER (WHERE c_phone LIKE (c_nationkey + 10) || '-%'), count(*) FILTER (WHERE c_phone LIKE '%-' || c_nationkey || '%-%') FROM customer
;
SELECT o_orderkey, o_clerk, o_custkey FROM orders WHERE o_clerk LIKE '%0' || o_custkey % 1000 AND o_orderkey < 200000 ORDER BY o_orderkey LIMIT 50
;
SELECT o_orderpriority, count(*) FROM orders WHERE CAST(o_orderdate AS VARCHAR) LIKE '199' || left(o_orderpriority, 1) || '-%' GROUP BY o_orderpriority
;
-- The same words in two columns.
SELECT count(*), min(p_partkey), max(p_name) FROM part WHERE p_comment LIKE '%' || left(split_part(p_name, ' ', 1), 3) || '%'
;
SELECT p_container, count(*) FROM part WHERE p_name LIKE '%' || lower(left(p_container, 1)) || '% %' || right(p_name, 1) || p_name || '%' OR p_name LIKE left(p_name, 2) || '%' || lower(left(p_type, 1)) || '%' || right(p_name, 3) GROUP BY p_container
;
-- Texts that have the name of another table in them.
SELECT n_name, count(*), min(s_suppkey) FROM supplier JOIN nation ON s_comment ILIKE '%' || left(n_name, 3) || '%' GROUP BY n_name
;
SELECT n_name, count(s_suppkey) FROM nation LEFT JOIN supplier ON s_name LIKE '%' || n_name || '%' OR s_name LIKE '%' || n_nationkey || '%' || n_nationkey GROUP BY n_name
;
SELECT r_name, count(c_custkey), min(c_comment) FROM region LEFT JOIN customer ON c_comment LIKE '%' || lower(left(r_name, 4)) || '%' AND c_nationkey < 5 GROUP BY r_name
;
SELECT count(*), min(s_name) FROM supplier WHERE NOT EXISTS (SELECT * FROM nation WHERE s_comment ILIKE '%' || left(n_name, 4) || '%')
;
SELECT count(*), sum(p_size) FROM part WHERE EXISTS (SELECT * FROM region WHERE p_name LIKE '%' || lower(left(r_name, 2)) || '%' || lower(right(r_name, 1)) AND r_regionkey <> p_size)
;
SELECT n_name, (SELECT count(*) FROM supplier WHERE s_address LIKE left(n_name, 1) || '%' || lower(right(n_name, 1))) FROM nation
;
-- The same if larger tables are joined before or after that, so that each pair would be compared many times.
SELECT n_name, count(*), count(c_custkey), max(o_totalprice) FROM nation LEFT JOIN customer ON c_comment LIKE '%' || lower(left(n_name, 3)) || '%' LEFT JOIN orders ON o_custkey % 25 = n_nationkey AND o_orderkey < 800000 GROUP BY n_name
;
SELECT n_name, count(*), count(c_custkey), sum(o_totalprice) FROM nation JOIN orders ON o_custkey % 25 = n_nationkey LEFT JOIN customer ON c_name || n_name LIKE '%99%99%I%A%' WHERE o_orderkey < 4000 GROUP BY n_name
;
SELECT r_name, count(*), min(c_name), max(s_name) FROM region JOIN nation ON n_regionkey = r_regionkey JOIN customer ON c_comment LIKE '%' || lower(left(n_name, 3)) || '%' JOIN supplier ON s_nationkey = n_nationkey GROUP BY r_name
;
SELECT count(*), count(n_name), count(c_name) FROM orders LEFT JOIN (SELECT n_nationkey, n_name, c_name FROM nation LEFT JOIN customer ON strpos(c_comment, lower(left(n_name, 3))) > 0) AS t ON o_custkey % 25 = n_nationkey
;
SELECT s_name, (SELECT max(c_name) FROM customer WHERE c_comment LIKE '%' || lower(left(n_name, 3)) || '%') FROM supplier JOIN nation ON s_nationkey = n_nationkey WHERE s_suppkey < 100
;
-- The value of a subquery.
SELECT count(*), max(p_name) FROM part WHERE p_name LIKE (SELECT split_part(min(p_name), ' ', 1) FROM part) || '%' OR p_name LIKE '%' || (SELECT split_part(max(p_name), ' ', 2) FROM part WHERE p_size = 7) || '%'
;
SELECT c_mktsegment, count(*), string_agg(DISTINCT left(c_name, 9), ',') LIKE '%' || left(min(c_name), 5) || '%', max(c_comment) LIKE '%' || c_mktsegment || '%' FROM customer GROUP BY c_mktsegment HAVING min(c_name) LIKE '%' || min(c_custkey) || '%'
;
SELECT s_suppkey, CASE WHEN s_address LIKE '%' || s_nationkey || '%' THEN 'number' WHEN s_address ILIKE '%' || left(s_comment, 2) || '%' THEN 'start of the comment' ELSE NULL END FROM supplier WHERE s_suppkey < 300
;
-- Some of the patterns have wildcards in them.
SELECT pattern, count(*), min(p_partkey) FROM (VALUES ('%almond%'), ('almond%'), ('%_lmond'), ('red'), ('a_mond %'), ('% %e% %b_ue'), ('%'), (''), (NULL)) AS patterns(pattern) JOIN part ON p_name LIKE pattern GROUP BY pattern
;
SELECT pattern, count(*), min(p_partkey) FROM (VALUES ('STEEL'), ('s_eel'), ('St%l'), ('brushed%tin'), (NULL)) AS patterns(pattern) LEFT JOIN part ON p_type ILIKE '%' || pattern AND p_size > 10 GROUP BY pattern
;
-- Paths that never come to the same place twice.
WITH RECURSIVE neighbors AS (SELECT a.n_nationkey AS a, b.n_nationkey AS b FROM nation AS a JOIN nation AS b ON a.n_regionkey = b.n_regionkey AND a.n_nationkey <> b.n_nationkey), r(id, path, steps) AS (SELECT 3, ',3,', 0 UNION ALL SELECT b, path || b || ',', steps + 1 FROM r JOIN neighbors ON a = id WHERE path NOT LIKE '%,' || b || ',%') SELECT steps, count(*), min(path), max(path) FROM r GROUP BY steps
;
WITH RECURSIVE r(word, rest) AS (SELECT n_name, n_name FROM nation UNION ALL SELECT word, substring(rest, 2) FROM r WHERE length(rest) > 1) SELECT rest, count(*) FROM r WHERE word NOT LIKE rest || '%' AND word LIKE '%' || rest AND word LIKE '%' || left(rest, 1) || '%' || left(rest, 1) || '%' GROUP BY rest
;
-- Regular expressions, and other ways to say the same.
SELECT count(*) FILTER (WHERE p_name ~ '^(red|blue) '), count(*) FILTER (WHERE p_type !~ 'STEEL$'), count(*) FILTER (WHERE p_type ~* 'polished.*(tin|steel)'), count(*) FILTER (WHERE p_type !~* '^standard'), count(*) FILTER (WHERE p_name ~ '^almond'), count(*) FILTER (WHERE p_brand ~ '^Brand#12$') FROM part
;
SELECT p_brand, count(*) FROM part WHERE p_name ~ 'lace' = (p_size > 25) AND p_type LIKE '%TIN' = false GROUP BY p_brand
;
SELECT count(*) FILTER (WHERE contains(p_name, lower(left(p_type, 1)))), count(*) FILTER (WHERE starts_with(p_name, lower(left(p_type, 1)))), count(*) FILTER (WHERE ends_with(p_name, right(p_comment, 1))), count(*) FILTER (WHERE prefix(p_type, 'SMALL')), count(*) FILTER (WHERE suffix(p_type, 'TIN')), count(*) FILTER (WHERE contains(p_brand, p_size || '')) FROM part
;
-- Regular expressions that are calculated.
SELECT count(*) FILTER (WHERE p_name ~ ('^' || lower(left(p_type, 1)) || '.* ' || lower(right(p_type, 1)))), count(*) FILTER (WHERE p_type !~* split_part(p_name, ' ', 1)), count(*) FILTER (WHERE p_comment ~ ('(^| )' || left(p_name, 2) || '[a-z]+' || right(p_name, 1) || '( |$)')) FROM part
;
SELECT pattern, count(p_partkey), min(p_name), max(regexp_extract(p_name, pattern)), max(regexp_replace(p_name, pattern, '<\0>', 'g')) FROM (VALUES ('^(red|blue) '), ('l[ae]ce'), ('[^a-y ]'), ('a.*b.*c.*d'), (' .{3,4} '), (NULL)) AS patterns(pattern) LEFT JOIN part ON p_name ~ pattern GROUP BY pattern
;
SELECT n_name, count(*), max(regexp_replace(s_address, '[' || lower(n_name) || ']+', '-', 'g')) FROM supplier JOIN nation ON s_nationkey = n_nationkey WHERE regexp_matches(s_address, '^[' || n_name || ']', 'i') GROUP BY n_name
;
SELECT o_orderpriority, count(*) FROM orders WHERE o_clerk ~ (o_custkey % 1000 || '$') AND o_comment ~ (SELECT string_agg(lower(left(r_name, 3)), '|' ORDER BY r_name) FROM region) GROUP BY o_orderpriority
