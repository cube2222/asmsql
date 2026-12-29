"""Questions about clauses, joins, subqueries and names for `differences.py`: written ones, all combinations of some parts, and random queries, also wrong ones."""
import itertools, random

TABLES = "WITH t(a, b, c) AS (VALUES (1, 'a', 10.5), (2, 'b', 20.0), (2, 'c', NULL), (NULL, 'd', 1.25)), u(a, d) AS (VALUES (1, 'x'), (2, 'y'), (3, 'z'), (NULL, 'n'))"


def on_tables(*queries):
    """About `t` and `u`. One that starts with another name from `WITH` has it after these."""
    return [TABLES + ("," + query[4:] if query.startswith("WITH ") else " " + query) for query in queries]


WRITTEN = {
    "names": on_tables(
        "SELECT a FROM t, u", "SELECT t.a FROM t, u ORDER BY a", "SELECT a FROM t JOIN u USING (a)", "SELECT t.a, u.a, a FROM t FULL JOIN u USING (a) ORDER BY d, b", "SELECT a FROM t JOIN u ON t.a = u.a", "SELECT a FROM t NATURAL JOIN u ORDER BY 1",
        "SELECT t.a FROM t AS x", "SELECT x.a FROM t AS x ORDER BY x.a", "SELECT t.* FROM t AS x", "SELECT x.* FROM t AS x ORDER BY b", "SELECT A, B FROM T ORDER BY B", "SELECT \"a\" FROM t ORDER BY 1", "SELECT \"A\" FROM t", "SELECT a AS \"A\", a AS \"a\" FROM t ORDER BY b",
        "SELECT \"A\" FROM (SELECT a AS \"A\" FROM t) s ORDER BY 1", "SELECT a FROM (SELECT a AS \"A\" FROM t) s", "SELECT a AS x, x + 1 FROM t", "SELECT a AS b FROM t ORDER BY b", "SELECT a AS b FROM t ORDER BY b || 'x'", "SELECT a AS x FROM t WHERE x > 1", "SELECT a AS x, count(*) FROM t GROUP BY x ORDER BY x",
        "SELECT b AS a, count(*) FROM t GROUP BY a", "SELECT a AS b, count(*) FROM t GROUP BY b ORDER BY 1", "SELECT a % 2 AS a, count(*) FROM t GROUP BY a ORDER BY 1", "SELECT a AS x, count(*) FROM t GROUP BY a HAVING x > 1", "SELECT count(*) AS n FROM t HAVING n > 1", "SELECT s.a FROM (SELECT a FROM t) AS s(z)", "SELECT s.z FROM (SELECT a, b FROM t) AS s(z) ORDER BY b",
        "SELECT z, b FROM t AS s(z) ORDER BY b", "SELECT s.x FROM t AS s(x, y, z, w)", "SELECT t.nothing FROM t", "SELECT nothing FROM t", "SELECT nothing.a FROM t", "SELECT a FROM nothing", "SELECT * FROM t, t", "SELECT 1 FROM t, t", "SELECT * FROM t AS x, u AS x", "SELECT 1 FROM t x JOIN u x ON true",
        "SELECT a, a FROM t ORDER BY a, b", "SELECT a FROM (SELECT a, a FROM t) s", "SELECT 1 FROM (SELECT a, a FROM t) s", "SELECT * FROM (SELECT a, b AS a FROM t) s", "SELECT x.a, y.a FROM t x, t y WHERE x.a = y.a ORDER BY 1, 2", "SELECT * FROM t x JOIN t y USING (a) ORDER BY 1, 2, 4", "SELECT x.b, y.b FROM t x JOIN t y USING (a, c) ORDER BY 1",
        "SELECT count(*) FROM t x JOIN t y USING (a) JOIN u USING (a)", "SELECT a FROM t x JOIN t y ON x.a = y.a JOIN u USING (a)", "SELECT a FROM t JOIN u USING (b)", "SELECT a FROM t JOIN u USING (nothing)", "SELECT u.d FROM t WHERE EXISTS (SELECT 1 FROM u)", "SELECT (SELECT a) FROM t ORDER BY 1", "SELECT (SELECT t.a FROM u LIMIT 1) FROM t ORDER BY 1",
        "SELECT b FROM t WHERE a = (SELECT a FROM u WHERE d = 'x')", "SELECT b FROM t WHERE EXISTS (SELECT 1 FROM u WHERE a = 1) ORDER BY b", "SELECT b FROM t WHERE EXISTS (SELECT 1 FROM u WHERE a = t.a) ORDER BY b", "SELECT b FROM t WHERE a IN (SELECT b FROM u)", "SELECT count(*) FROM t WHERE a IN (SELECT a FROM u WHERE c > 5)",
        "SELECT * FROM t s WHERE s.a = 1", "SELECT t FROM t WHERE a = 1", "SELECT count(t) FROM t", "SELECT t.a.b FROM t", "SELECT * FROM t WHERE t.a = 1 AND T.B = 'a'", "SELECT a b FROM t ORDER BY b", "SELECT a \"from\" FROM t ORDER BY 1", "SELECT a AS from FROM t", "SELECT a AS select FROM t", "SELECT a AS value, b AS name, c AS type FROM t ORDER BY 2",
        "SELECT a AS date, b AS time, c AS year FROM t ORDER BY 2", "SELECT a value, b name FROM t ORDER BY 2", "SELECT sum(a) sum, count(*) count, max(b) max FROM t", "SELECT a AS \"x y\", b AS \"q\"\"r\" FROM t ORDER BY 2", "SELECT a AS \"\" FROM t", "SELECT a AS 'x' FROM t", "SELECT \"b\" FROM t WHERE \"a\" = 1", "SELECT b FROM t WHERE b = \"a\"",
    ) + [
        "SELECT 1 AS a, 2 AS A", "SELECT 1 AS żółć", "SELECT 1 AS _x, 2 AS x1, 3 AS x$1", "SELECT 1 AS 1x", "SELECT x FROM (SELECT 1 AS X) q", "SELECT X FROM (SELECT 1 AS x) q", "SELECT \"X\" FROM (SELECT 1 AS X) q", "SELECT q.\"x\", Q.X FROM (SELECT 1 AS x) q", "SELECT 1 a, 2 b, 3 c", "SELECT 1 one two", "SELECT count(*), sum(1)",
        "SELECT abs(1), upper('a')", "SELECT coalesce(1, 2)", "SELECT CAST(1 AS BIGINT)", "SELECT 1::BIGINT", "SELECT CASE WHEN true THEN 1 END", "SELECT (SELECT 1 AS x)", "SELECT (1)", "SELECT -x FROM (SELECT 1 AS x) q", "SELECT (x) FROM (SELECT 1 AS x) q", "SELECT q.x FROM (SELECT 1 AS x) q", "SELECT x::TEXT FROM (SELECT 1 AS x) q", "SELECT CAST(x AS TEXT) FROM (SELECT 1 AS x) q",
        "SELECT x AS \"y\" FROM (SELECT 1 AS x) q", "SELECT EXISTS (SELECT 1)", "SELECT date '2024-01-01'", "SELECT current_date IS NULL", "SELECT now() IS NULL", "SELECT max(x) FROM (SELECT 1 AS x) q", "SELECT row_number() OVER ()", "SELECT x, y FROM (VALUES (1, 2)) v(x, y)", "SELECT * FROM (VALUES (1, 2)) v", "SELECT * FROM (VALUES (1, 2)) v(x)", "VALUES (1, 2)",
        "SELECT * FROM (SELECT 1 AS x, 2 AS y) q, (SELECT 3 AS x) p", "SELECT * FROM (SELECT 1 AS \"A b\") q", "SELECT extract(year FROM DATE '2024-01-01')", "SELECT 1 UNION SELECT 2 AS x ORDER BY 1", "SELECT 1 AS x UNION ALL SELECT 2 AS y ORDER BY x", "SELECT 1 AS x UNION ALL SELECT 2 AS y ORDER BY y", "SELECT * FROM (SELECT 1 AS x UNION SELECT 2 AS y) q ORDER BY x",
    ],
    "with": on_tables(
        "WITH t AS (SELECT 5 AS a) SELECT * FROM t", "SELECT * FROM (WITH t AS (SELECT 5 AS a) SELECT * FROM t) q", "SELECT * FROM (WITH t AS (SELECT a + 1 AS a FROM t WHERE a = 1) SELECT * FROM t) q", "SELECT (WITH t AS (SELECT 5 AS a) SELECT a FROM t), count(*) FROM t", "SELECT * FROM (WITH x AS (SELECT 1 AS z) SELECT * FROM x) q, x",
        "WITH x AS (SELECT * FROM t), y AS (SELECT * FROM x WHERE a = 1) SELECT * FROM y", "WITH y AS (SELECT * FROM x), x AS (SELECT 1) SELECT * FROM y", "WITH x AS (SELECT 1 AS a), x AS (SELECT 2 AS a) SELECT * FROM x", "WITH x AS (SELECT nothing FROM t) SELECT 1", "WITH x(p, q) AS (SELECT a, b FROM t) SELECT p, q FROM x ORDER BY q", "WITH x(p) AS (SELECT a, b FROM t) SELECT p, b FROM x ORDER BY b",
        "WITH x(p, q, r) AS (SELECT a, b FROM t) SELECT * FROM x", "WITH x AS (SELECT a FROM t ORDER BY b LIMIT 1) SELECT * FROM x", "WITH x AS MATERIALIZED (SELECT 1 AS a) SELECT * FROM x", "WITH x AS NOT MATERIALIZED (SELECT 1 AS a) SELECT * FROM x", "WITH x AS (SELECT 1 AS a) SELECT x.a, y.a FROM x, x AS y", "WITH X AS (SELECT 1 AS a) SELECT * FROM x",
        "WITH \"X\" AS (SELECT 1 AS a) SELECT * FROM X", "WITH x AS (SELECT 1 AS a) SELECT * FROM t WHERE a IN (SELECT a FROM x)", "WITH x AS (SELECT 1 AS a) SELECT * FROM x UNION ALL SELECT a FROM x", "WITH x AS (VALUES (1, 2)) SELECT * FROM x", "WITH x(p, q) AS (VALUES (1, 2)) SELECT q FROM x", "WITH x AS (SELECT 1 AS a) (SELECT * FROM x) ORDER BY 1", "WITH x AS () SELECT 1", "WITH x AS (SELECT 1) SELECT * FROM x WHERE",
        "WITH x AS (WITH y AS (SELECT 1 AS a) SELECT * FROM y) SELECT * FROM x", "WITH x AS (WITH y AS (SELECT 1 AS a) SELECT * FROM y) SELECT * FROM y", "WITH t AS (SELECT * FROM t) SELECT count(*) FROM t", "WITH u AS (SELECT * FROM t) SELECT count(*) FROM u JOIN t USING (a)",
    ) + [
        "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT * FROM r ORDER BY n", "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT * FROM r", "WITH RECURSIVE r AS (SELECT 1 AS n) SELECT * FROM r", "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT 1 FROM r) SELECT * FROM r",
        "WITH RECURSIVE r(n, s) AS (SELECT 1, 'a' UNION ALL SELECT n + 1, s || 'b' FROM r WHERE n < 3) SELECT s FROM r ORDER BY n", "WITH RECURSIVE r AS (SELECT n + 1 AS n FROM r) SELECT * FROM r", "WITH RECURSIVE a AS (SELECT 1 AS n), b AS (SELECT n FROM a UNION ALL SELECT n + 1 FROM b WHERE n < 3) SELECT sum(n) FROM b", "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n, 2 FROM r) SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT n FROM r WHERE n > 1 ORDER BY n DESC LIMIT 2", "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT x.n + 1 FROM r AS x WHERE x.n < 3) SELECT max(n) FROM r", "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL (SELECT n + 1 FROM r WHERE n < 3)) SELECT count(*) FROM r",
    ],
    "order": on_tables(
        "SELECT a, b FROM t ORDER BY 3", "SELECT a, b FROM t ORDER BY 0", "SELECT a, b FROM t ORDER BY 2, 1", "SELECT a, b FROM t ORDER BY -1, b", "SELECT b FROM t ORDER BY 1 + 0, b", "SELECT b FROM t ORDER BY 'x', b", "SELECT b FROM t ORDER BY NULL, b", "SELECT b FROM t ORDER BY 1.5", "SELECT b FROM t ORDER BY a, b DESC", "SELECT b FROM t ORDER BY c + a, b",
        "SELECT b FROM t ORDER BY t.b", "SELECT b AS x FROM t ORDER BY t.b", "SELECT b AS x FROM t ORDER BY x || 'a'", "SELECT b AS a FROM t ORDER BY a", "SELECT b AS a FROM t ORDER BY t.a, 1", "SELECT * FROM t ORDER BY b DESC", "SELECT t.* FROM t ORDER BY t.c, b", "SELECT * FROM t ORDER BY 2", "SELECT DISTINCT a FROM t ORDER BY b", "SELECT DISTINCT a FROM t ORDER BY a + 1",
        "SELECT DISTINCT a, b FROM t ORDER BY b", "SELECT DISTINCT a + 1 AS x FROM t ORDER BY x", "SELECT DISTINCT a + 1 FROM t ORDER BY a + 1", "SELECT a, count(*) FROM t GROUP BY a ORDER BY count(*), a", "SELECT a FROM t GROUP BY a ORDER BY count(*) DESC, a", "SELECT a FROM t GROUP BY a ORDER BY b", "SELECT a FROM t GROUP BY a ORDER BY sum(c), a", "SELECT count(*) FROM t ORDER BY a",
        "SELECT count(*) FROM t ORDER BY 1", "SELECT count(*) FROM t ORDER BY count(*)", "SELECT a FROM t UNION SELECT a FROM u ORDER BY a", "SELECT a FROM t UNION SELECT a FROM u ORDER BY a + 1", "SELECT a FROM t UNION SELECT a FROM u ORDER BY t.a", "SELECT a AS x FROM t UNION SELECT a FROM u ORDER BY x", "SELECT a FROM t UNION SELECT a AS x FROM u ORDER BY x", "SELECT a FROM t ORDER BY a UNION SELECT a FROM u",
        "(SELECT a FROM t ORDER BY a LIMIT 1) UNION ALL (SELECT a FROM u ORDER BY a DESC NULLS LAST LIMIT 1) ORDER BY 1", "SELECT a FROM t LIMIT 1 UNION SELECT 1", "SELECT b FROM t ORDER BY b LIMIT 2 OFFSET 1", "SELECT b FROM t ORDER BY b OFFSET 1 LIMIT 2", "SELECT b FROM t ORDER BY b OFFSET 3", "SELECT b FROM t ORDER BY b OFFSET 10", "SELECT b FROM t ORDER BY b LIMIT 0",
        "SELECT b FROM t ORDER BY b LIMIT NULL", "SELECT b FROM t ORDER BY b LIMIT -1", "SELECT b FROM t ORDER BY b OFFSET -1", "SELECT b FROM t ORDER BY b LIMIT a", "SELECT b FROM t ORDER BY b LIMIT (SELECT 2)", "SELECT b FROM t ORDER BY b LIMIT 1 LIMIT 2", "SELECT b FROM t ORDER BY b FETCH FIRST 2 ROWS ONLY", "SELECT b FROM t ORDER BY b FETCH FIRST ROW ONLY", "SELECT b FROM t ORDER BY b OFFSET 1 ROW FETCH NEXT 2 ROWS ONLY",
        "SELECT b FROM t ORDER BY b FETCH FIRST 2 ROWS ONLY OFFSET 1", "SELECT a FROM t ORDER BY a FETCH FIRST 2 ROWS WITH TIES", "SELECT b FROM t ORDER BY a USING <, b", "SELECT b FROM t ORDER BY a ASC NULLS FIRST, b", "SELECT b FROM t ORDER BY a DESC NULLS LAST, b", "SELECT b FROM t ORDER BY a ASC NULLS LAST, b", "SELECT b FROM t ORDER BY a NULLS, b", "SELECT b FROM t ORDER BY", "SELECT b FROM t ORDER BY b,", "SELECT b FROM t ORDER BY (b)",
        "SELECT b FROM t ORDER BY (SELECT 1), b", "SELECT b FROM t ORDER BY (SELECT max(d) FROM u WHERE u.a = t.a) DESC NULLS LAST, b", "SELECT b FROM t ORDER BY a IS NULL, b DESC", "SELECT b FROM t ORDER BY CASE WHEN a = 2 THEN 0 ELSE 1 END, b", "SELECT b FROM t ORDER BY row_number() OVER (ORDER BY b DESC)", "SELECT b FROM t ORDER BY b COLLATE \"C\"", "SELECT x.b FROM t x ORDER BY x.b DESC", "SELECT b, a AS c FROM t ORDER BY c, b",
        "SELECT * FROM (SELECT b FROM t ORDER BY b DESC LIMIT 2) s ORDER BY b", "SELECT max(b) FROM (SELECT b FROM t ORDER BY b LIMIT 2) s", "SELECT count(*) FROM (SELECT * FROM t ORDER BY 1, 2) s", "SELECT count(*) FROM t WHERE a IN (SELECT a FROM u ORDER BY d LIMIT 2)", "SELECT sum(a ORDER BY b) FROM t", "SELECT string_agg(b, ',' ORDER BY a DESC NULLS LAST, b) FROM t", "SELECT array_agg(a ORDER BY a DESC NULLS LAST) FROM t",
    ),
    "groups": on_tables(
        "SELECT a, b FROM t GROUP BY a", "SELECT a + 1 FROM t GROUP BY a ORDER BY 1", "SELECT a + 1, count(*) FROM t GROUP BY a + 1 ORDER BY 1", "SELECT a FROM t GROUP BY a + 1", "SELECT a, count(*) FROM t", "SELECT count(*) FROM t GROUP BY 1", "SELECT a, count(*) FROM t GROUP BY 1 ORDER BY 1", "SELECT a, count(*) FROM t GROUP BY 2", "SELECT a, count(*) FROM t GROUP BY 3", "SELECT a, count(*) FROM t GROUP BY 0",
        "SELECT 1 FROM t GROUP BY a", "SELECT 1 FROM t HAVING true", "SELECT a FROM t HAVING true", "SELECT count(*) FROM t HAVING count(*) > 10", "SELECT 5 FROM t HAVING count(*) > 1", "SELECT a FROM t GROUP BY a HAVING a > 1", "SELECT a FROM t GROUP BY a HAVING b = 'a'", "SELECT a FROM t GROUP BY a HAVING count(*) > 1", "SELECT a FROM t WHERE count(*) > 1 GROUP BY a", "SELECT a FROM t GROUP BY count(*)", "SELECT sum(count(*)) FROM t GROUP BY a",
        "SELECT max(count(*)) OVER () FROM t GROUP BY a", "SELECT t.a, count(*) FROM t GROUP BY a ORDER BY 1", "SELECT a, count(*) FROM t GROUP BY t.a ORDER BY 1", "SELECT * FROM t GROUP BY a, b, c ORDER BY b", "SELECT * FROM t GROUP BY a", "SELECT a FROM t GROUP BY a, a ORDER BY 1", "SELECT count(*) FROM t GROUP BY (a, b)", "SELECT a, b FROM t GROUP BY (a, b) ORDER BY 2", "SELECT a FROM t GROUP BY (a) ORDER BY 1", "SELECT a FROM t GROUP BY ((a)) ORDER BY 1",
        "SELECT a, b, count(*) FROM t GROUP BY a, ROLLUP (b) ORDER BY 1, 2, 3", "SELECT a, b, count(*) FROM t GROUP BY GROUPING SETS ((a), (b), ()) ORDER BY 1, 2, 3", "SELECT a, b, count(*) FROM t GROUP BY GROUPING SETS (a, b) ORDER BY 1, 2, 3", "SELECT a, b, count(*) FROM t GROUP BY GROUPING SETS ((a, b), a) ORDER BY 1, 2, 3", "SELECT a, count(*) FROM t GROUP BY GROUPING SETS ((a), (a)) ORDER BY 1, 2", "SELECT count(*) FROM t GROUP BY GROUPING SETS ((), ())",
        "SELECT a, count(*) FROM t GROUP BY GROUPING SETS (ROLLUP (a), (b)) ORDER BY 1, 2", "SELECT a, b, count(*) FROM t GROUP BY ROLLUP (a), ROLLUP (b) ORDER BY 1, 2, 3", "SELECT a, b, count(*) FROM t GROUP BY ROLLUP ((a, b)) ORDER BY 1, 2, 3", "SELECT a % 2, count(*) FROM t GROUP BY ROLLUP (a % 2) ORDER BY 1, 2", "SELECT a, count(*) FROM t GROUP BY CUBE (a) ORDER BY 1, 2", "SELECT a, count(*) FROM t WHERE false GROUP BY ROLLUP (a)",
        "SELECT a, count(*) FROM t WHERE false GROUP BY a", "SELECT count(*), sum(a) FROM t WHERE false", "SELECT count(*) FROM t WHERE false GROUP BY ()", "SELECT a, grouping(a) FROM t GROUP BY a ORDER BY 1", "SELECT grouping(b) FROM t GROUP BY a", "SELECT a, count(*) FROM t GROUP BY ROLLUP (a) HAVING grouping(a) = 1", "SELECT a, count(*) FROM t GROUP BY ROLLUP (a) ORDER BY grouping(a), a", "SELECT DISTINCT count(*) FROM t GROUP BY a ORDER BY 1",
        "SELECT a, (SELECT count(*) FROM u WHERE u.a = t.a) FROM t GROUP BY a ORDER BY 1", "SELECT (SELECT max(t.a)) FROM t", "SELECT (SELECT max(u.a) + max(t.a) FROM u) FROM t", "SELECT a, max((SELECT d FROM u WHERE u.a = t.a)) FROM t GROUP BY a ORDER BY 1", "SELECT CASE WHEN a > 1 THEN 'x' END, count(*) FROM t GROUP BY CASE WHEN a > 1 THEN 'x' END ORDER BY 1", "SELECT count(DISTINCT a), count(DISTINCT b) FROM t", "SELECT count(DISTINCT *) FROM t",
        "SELECT count(DISTINCT (a, b)) FROM t", "SELECT count(a, b) FROM t", "SELECT count() FROM t", "SELECT sum(*) FROM t", "SELECT sum(DISTINCT a) FROM t", "SELECT count(*) FILTER (WHERE a = 2), sum(a) FILTER (WHERE false) FROM t", "SELECT a, count(*) FILTER (WHERE b > 'b') FROM t GROUP BY a ORDER BY a", "SELECT count(*) FILTER (WHERE count(*) > 1) FROM t", "SELECT max(max(a)) FROM t", "SELECT sum(b) FROM t", "SELECT max(a) FROM t GROUP BY b HAVING max(a) IS NULL",
        "SELECT DISTINCT ON (a) a, b FROM t ORDER BY a, b DESC", "SELECT DISTINCT ON (a) b FROM t ORDER BY b", "SELECT DISTINCT a, a FROM t ORDER BY 1", "SELECT DISTINCT * FROM t ORDER BY b", "SELECT DISTINCT ALL a FROM t", "SELECT a FROM t GROUP BY ALL", "SELECT a FROM t GROUP BY DISTINCT a", "SELECT upper(b) FROM t GROUP BY b ORDER BY b", "SELECT a FROM t GROUP BY a ORDER BY a LIMIT 1", "SELECT count(*) + 1 FROM t", "SELECT a FROM t GROUP BY a HAVING true ORDER BY 1",
    ),
    "windows": on_tables(
        "SELECT a, row_number() OVER (ORDER BY b) FROM t WHERE row_number() OVER (ORDER BY b) = 1", "SELECT sum(a) OVER (ORDER BY b), b FROM t ORDER BY b", "SELECT b, sum(a) OVER w FROM t WINDOW w AS (ORDER BY b), v AS (w ROWS 1 PRECEDING) ORDER BY b", "SELECT b, sum(a) OVER w FROM t WINDOW w AS (ORDER BY nothing)", "SELECT sum(a) OVER w FROM t", "SELECT b, count(*) OVER (PARTITION BY a) FROM t ORDER BY b",
        "SELECT b, row_number() OVER (PARTITION BY a ORDER BY b DESC) FROM t ORDER BY b", "SELECT b, sum(sum(a)) OVER (ORDER BY b) FROM t GROUP BY b ORDER BY b", "SELECT a, rank() OVER (ORDER BY count(*) DESC) FROM t GROUP BY a ORDER BY 2, 1", "SELECT b, lag(b) OVER (ORDER BY b), lead(b, 1, 'z') OVER (ORDER BY b) FROM t ORDER BY b", "SELECT b, sum(a) OVER (ORDER BY b ROWS BETWEEN 1 FOLLOWING AND 1 PRECEDING) FROM t ORDER BY b",
        "SELECT b, sum(a) OVER (ORDER BY b ROWS BETWEEN UNBOUNDED FOLLOWING AND CURRENT ROW) FROM t", "SELECT b, sum(a) OVER (ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t WHERE a = 1", "SELECT b, sum(a) OVER (ORDER BY b ROWS 1 PRECEDING) FROM t ORDER BY b", "SELECT b, sum(a) OVER (ORDER BY b ROWS -1 PRECEDING) FROM t", "SELECT b, sum(a) OVER (ORDER BY b RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t", "SELECT rank() FROM t", "SELECT rank() OVER () FROM t",
        "SELECT ntile(0) OVER (ORDER BY b) FROM t", "SELECT ntile(2) OVER (ORDER BY b), b FROM t ORDER BY b", "SELECT abs(a) OVER () FROM t", "SELECT count(DISTINCT a) OVER () FROM t", "SELECT max(a) OVER (PARTITION BY b, c ORDER BY a), b FROM t ORDER BY b", "SELECT sum(a) FILTER (WHERE b > 'a') OVER (ORDER BY b), b FROM t ORDER BY b", "SELECT sum(rank() OVER ()) FROM t", "SELECT sum(sum(a) OVER ()) OVER () FROM t", "SELECT 1 + row_number() OVER (ORDER BY b), b FROM t ORDER BY b",
        "SELECT b FROM t GROUP BY b HAVING row_number() OVER () = 1", "SELECT DISTINCT count(*) OVER () FROM t", "SELECT b, first_value(b) OVER (ORDER BY b DESC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM t ORDER BY b", "SELECT b, sum(a) OVER (PARTITION BY a % 2 ORDER BY b), avg(c) OVER () FROM t ORDER BY b", "SELECT b, count(*) OVER (ORDER BY a) FROM t ORDER BY b", "SELECT b, sum(a) OVER (ORDER BY b GROUPS 1 PRECEDING) FROM t ORDER BY b",
        "SELECT b, sum(a) OVER (ORDER BY b ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM t ORDER BY b", "SELECT b, row_number() OVER (ORDER BY 1), b FROM t WHERE a = 1", "SELECT b, rank() OVER (ORDER BY (SELECT 1)) FROM t ORDER BY b",
    ),
    "sets": on_tables(
        "SELECT a FROM t UNION SELECT a, d FROM u", "SELECT a FROM t UNION SELECT d FROM u", "SELECT a, b FROM t UNION SELECT a, d FROM u ORDER BY 1, 2", "SELECT a FROM t INTERSECT SELECT a FROM u ORDER BY 1", "SELECT a FROM t EXCEPT SELECT a FROM u", "SELECT a FROM u EXCEPT SELECT a FROM t ORDER BY 1", "SELECT a FROM t EXCEPT ALL SELECT a FROM u ORDER BY 1", "SELECT a FROM t MINUS SELECT a FROM u", "SELECT * FROM t UNION SELECT * FROM t ORDER BY 2",
        "SELECT a FROM t UNION SELECT 1.5 ORDER BY 1", "SELECT a FROM t UNION SELECT NULL ORDER BY 1", "SELECT a FROM t UNION SELECT '7' ORDER BY 1", "SELECT a FROM t UNION SELECT 'x'", "SELECT a FROM t UNION ALL SELECT a FROM u INTERSECT SELECT 3 ORDER BY 1", "(SELECT a FROM t UNION ALL SELECT a FROM u) INTERSECT SELECT 3 ORDER BY 1", "SELECT a FROM t UNION (SELECT a FROM u EXCEPT SELECT 1) ORDER BY 1", "SELECT count(*) FROM (SELECT a FROM t UNION ALL SELECT a FROM u) s",
        "SELECT a, count(*) FROM (SELECT a FROM t UNION ALL SELECT a FROM u) s GROUP BY a ORDER BY a", "SELECT a FROM t WHERE a IN (SELECT 1 UNION SELECT 2) ORDER BY 1", "SELECT (SELECT 1 UNION SELECT 1)", "SELECT (SELECT 1 UNION SELECT 2)", "SELECT a FROM t UNION SELECT a FROM u LIMIT 0", "SELECT a FROM t GROUP BY a UNION ALL SELECT max(a) FROM u ORDER BY 1", "SELECT a FROM t UNION ALL SELECT a FROM u ORDER BY 1 LIMIT 3",
        "SELECT 1 UNION ALL SELECT 2 UNION SELECT 2 ORDER BY 1", "SELECT 1 UNION SELECT 2 UNION ALL SELECT 2 ORDER BY 1", "SELECT 1 EXCEPT SELECT 1 UNION ALL SELECT 1", "TABLE t", "SELECT a FROM t UNION TABLE u",
    ),
    "subqueries": on_tables(
        "SELECT (SELECT a FROM t)", "SELECT (SELECT a FROM t WHERE false)", "SELECT (SELECT a, b FROM t LIMIT 1)", "SELECT b FROM t WHERE a = (SELECT a FROM u)", "SELECT b FROM t WHERE (SELECT true) ORDER BY b", "SELECT b FROM t WHERE a = ANY (SELECT a FROM u) ORDER BY b", "SELECT b FROM t WHERE a <> ALL (SELECT a FROM u WHERE a = 1) ORDER BY b", "SELECT b FROM t WHERE a = SOME (SELECT 1)", "SELECT b FROM t WHERE a > ALL (SELECT a FROM u WHERE false) ORDER BY b",
        "SELECT b FROM t WHERE a IN (SELECT a, d FROM u)", "SELECT b FROM t WHERE (a, b) IN (SELECT a, d FROM u)", "SELECT b FROM t WHERE (a, 'x') IN (SELECT a, d FROM u)", "SELECT b FROM t WHERE a NOT IN (SELECT a FROM u)", "SELECT b FROM t WHERE a NOT IN (SELECT a FROM u WHERE a IS NOT NULL)", "SELECT b FROM t WHERE NOT a IN (SELECT 1) ORDER BY b", "SELECT b FROM t WHERE a IN (1, NULL) ORDER BY b", "SELECT b FROM t WHERE a NOT IN (1, NULL)", "SELECT b FROM t WHERE a IN ()",
        "SELECT b FROM t WHERE EXISTS (SELECT * FROM u WHERE u.a = t.a) ORDER BY b", "SELECT b FROM t WHERE NOT EXISTS (SELECT * FROM u WHERE u.a = t.a) ORDER BY b", "SELECT b, EXISTS (SELECT 1 FROM u WHERE u.a = t.a) FROM t ORDER BY b", "SELECT b, a IN (SELECT a FROM u) FROM t ORDER BY b", "SELECT b, (SELECT d FROM u WHERE u.a = t.a) FROM t ORDER BY b", "SELECT b, (SELECT count(*) FROM u WHERE u.a > t.a) FROM t ORDER BY b", "SELECT b, (SELECT d FROM u WHERE u.a >= t.a ORDER BY a LIMIT 1) FROM t ORDER BY b",
        "SELECT b FROM t WHERE a = (SELECT max(a) FROM t) ORDER BY b", "SELECT b FROM t x WHERE a = (SELECT max(a) FROM t WHERE t.b <> x.b) ORDER BY b", "SELECT s.a FROM (SELECT a FROM t) s ORDER BY 1", "SELECT a FROM (SELECT a FROM t) ORDER BY 1", "SELECT * FROM (SELECT a FROM t) s, (SELECT a FROM s) q", "SELECT * FROM t, (SELECT t.a + 1) s", "SELECT b, x FROM t, LATERAL (SELECT t.a + 1 AS x) s ORDER BY b", "SELECT b, x FROM t CROSS JOIN LATERAL (SELECT a + 1 AS x) s ORDER BY b",
        "SELECT b, d FROM t LEFT JOIN LATERAL (SELECT d FROM u WHERE u.a = t.a ORDER BY d LIMIT 1) s ON true ORDER BY b", "SELECT b FROM t WHERE a BETWEEN (SELECT 1) AND (SELECT 1)", "SELECT CASE WHEN EXISTS (SELECT 1 FROM t WHERE a = 1) THEN 'yes' ELSE 'no' END", "SELECT b FROM t WHERE a = (SELECT 1) + (SELECT 1) ORDER BY b", "SELECT (SELECT (SELECT max(a) FROM t))", "SELECT b, (SELECT (SELECT t.a)) FROM t ORDER BY b", "SELECT (SELECT count(*) FROM t) + (SELECT count(*) FROM u)",
        "SELECT b FROM t WHERE (SELECT count(*) FROM u WHERE u.a = t.a) = 0 ORDER BY b", "SELECT 1 WHERE EXISTS (SELECT 1 FROM t WHERE false)", "SELECT 1 WHERE 1 IN (SELECT a FROM t)", "SELECT (1, 2) IN (SELECT 1, 2)", "SELECT (1, 2) = (SELECT 1, 2)", "SELECT ROW(1, 2) = ROW(1, 2)", "SELECT (SELECT b FROM t ORDER BY b DESC LIMIT 1)", "SELECT ARRAY(SELECT b FROM t ORDER BY b)",
    ),
    "joins": on_tables(
        "SELECT * FROM t JOIN u", "SELECT * FROM t INNER JOIN u", "SELECT * FROM t LEFT JOIN u", "SELECT * FROM t CROSS JOIN u ON t.a = u.a", "SELECT * FROM t JOIN u ON t.a", "SELECT * FROM t JOIN u ON t.a = u.a WHERE u.d = 'y' ORDER BY b", "SELECT * FROM t LEFT JOIN u ON t.a = u.a WHERE u.a IS NULL", "SELECT * FROM t LEFT JOIN u ON t.a = u.a AND t.b = 'a' ORDER BY b", "SELECT * FROM t LEFT JOIN u ON false ORDER BY b", "SELECT * FROM t RIGHT JOIN u ON t.a = u.a ORDER BY d, b",
        "SELECT * FROM t FULL JOIN u ON t.a = u.a ORDER BY b, d", "SELECT * FROM t FULL JOIN u ON false ORDER BY b, d", "SELECT * FROM t FULL JOIN u ON t.a < u.a ORDER BY b, d", "SELECT * FROM t JOIN u ON t.a = u.a AND t.a = 1", "SELECT * FROM t, u JOIN t x ON x.a = u.a WHERE t.b = 'a' ORDER BY x.b", "SELECT * FROM t, u JOIN t x ON x.a = t.a", "SELECT count(*) FROM t, u, t x", "SELECT * FROM t JOIN (u JOIN t x ON u.a = x.a) ON t.a = u.a ORDER BY t.b, x.b", "SELECT * FROM (t JOIN u ON t.a = u.a) ORDER BY b",
        "SELECT * FROM (t JOIN u USING (a)) AS j ORDER BY b", "SELECT j.a FROM (t JOIN u USING (a)) AS j ORDER BY 1", "SELECT t.a FROM (t JOIN u USING (a)) AS j", "SELECT * FROM t LEFT JOIN u USING (a) ORDER BY b", "SELECT * FROM t RIGHT JOIN u USING (a) ORDER BY d, b", "SELECT * FROM t FULL JOIN u USING (a) ORDER BY d, b", "SELECT t.*, u.* FROM t JOIN u USING (a) ORDER BY b", "SELECT u.*, t.b FROM t LEFT JOIN u USING (a) ORDER BY b", "SELECT * FROM u NATURAL LEFT JOIN t ORDER BY d, b",
        "SELECT * FROM u NATURAL FULL JOIN t ORDER BY d, b", "SELECT * FROM t NATURAL JOIN (SELECT 1 AS z) s ORDER BY b", "SELECT * FROM t NATURAL JOIN t x ORDER BY b", "SELECT * FROM t JOIN u USING (a) JOIN t x USING (a) ORDER BY t.b, x.b", "SELECT * FROM t SEMI JOIN u ON t.a = u.a", "SELECT * FROM t LEFT SEMI JOIN u ON t.a = u.a", "SELECT * FROM t LEFT ANTI JOIN u ON t.a = u.a", "SELECT * FROM t OUTER JOIN u ON true", "SELECT * FROM t LEFT OUTER JOIN u ON t.a = u.a ORDER BY b", "SELECT * FROM t JOIN u ON t.a = u.a AND count(*) > 1",
        "SELECT * FROM t JOIN u ON (t.a = u.a) ORDER BY b", "SELECT * FROM t JOIN u ON t.a IS NOT DISTINCT FROM u.a ORDER BY b", "SELECT * FROM t JOIN u ON t.a = u.a OR t.b = 'd' ORDER BY b, d", "SELECT * FROM t JOIN u ON NULL", "SELECT * FROM t JOIN u ON 1 = 1 WHERE t.a = 1 ORDER BY d", "SELECT * FROM t JOIN u USING (a, a) ORDER BY b", "SELECT * FROM t JOIN u USING (t.a)", "SELECT * FROM t JOIN u USING a", "SELECT t.b FROM t JOIN u ON t.a = u.a JOIN u v ON v.a = u.a AND v.d <> t.b ORDER BY 1", "SELECT * FROM t LEFT JOIN u ON t.a = (SELECT 1) AND u.a = 1 ORDER BY b",
    ),
    "values": [
        "VALUES (1), (2)", "VALUES (1, 'a'), (2, NULL)", "VALUES (1), (2, 3)", "VALUES ()", "VALUES 1", "VALUES (1), (2) ORDER BY 1 DESC", "VALUES (1), (2) LIMIT 1", "VALUES (1), ('a')", "VALUES (1), (2.5)", "VALUES (NULL), (1)", "VALUES (1 + 1, upper('a'))", "SELECT * FROM (VALUES (1), (2)) t ORDER BY 1", "SELECT * FROM (VALUES (1), (2)) AS t(x) WHERE x > 1", "SELECT t.x FROM (VALUES (1, 2)) t(x, y)", "SELECT * FROM (VALUES (1, 2)) t(x, y, z)",
        "SELECT * FROM VALUES (1, 2)", "SELECT count(*) FROM (VALUES (NULL), (NULL)) t(x)", "SELECT x FROM (VALUES (1), (2.5), (NULL)) t(x) ORDER BY x", "SELECT x FROM (VALUES ('a'), (1)) t(x)", "SELECT 1 IN (VALUES (1), (2))", "SELECT * FROM (VALUES (1), (2)) t(x) UNION VALUES (3) ORDER BY 1", "SELECT (VALUES (1))", "SELECT * FROM (VALUES (DATE '2024-01-01'), ('2024-01-02')) t(x) ORDER BY 1", "SELECT * FROM (VALUES (1, 'x'), (2, 'y')) t(a, b) JOIN (VALUES (1)) u(a) USING (a)",
        "SELECT sum(x) FROM (VALUES (1), (2)) t(x)", "SELECT x + 1 FROM (VALUES (true)) t(x)", "SELECT * FROM (VALUES (1))", "SELECT * FROM (VALUES (1), (DEFAULT)) t",
    ],
    "literals": [
        "SELECT ''", "SELECT ' a '", "SELECT 'a''b'", "SELECT 'a\\nb'", "SELECT E'\\t' = chr(9)", "SELECT e'\\x41'", "SELECT E'\\u0041'", "SELECT 'a' 'b'", "SELECT 'a'\n'b'", "SELECT U&'\\0041'", "SELECT $$x$$", "SELECT $q$a $$ b$q$", "SELECT N'x'", "SELECT B'101'", "SELECT X'1F'", "SELECT 0x1F", "SELECT 0b101", "SELECT 0o17", "SELECT 1_000", "SELECT 1__0", "SELECT 1_", "SELECT 1e5", "SELECT 1e", "SELECT 1.", "SELECT .5", "SELECT 1.5e3", "SELECT 1E-2", "SELECT 00012", "SELECT 1.50",
        "SELECT 99999999999", "SELECT 9223372036854775807", "SELECT 9223372036854775808", "SELECT -9223372036854775808", "SELECT 99999999999999999999999", "SELECT 123456789012345678901234567890.5", "SELECT 0.1 + 0.2", "SELECT 1.10 + 1", "SELECT 1.0 / 3", "SELECT 5 / 2", "SELECT 5 / 2.0", "SELECT true, false, TRUE", "SELECT NULL", "SELECT NULL IS NULL", "SELECT NULL = NULL", "SELECT NULL + 1", "SELECT NULL || 'a'", "SELECT unknown", "SELECT DATE '2024-02-30'", "SELECT DATE '2024-1-5'", "SELECT DATE 'x'",
        "SELECT TIMESTAMP '2024-01-01'", "SELECT TIMESTAMP '2024-01-01 25:00:00'", "SELECT TIMESTAMP '2024-01-01T10:00:00'", "SELECT TIME '10:20'", "SELECT TIME '24:00'", "SELECT INTERVAL '1 day'", "SELECT INTERVAL '1' DAY", "SELECT INTERVAL 1 DAY", "SELECT INTERVAL '1 day 2 hours' DAY", "SELECT INTERVAL '1 fortnight'", "SELECT INTERVAL '1:30'", "SELECT INTERVAL '-1 day'", "SELECT -INTERVAL '1 day'", "SELECT ARRAY[1, 2]", "SELECT ARRAY[]", "SELECT ARRAY[1, 'a']", "SELECT ARRAY[1, NULL, 2.5]", "SELECT [1, 2]",
        "SELECT ARRAY[1, 2][1]", "SELECT (ARRAY[1, 2, 3])[2:3]", "SELECT '{1,2}'::INT[]", "SELECT 'a' = 'A'", "SELECT 'a' < 'B'", "SELECT 'a ' = 'a'", "SELECT DATE '2024-01-01' = '2024-01-01'", "SELECT 1 = '1'", "SELECT 1 = 'a'", "SELECT 1 < 1.5", "SELECT '10' < '9'", "SELECT 1 = 1.0", "SELECT 1 = true", "SELECT 'true' = true", "SELECT 't'::BOOLEAN, 'no'::BOOLEAN, '0'::BOOLEAN", "SELECT 'x'::BOOLEAN", "SELECT 1::BOOLEAN, 0::BOOLEAN", "SELECT true::INT",
        "SELECT '1.5'::INT", "SELECT ' 7 '::INT", "SELECT ''::INT", "SELECT 1.5::INT, 2.5::INT, -1.5::INT", "SELECT 'NaN'::FLOAT8 = 'NaN'::FLOAT8", "SELECT 'inf'::FLOAT8 > 1e308",
    ],
    "comments": [
        "SELECT 1 -- x", "SELECT 1 --x\n + 1", "SELECT 1 /* x */ + 1", "SELECT /* a /* b */ c */ 1", "/* x */ SELECT 1", "-- x\nSELECT 1", "SELECT 1 - -1", "SELECT 1 --1", "SELECT 1 # x", "SELECT 1 // 2", "SELECT 2 */* x */ 3", "SELECT '-- x'", "SELECT 1 /*+ hint */ AS x", "SELECT 1 /**/ + 1", "SELECT 5 --\n- 3",
    ],
    "expressions": on_tables(
        "SELECT b FROM t WHERE a = 1 AND b = 'a' OR c > 15 ORDER BY b", "SELECT b FROM t WHERE NOT a = 1 ORDER BY b", "SELECT b FROM t WHERE a", "SELECT b FROM t WHERE 1", "SELECT b FROM t WHERE 'true' ORDER BY b", "SELECT b FROM t WHERE NULL", "SELECT b FROM t WHERE a = NULL", "SELECT b FROM t WHERE a IS NULL", "SELECT b FROM t WHERE a IS NOT NULL ORDER BY b", "SELECT b FROM t WHERE a ISNULL", "SELECT b FROM t WHERE a NOTNULL ORDER BY b", "SELECT b FROM t WHERE a == 1", "SELECT b FROM t WHERE a <> 1 ORDER BY b",
        "SELECT b FROM t WHERE a != 1 ORDER BY b", "SELECT b FROM t WHERE a IS DISTINCT FROM 1 ORDER BY b", "SELECT b FROM t WHERE a BETWEEN 1 AND 2 ORDER BY b", "SELECT b FROM t WHERE a NOT BETWEEN 1 AND 1 ORDER BY b", "SELECT b FROM t WHERE a BETWEEN 2 AND 1", "SELECT b FROM t WHERE b LIKE 'a%'", "SELECT b FROM t WHERE b NOT LIKE '%a' ORDER BY b", "SELECT b FROM t WHERE b LIKE 'A' ESCAPE '\\'", "SELECT b FROM t WHERE b ~ '[ab]' ORDER BY b", "SELECT b FROM t WHERE a > 1 IS TRUE ORDER BY b", "SELECT b FROM t WHERE (a > 1) IS NOT TRUE ORDER BY b",
        "SELECT b FROM t WHERE (a > 1) IS UNKNOWN", "SELECT a = 1 = true FROM t ORDER BY b", "SELECT 1 < a < 3 FROM t", "SELECT a + b FROM t", "SELECT -a, +a, - -a FROM t ORDER BY b", "SELECT NOT a FROM t", "SELECT a || b FROM t ORDER BY b", "SELECT a * 2 + 1, a + 1 * 2, (a + 1) * 2 FROM t ORDER BY b", "SELECT c / 2, c * 2, c % 3 FROM t ORDER BY b", "SELECT 2 ^ 3, 2 ** 3", "SELECT CASE a WHEN 1 THEN 'one' WHEN 2 THEN 'two' END FROM t ORDER BY b", "SELECT CASE a WHEN NULL THEN 'null' ELSE 'other' END FROM t ORDER BY b",
        "SELECT CASE WHEN a = 1 THEN 1 ELSE 'x' END FROM t", "SELECT CASE WHEN a = 1 THEN 1 ELSE 2.5 END FROM t ORDER BY b", "SELECT CASE END FROM t", "SELECT CASE WHEN a THEN 1 END FROM t", "SELECT CAST(a AS TEXT) || 'x' FROM t ORDER BY b", "SELECT CAST(b AS INT) FROM t", "SELECT CAST(a AS nothing) FROM t", "SELECT TRY_CAST(b AS INT) FROM t", "SELECT a::TEXT::INT FROM t ORDER BY b", "SELECT nothing(a) FROM t", "SELECT upper() FROM t", "SELECT upper(b, b) FROM t", "SELECT upper(a) FROM t", "SELECT coalesce(a, 'x') FROM t",
        "SELECT coalesce(a, 0) FROM t ORDER BY b", "SELECT coalesce() FROM t", "SELECT greatest(a, 2) FROM t ORDER BY b", "SELECT a IN (1, 2, 'x') FROM t", "SELECT a IN (1, 2.0) FROM t ORDER BY b", "SELECT b IN ('a', 1) FROM t", "SELECT (a, b) FROM t ORDER BY b", "SELECT (a) FROM t ORDER BY b", "SELECT ((a)) AS x FROM t ORDER BY b", "SELECT a FROM t WHERE (((a = 1)))", "SELECT a, FROM t", "SELECT , a FROM t", "SELECT FROM t", "SELECT a b c FROM t", "SELECT a FROM t WHERE", "SELECT a FROM t GROUP", "SELECT * a FROM t", "SELECT *, a FROM t ORDER BY b",
        "SELECT a, * FROM t ORDER BY b", "SELECT *, * FROM t ORDER BY b", "SELECT * FROM t WHERE * = 1", "SELECT nothing.* FROM t", "SELECT t.* , a AS x FROM t ORDER BY b", "SELECT a FROM t t", "SELECT a FROM t AS", "SELECT a FROM t, ", "SELECT a FROM", "SELECT a a FROM t ORDER BY a, b", "SELECT ALL a FROM t ORDER BY b", "SELECT a FROM t WHERE a = 1 WHERE b = 'a'", "SELECT a FROM t ORDER BY a GROUP BY a", "SELECT a WHERE a = 1 FROM t", "SELECT a FROM t HAVING a = 1 GROUP BY a", "SELECT max(a) FROM t WHERE max(a) = 1",
        "SELECT b FROM t WHERE a = 1; SELECT 2", "SELECT b, FROM t ORDER BY b", "SELECT sum(a, b) FROM t", "SELECT count(*) + a FROM t", "SELECT b FROM ONLY t ORDER BY b", "SELECT b FROM t* ORDER BY b", "SELECT b FROM t FOR UPDATE", "SELECT b FROM t WHERE current_date > DATE '2020-01-01' ORDER BY b", "SELECT b INTO x FROM t", "SELECT TOP 1 b FROM t", "SELECT b FROM t QUALIFY row_number() OVER (ORDER BY b) = 1", "FROM t SELECT b", "FROM t", "SELECT b FROM (t)", "SELECT b FROM ((t)) ORDER BY b", "SELECT b FROM (t) x ORDER BY b",
    ),
    "special": on_tables(
        "SELECT b FROM t WHERE a IS NOT DISTINCT FROM NULL", "SELECT b FROM t WHERE (a, b) = (1, 'a')", "SELECT b FROM t WHERE (a, b) > (1, 'a') ORDER BY b", "SELECT b FROM t WHERE (a, b) IS NULL", "SELECT b FROM t WHERE ROW(a, b) = ROW(1, 'a')", "SELECT b FROM t WHERE (a, b) <> (2, 'b') ORDER BY b", "SELECT b FROM t WHERE (a, c) IN ((1, 10.5), (2, 20)) ORDER BY b", "SELECT b FROM t WHERE (a) IN (1) ORDER BY b",
        "SELECT b FROM t WHERE a = ANY (ARRAY[1, 3])", "SELECT b FROM t WHERE a = ANY ('{1,3}')", "SELECT b FROM t WHERE a <> ALL (ARRAY[1, 3]) ORDER BY b", "SELECT b FROM t WHERE b LIKE ANY (ARRAY['a%', '%b']) ORDER BY b", "SELECT b FROM t WHERE b SIMILAR TO '(a|b)' ORDER BY b", "SELECT b FROM t WHERE b ILIKE 'A' OR b !~ '[a-c]' ORDER BY b", "SELECT b FROM t WHERE b NOT ILIKE 'A' ORDER BY b", "SELECT b FROM t WHERE b BETWEEN SYMMETRIC 'c' AND 'b' ORDER BY b",
        "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY a) FROM t", "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY b) FROM t", "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY c DESC) FROM t", "SELECT mode() WITHIN GROUP (ORDER BY a) FROM t", "SELECT string_agg(DISTINCT b, ',' ORDER BY b) FROM t", "SELECT string_agg(b, ',' ORDER BY b) FILTER (WHERE a = 2) FROM t", "SELECT array_agg(DISTINCT a ORDER BY a) FROM t", "SELECT array_agg(b ORDER BY a, b DESC) FROM t",
        "SELECT max(b ORDER BY a) FROM t", "SELECT count(a ORDER BY b) FROM t", "SELECT avg(a ORDER BY b), min(a ORDER BY c) FROM t", "SELECT count(DISTINCT a ORDER BY a) FROM t", "SELECT bool_or(a = 1 ORDER BY b) FROM t", "SELECT sum(ALL a) FROM t", "SELECT count(ALL a) FROM t", "SELECT first_value(b) OVER (ORDER BY b) FROM t ORDER BY 1", "SELECT lag(a, 1) IGNORE NULLS OVER (ORDER BY b) FROM t",
        "SELECT b, sum(a) OVER (w) FROM t WINDOW w AS (PARTITION BY a) ORDER BY b", "SELECT b, sum(a) OVER (w ORDER BY b) FROM t WINDOW w AS (PARTITION BY a) ORDER BY b", "SELECT b, sum(a) OVER (w PARTITION BY b) FROM t WINDOW w AS (PARTITION BY a) ORDER BY b", "SELECT b, sum(a) OVER w1, max(b) OVER w2 FROM t WINDOW w1 AS (ORDER BY b), w2 AS (ORDER BY b DESC) ORDER BY b", "SELECT b, rank() OVER W FROM t WINDOW w AS (ORDER BY b) ORDER BY b",
        "SELECT * FROM t WHERE a = 1 AND b = 'a' AND c = 10.5", "SELECT * FROM t WHERE a = '1'", "SELECT * FROM t WHERE '1' = a", "SELECT * FROM t WHERE a > '1' ORDER BY b", "SELECT * FROM t WHERE a IN ('1', '7')", "SELECT * FROM t WHERE a BETWEEN '1' AND '1'", "SELECT * FROM t WHERE c = '10.5'", "SELECT * FROM t WHERE a = '1.0'", "SELECT * FROM t WHERE a = 'x'", "SELECT * FROM t WHERE b = 1", "SELECT * FROM t WHERE a = 1.0", "SELECT * FROM t WHERE a = true", "SELECT a = '1' FROM t ORDER BY b",
        "SELECT a + '1' FROM t ORDER BY b", "SELECT '1' + a FROM t ORDER BY b", "SELECT a * '2' FROM t ORDER BY b", "SELECT c + '0.5' FROM t ORDER BY b", "SELECT a - NULL FROM t", "SELECT CASE WHEN a = 1 THEN '5' ELSE a END FROM t ORDER BY b", "SELECT coalesce(a, '9') FROM t ORDER BY b", "SELECT greatest(a, '1') FROM t ORDER BY b", "SELECT nullif(a, '1') FROM t ORDER BY b", "SELECT a FROM t UNION ALL SELECT '5' ORDER BY 1", "SELECT abs('-5')", "SELECT sum('5')", "SELECT round('2.5')", "SELECT upper(5)", "SELECT length(a) FROM t",
        "SELECT * FROM generate_series(1, 3) AS g(n) JOIN t ON t.a = g.n ORDER BY b", "SELECT n, a FROM generate_series(1, 2) AS g(n), t WHERE a = n ORDER BY 1, b", "SELECT g FROM generate_series(1, 2) AS g ORDER BY g", "SELECT g.g FROM generate_series(1, 2) AS g ORDER BY 1", "SELECT * FROM t, generate_series(1, a) AS g(n) ORDER BY b, n", "SELECT * FROM t LEFT JOIN generate_series(2, 3) AS g(n) ON n = a ORDER BY b", "SELECT count(*) FROM generate_series(1, 0)", "SELECT * FROM generate_series(3, 1, -1) AS g(n)",
        "SELECT * FROM unnest(ARRAY[1, 2]) u(x) JOIN t ON x = a ORDER BY b", "SELECT x FROM unnest(ARRAY[3, 1, 2]) x ORDER BY x", "SELECT * FROM unnest(ARRAY['a', 'b']) WITH ORDINALITY", "SELECT * FROM unnest(ARRAY[1, 2]) WITH ORDINALITY AS u(x, i)", "SELECT u.x, t.b FROM t CROSS JOIN unnest(ARRAY[1, 2]) AS u(x) WHERE t.a = u.x ORDER BY 2", "SELECT unnest(ARRAY[1, 2]), b FROM t WHERE a = 1", "SELECT unnest(ARRAY[1, 2]) + 1", "SELECT unnest(ARRAY[]::INT[])", "SELECT a, unnest(ARRAY[a, 0]) FROM t WHERE a = 1 ORDER BY 2",
        "SELECT * FROM t LIMIT 2 OFFSET 10", "SELECT count(*) FROM (SELECT * FROM t LIMIT 2) s", "SELECT count(*) FROM (SELECT 1 FROM t LIMIT 3 OFFSET 2) s", "SELECT * FROM t WHERE false", "SELECT * FROM t WHERE false ORDER BY nothing", "SELECT 1 FROM t WHERE a = 1 LIMIT 1", "SELECT DISTINCT 1 FROM t", "SELECT DISTINCT 1, a FROM t ORDER BY 2", "SELECT count(*) FROM t WHERE a IS NULL OR a IS NOT NULL", "SELECT *", "SELECT *, 1", "SELECT 1, *", "SELECT t.*", "SELECT count(*), *", "SELECT * FROM (SELECT 1) s", "SELECT max(a), * FROM t",
        "SELECT * FROM t WHERE a = 1 AND", "SELECT * FROM t AND a = 1", "SELECT * WHERE a = 1", "SELECT * FROM t WHERE a = 1 b", "SELECT * FROM t x y", "SELECT * FROM t AS x AS y", "SELECT (a FROM t", "SELECT a) FROM t", "SELECT a FROM (t", "SELECT a FROM (SELECT a FROM t", "SELECT a FROM t WHERE a == 1 ORDER BY b", "SELECT a FROM t WHERE a =! 1", "SELECT a FROM t WHERE a = = 1", "SELECT a FROM t WHERE a > > 1", "SELECT 1 +", "SELECT + 1", "SELECT - - 1", "SELECT 1 1", "SELECT 1 AS", "SELECT AS x", "SELECT", "SELECT;", "FROM", "", "SELECT DISTINCT", "SELECT DISTINCT FROM t",
        "SELECT a FROM t GROUP BY", "SELECT a FROM t HAVING", "SELECT a FROM t LIMIT", "SELECT a FROM t LIMIT x", "SELECT a FROM t LIMIT 1.5", "SELECT a FROM t LIMIT '1'", "SELECT a FROM t OFFSET", "SELECT a FROM t UNION", "SELECT a FROM t UNION ALL ORDER BY 1", "UNION SELECT 1", "SELECT a FROM t JOIN", "SELECT a FROM JOIN t", "SELECT a FROM t JOIN u ON", "SELECT a FROM t LEFT u", "SELECT CASE WHEN a FROM t", "SELECT CASE WHEN a = 1 THEN 1 FROM t", "SELECT CAST(a) FROM t", "SELECT CAST(a AS) FROM t", "SELECT a:: FROM t", "SELECT a.b.c.d FROM t", "SELECT t..a FROM t",
        "SELECT EXTRACT(nothing FROM DATE '2024-01-01')", "SELECT EXTRACT(year DATE '2024-01-01')", "SELECT EXTRACT('year' FROM DATE '2024-01-01')", "SELECT position('a', 'b')", "SELECT position('b' IN 'abc')", "SELECT trim('  x ')", "SELECT trim(LEADING FROM '  x ')", "SELECT trim('x' FROM 'xax')", "SELECT trim(BOTH FROM ' a ')", "SELECT substring('hello', 2, 3)", "SELECT substring('hello' FROM 2)", "SELECT substring('hello' FOR 2)", "SELECT substring('hello' FROM 'l+')", "SELECT overlay('hello' PLACING 'X' FROM 2)", "SELECT CURRENT_DATE = current_date", "SELECT current_date() IS NULL", "SELECT LOCALTIMESTAMP IS NULL",
        "SELECT a FROM t WHERE EXISTS (SELECT)", "SELECT a FROM t WHERE EXISTS (SELECT FROM u) ORDER BY a", "SELECT count(*) FROM (SELECT FROM t) s", "SELECT a INTERSECT SELECT 1", "SELECT 1 WHERE true", "SELECT 1 WHERE false", "SELECT 1 GROUP BY 1", "SELECT 1 HAVING false", "SELECT 1 ORDER BY 1 LIMIT 1", "SELECT count(*) WHERE false", "SELECT sum(1) WHERE true", "SELECT 1 LIMIT 0", "SELECT 'a' AS x ORDER BY x", "SELECT 1 AS a, a + 1 AS b", "SELECT (SELECT 1) + 1 AS x", "SELECT 1 IN (1, 2) AND 2 NOT IN (3)", "SELECT NOT 1 = 2", "SELECT NOT true AND false", "SELECT NOT (true AND false)", "SELECT true OR NULL, false AND NULL, NULL OR false",
        "SELECT 1 = 1 AND 'a' = 'a' OR 1 / 0 = 1", "SELECT 2 + 3 * 4 - 1", "SELECT (2 + 3) * 4", "SELECT 10 - 5 - 2", "SELECT 2 * 3 % 4", "SELECT -2 ^ 2", "SELECT 7 % 4 * 2", "SELECT 1 + 1 || 'a'", "SELECT 'a' || 1 + 1", "SELECT 1 < 2 = true", "SELECT 1 BETWEEN 0 AND 2 AND true", "SELECT 'a' LIKE 'a' = true", "SELECT 'a' || 'b' LIKE 'ab'", "SELECT 1 IS NULL = false", "SELECT -1 IS NULL", "SELECT NOT NULL", "SELECT 5 & 3 | 8, 1 << 4 >> 2", "SELECT 5 & 3 + 1", "SELECT 6 # 3", "SELECT ~5", "SELECT @ -5", "SELECT |/ 16", "SELECT 5 !", "SELECT 'a' ~ 'A', 'a' ~* 'A'", "SELECT 'abc' ^@ 'ab'",
        "SELECT DATE '2024-01-01' - 1", "SELECT DATE '2024-01-31' - DATE '2024-01-01'", "SELECT 1 + DATE '2024-01-01'", "SELECT DATE '2024-01-01' + DATE '2024-01-01'", "SELECT DATE '2024-01-01' + TIME '10:00'", "SELECT TIMESTAMP '2024-01-02' - TIMESTAMP '2024-01-01'", "SELECT INTERVAL '1 day' * 2, 2 * INTERVAL '1 day'", "SELECT INTERVAL '1 day' + DATE '2024-01-01'", "SELECT DATE '2024-01-01' < TIMESTAMP '2024-01-01 00:00:01'", "SELECT DATE '2024-01-01' = '2024-01-01'::DATE", "SELECT (DATE '2024-01-01', DATE '2024-02-01') OVERLAPS (DATE '2024-01-15', DATE '2024-03-01')",
    ) + [
        "EXPLAIN SELECT 1 + 1 AS x FROM nothing", "EXPLAIN ANALYZE SELECT 1", "EXPLAIN", "DESCRIBE SELECT 1", "SHOW TABLES", "CREATE VIEW", "SELECT 1; SELECT 2", ";;SELECT 1", "SELECT 1;;", "(SELECT 1)", "((SELECT 1))", "(SELECT 1) UNION (SELECT 1)", "((SELECT 1) UNION ALL (SELECT 2)) ORDER BY 1", "(VALUES (1))", "(SELECT 1", "SELECT 1)", "SELECT (SELECT (SELECT 1))", "SELECT ((1))", "SELECT (1, 2)", "SELECT ()", "SELECT (1,)", "SELECT ROW()", "SELECT ROW(1)", "SELECT ROW(1, 2, 3) < ROW(1, 2, 4)", "SELECT (1, 2) < (1, 3), (1, NULL) = (1, NULL), (2, NULL) > (1, NULL)", "SELECT (1, 2) = (1, 2, 3)",
        "SELECT ARRAY[1, 2] = ARRAY[1, 2], ARRAY[1, 2] < ARRAY[1, 3]", "SELECT ARRAY[1, 2] || ARRAY[]::INT[]", "SELECT ARRAY[1, 2, 3][2], ARRAY[1][5], ARRAY[1][0]", "SELECT (ARRAY[1, 2, 3])[1:2], (ARRAY[1, 2, 3])[2:], (ARRAY[1, 2, 3])[:2]", "SELECT 1 = ANY (ARRAY[]::INT[]), 1 = ALL (ARRAY[]::INT[])", "SELECT NULL = ANY (ARRAY[1])", "SELECT 1 = ANY (ARRAY[2, NULL])", "SELECT array_agg(x) FROM (VALUES (1), (2)) t(x) WHERE x > 5", "SELECT ARRAY[1, 2]::TEXT[]", "SELECT ARRAY['1', '2']::INT[]", "SELECT ARRAY[1.5, 2]", "SELECT ARRAY[ARRAY[1], ARRAY[2]]", "SELECT ARRAY[[1], [2, 3]]",
        "SELECT CAST('2024-01-01' AS DATE) + 1", "SELECT CAST(1 AS VARCHAR(5))", "SELECT CAST('abc' AS CHAR(2))", "SELECT CAST(1.567 AS DECIMAL(5, 1))", "SELECT CAST(1 AS DOUBLE PRECISION)", "SELECT CAST(1.5 AS REAL)", "SELECT CAST('x' AS CHARACTER VARYING)", "SELECT CAST(1 AS INT8), CAST(1 AS INT2)", "SELECT 1::DECIMAL, 1.5::DECIMAL(3, 1), 1.55::NUMERIC(2, 1)", "SELECT CAST(100 AS DECIMAL(3, 1))", "SELECT CAST('1e3' AS DECIMAL(10, 2))", "SELECT CAST('2024-01-01 10:00' AS TIMESTAMP)", "SELECT CAST('2024-01-01' AS TIMESTAMP WITHOUT TIME ZONE)", "SELECT CAST('10:00' AS TIME)", "SELECT CAST(NULL AS INT) IS NULL", "SELECT CAST('t' AS BOOL)", "SELECT INT '5', FLOAT8 '1.5', TEXT 'x', BOOLEAN 'true'", "SELECT NUMERIC '1.50'",
        "WITH q AS (SELECT 1 AS a), r AS (SELECT a + 1 AS a FROM q) SELECT q.a, r.a FROM q, r", "WITH q AS (SELECT 1 AS a) SELECT (SELECT a FROM q) + (SELECT a FROM q)", "WITH q(a) AS (SELECT 1 UNION ALL SELECT 2) SELECT a FROM q WHERE a = (SELECT max(a) FROM q)", "WITH q AS (SELECT 1) SELECT * FROM q, (SELECT 2) s", "SELECT * FROM (WITH q AS (SELECT 1 AS a) SELECT a FROM q) s", "SELECT x FROM (SELECT 1 AS x UNION ALL SELECT 2) s ORDER BY x DESC LIMIT 1", "SELECT count(*) FROM (VALUES (1), (1), (2)) t(x) GROUP BY x ORDER BY 1", "SELECT x, count(*) FROM (VALUES (1), (1), (NULL), (NULL)) t(x) GROUP BY x ORDER BY x",
    ],
    # Texts, dates and others next to each other, in all places where both sides need the same type.
    "types": [
        f"SELECT {form}".replace("{x}", x).replace("{y}", y)
        for x, y in [("1", "'2'"), ("1.5", "'1.5'"), ("CAST(1.5 AS DOUBLE PRECISION)", "'2'"), ("true", "'true'"), ("DATE '2024-01-01'", "'2024-01-02'"), ("TIMESTAMP '2024-01-01 10:00:00'", "'2024-01-01'"), ("TIMESTAMP '2024-01-01 10:00:00'", "DATE '2024-01-01'"),
                     ("INTERVAL '1 day'", "'24 hours'"), ("TIME '10:00'", "'10:00'"), ("1", "2.5"), ("1", "CAST(2 AS DOUBLE PRECISION)"), ("1", "CAST(2 AS BIGINT)"), ("1", "true"), ("'a'", "1"), ("'a'", "NULL"), ("ARRAY[1]", "NULL"), ("ARRAY[1, 2]", "ARRAY[1.5]"), ("DATE '2024-01-01'", "1"), ("CAST('x' AS TEXT)", "1"), ("CAST('1' AS TEXT)", "1")]
        for form in ["{x} = {y}", "{y} < {x}", "{x} IN ({y}, {x})", "{x} BETWEEN {y} AND {y}", "{x} IS DISTINCT FROM {y}", "CASE WHEN true THEN {x} ELSE {y} END", "CASE WHEN true THEN {y} ELSE {x} END", "coalesce(NULL, {y}, {x})", "greatest({x}, {y})", "nullif({x}, {y})", "x FROM (SELECT {x} AS x UNION ALL SELECT {y}) q ORDER BY x",
                     "x FROM (VALUES ({x}), ({y})) q(x) ORDER BY x", "ARRAY[{x}, {y}]", "{x} = ANY (ARRAY[{y}])", "{x} + {y}", "{y} + {x}", "{x} - {y}", "{x} || {y}", "count(*) FROM (SELECT {x} AS x) a JOIN (SELECT {y} AS y) b ON a.x = b.y", "count(*) FROM (SELECT {x} AS x) a WHERE x IN (SELECT {y})", "count(*) FROM (SELECT {x} AS x) a JOIN (SELECT {y} AS x) b USING (x)", "CASE {x} WHEN {y} THEN 'same' ELSE 'other' END"]
    ],
}


def combined():
    """All combinations of some parts."""
    kinds = ["JOIN", "INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "CROSS JOIN", "NATURAL JOIN", "NATURAL LEFT JOIN", "NATURAL RIGHT JOIN", "NATURAL FULL JOIN", ","]
    conditions = ["", " ON t.a = u.a", " ON t.a < u.a", " ON false", " ON true", " USING (a)"]
    items = ["*", "a", "t.a, u.a", "t.*, d", "u.*", "count(*)", "coalesce(t.a, u.a) AS a, b, d", "a, count(*)", "a AS x, b, d"]
    ends = ["", " WHERE a = 1", " WHERE t.a = 2", " ORDER BY a", " GROUP BY a", " ORDER BY b, d"]
    for kind, condition, item, end in itertools.product(kinds, conditions, items, ends):
        yield "joins, combined", on_tables(f"SELECT {item} FROM t {kind} u{condition}{end}")[0]

    # What a name means that's an alias and a column.
    for item, clause in itertools.product(
        ["a AS b", "b AS a", "a + 1 AS a", "a AS x", "a AS x, b AS x", "a AS x, a AS x", "a, a", "count(*) AS a", "max(b) AS a, a AS x", "a AS c, c AS a", "*, a AS x", "*, a AS b", "1 AS a", "'z' AS b, a"],
        ["ORDER BY a", "ORDER BY b", "ORDER BY x", "ORDER BY x + 1", "ORDER BY a + 1", "ORDER BY -a", "ORDER BY t.a, 1", "ORDER BY 1, 2", "GROUP BY a", "GROUP BY b", "GROUP BY x", "GROUP BY 1", "GROUP BY a, b", "GROUP BY a ORDER BY a", "GROUP BY b ORDER BY b", "GROUP BY x ORDER BY x", "WHERE x = 1", "WHERE a = 1", "GROUP BY a HAVING a = 1", "GROUP BY x HAVING x = 1"],
    ):
        yield "aliases, combined", on_tables(f"SELECT {item} FROM t {clause}")[0]
        yield "aliases, combined", on_tables(f"SELECT DISTINCT {item} FROM t {clause}")[0]

    sets = ["ROLLUP (a, b)", "CUBE (a, b)", "GROUPING SETS ((a), (b))", "GROUPING SETS ((a, b), (a), ())", "a, ROLLUP (b)", "ROLLUP (a), CUBE (b)", "GROUPING SETS (a, ROLLUP (b))", "GROUPING SETS (CUBE (a), (b))", "GROUPING SETS ((a), (a), ())", "ROLLUP ((a, b), c)", "GROUPING SETS (())", "ROLLUP (a, a)", "1, ROLLUP (2)", "ROLLUP (1, 2)", "ROLLUP (a + 1, b)"]
    items = ["a, b, count(*)", "a, count(*), grouping(a)", "count(*), grouping(a, b)", "a, b", "sum(c)", "a + 1, b, count(*)", "grouping(a) + grouping(b), max(b)"]
    ends = ["", " HAVING a IS NULL", " HAVING grouping(a) = 1", " HAVING count(*) > 1", " ORDER BY 1, 2", " ORDER BY grouping(a), 1, 2"]
    for item, some, end in itertools.product(items, sets, ends):
        yield "grouping sets, combined", on_tables(f"SELECT {item} FROM t GROUP BY {some}{end}")[0]

    sides = ["SELECT a FROM t", "SELECT a FROM u", "SELECT 1", "SELECT 2.5", "SELECT NULL", "SELECT 'x'", "VALUES (1), (1)", "(SELECT a FROM t ORDER BY b LIMIT 2)"]
    operations = ["UNION", "UNION ALL", "INTERSECT", "INTERSECT ALL", "EXCEPT", "EXCEPT ALL"]
    for left, first, middle in itertools.product(sides, operations, sides):
        yield "sets, combined", on_tables(f"{left} {first} {middle}")[0]
        for second, right in [("UNION ALL", "SELECT 1"), ("INTERSECT", "SELECT 1"), ("EXCEPT", "SELECT 2")]:
            yield "sets, combined", on_tables(f"{left} {first} {middle} {second} {right} ORDER BY 1")[0]


class Queries:
    """Random queries over `t` and `u`. Many of them are wrong, because aggregates can be anywhere, and some names don't exist."""

    def __init__(self, seed):
        self.random = random.Random(seed)
        # What the query has right now, with numbers and with texts in it.
        self.numbers, self.texts = [], []

    def chance(self, percent):
        return self.random.random() * 100 < percent

    def some(self, make, most):
        return ", ".join(make() for _ in range(self.random.randint(1, most)))

    def name(self):
        if self.chance(6):
            return self.random.choice(["a", "b", "d", "t.a", "t.b", "u.a", "x", "y", "s.a", "s.x", "A", '"a"', '"X"', "z"])
        return self.random.choice([*self.numbers, *self.numbers, *self.texts, "1"])

    def text(self):
        return self.random.choice([*self.texts, *self.texts, "'b'"])

    def number(self, depth):
        if depth == 0 or self.chance(45):
            return self.random.choice([*self.numbers, *self.numbers, *self.numbers, "1", "2", "0", "NULL", "1.5"]) if self.chance(97) else self.name()
        make = self.random.choice([
            lambda: f"{self.number(depth - 1)} {self.random.choice('+-*')} {self.number(depth - 1)}", lambda: f"coalesce({self.number(depth - 1)}, {self.number(depth - 1)})", lambda: f"abs({self.number(depth - 1)})",
            lambda: f"CASE WHEN {self.condition(depth - 1)} THEN {self.number(depth - 1)} ELSE {self.number(depth - 1)} END", lambda: f"({self.number(depth - 1)})", lambda: f"(SELECT {self.aggregate(depth - 1)} FROM {self.random.choice('tu')})",
            lambda: f"(SELECT max(u.a) FROM u WHERE u.a {self.random.choice(['=', '<', '<>'])} {self.number(0)})", lambda: f"length({self.text()})", lambda: self.aggregate(depth - 1) if self.chance(20) else f"{self.number(0)} % 2",
        ])
        return make()

    def aggregate(self, depth):
        call = self.random.choice(["count(*)", "count({})", "sum({})", "max({})", "min({})", "count(DISTINCT {})", "avg({})", f"max({self.text()})", f"min({self.text()})"]).format(self.number(depth))
        return call + (f" FILTER (WHERE {self.condition(0)})" if self.chance(10) else "")

    def window(self):
        number, text = self.number(0), self.text()
        if self.chance(40):
            # The order of rows with the same key makes a difference for these, but hardly any have the same keys then.
            call = self.random.choice(["row_number()", f"lag({text})", f"first_value({text})", f"sum({number})"])
            order = ", ".join([*self.texts, *self.numbers])
            return f"{call} OVER (" + self.random.choice(["", f"PARTITION BY {number} "]) + f"ORDER BY {order}" + self.random.choice(["", " DESC", " ROWS BETWEEN 1 PRECEDING AND CURRENT ROW"]) + ")"
        call = self.random.choice(["rank()", "dense_rank()", f"sum({number})", "count(*)", f"max({number})"])
        over = self.random.choice(["", f"ORDER BY {text}", f"PARTITION BY {number} ORDER BY {text}", f"ORDER BY {number}, {text} DESC", f"PARTITION BY {number}", f"ORDER BY {self.name()}"])
        return f"{call} OVER ({over})"

    def condition(self, depth):
        make = self.random.choice([
            lambda: f"{self.number(depth)} {self.random.choice(['=', '<', '>=', '<>'])} {self.number(depth)}", lambda: f"{self.name()} IS {self.random.choice(['', 'NOT '])}NULL", lambda: f"{self.text()} {self.random.choice(['=', '<', 'LIKE'])} 'b'",
            lambda: f"{self.number(0)} {self.random.choice(['', 'NOT '])}IN (SELECT {self.random.choice(['a', 'a', 'u.a', '1'])} FROM {self.random.choice('tu')}{self.random.choice(['', ' WHERE a IS NOT NULL'])})",
            lambda: f"{self.random.choice(['', 'NOT '])}EXISTS (SELECT 1 FROM u WHERE u.a = {self.number(0)})", lambda: f"{self.number(0)} BETWEEN 1 AND 2", lambda: f"{self.number(0)} IN (1, 2)",
            lambda: f"{self.condition(depth - 1)} {self.random.choice(['AND', 'OR'])} {self.condition(depth - 1)}" if depth > 0 else "true", lambda: f"NOT ({self.condition(depth - 1)})" if depth > 0 else f"{self.number(0)} = 1",
        ])
        return make()

    def item(self):
        kind = self.random.randrange(20)
        if kind < 2:
            return self.random.choice(["*", "t.*", "u.*", "s.*"])
        expr = self.name() if kind < 9 else self.number(2) if kind < 14 else self.aggregate(1) if kind < 18 else self.window()
        return expr + (f" AS {self.random.choice(['x', 'x', 'y', 'a', 'b', 'z'])}" if self.chance(40) else "")

    def table(self, depth):
        """A table, and the names that it has: those of numbers, and those of texts."""
        kind = self.random.randrange(12)
        if kind < 5 or depth == 0:
            return self.random.choice([("t", ["a", "c", "t.a"], ["b", "t.b"])] * 3 + [
                ("u", ["a", "u.a"], ["d", "u.d"]), ("t AS s", ["a", "s.a", "s.c"], ["b", "s.b"]), ("u s", ["a", "s.a"], ["d"]), ("t s(x, y)", ["x", "c", "s.x"], ["y", "s.y"])])
        if kind < 10:
            join = self.random.choice(["JOIN", "JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "CROSS JOIN", "NATURAL JOIN"])
            self.numbers, self.texts = ["t.a", "u.a", "c"], ["b", "d", "t.b"]
            on = "" if join in ["CROSS JOIN", "NATURAL JOIN"] else self.random.choice([" ON t.a = u.a", " ON t.a = u.a", " USING (a)", " USING (a)", f" ON {self.condition(0)}"])
            is_merged = on == " USING (a)" or join == "NATURAL JOIN"
            return f"t {join} u{on}", self.numbers + (["a", "a"] if is_merged else []), self.texts
        # Its columns have names that are known.
        self_before = self.numbers, self.texts
        inner = self.query(depth - 1)
        self.numbers, self.texts = self_before
        if self.chance(50):
            return f"({inner}) {self.random.choice(['s', 'AS s', 'AS s(x)', 't'])}", ["x", "s.x", "a"], ["b", "y"]
        some, numbers, texts = self.table(0)
        return f"(SELECT {numbers[0]} AS x, {texts[0]} AS y, count(*) AS a FROM {some} GROUP BY {numbers[0]}, {texts[0]}) s", ["x", "a", "s.x", "s.a"], ["y", "s.y"]

    def query(self, depth=2):
        before = self.numbers, self.texts
        table, self.numbers, self.texts = self.table(depth)
        names = self.numbers, self.texts
        if self.chance(8):
            table += f", {self.random.choice(['u y', 't x'])}"
            self.numbers, self.texts = [name for name in self.numbers if "." in name] or ["y.a", "x.a"], [name for name in self.texts if "." in name] or ["y.d", "x.b"]
        distinct = self.random.choice([""] * 9 + ["DISTINCT ", "DISTINCT ", "ALL "])
        where = f" WHERE {self.condition(1)}" if self.chance(30) else ""
        having = f" HAVING {self.condition(1) if self.chance(50) else self.aggregate(0) + ' > 1'}" if self.chance(10) else ""
        if self.chance(35):
            # Mostly, everything else only uses the keys, or it's within an aggregate.
            keys = self.random.sample([*self.numbers, *self.texts], self.random.randint(1, 2))
            by = ", ".join(keys)
            by = self.random.choice([by] * 6 + [f"ROLLUP ({by})", f"CUBE ({by})", f"GROUPING SETS (({by}), ())", "1", "1, 2", "()"])
            items = [*keys, *(self.aggregate(1) for _ in range(self.random.randint(0, 2)))]
            if self.chance(20):
                items.append(self.item())
            self.random.shuffle(items)
            items = ", ".join(item + (f" AS {self.random.choice('xyabz')}" if self.chance(25) and "AS" not in item else "") for item in items)
            query = f"SELECT {distinct}{items} FROM {table}{where} GROUP BY {by}{having}"
            orders = [*keys, "count(*)", "1", self.aggregate(0)]
        else:
            query = f"SELECT {distinct}{self.some(self.item, 3)}" + (f" FROM {table}" if not self.chance(2) else "") + where + having
            orders = [*self.numbers, *self.texts, "1", self.number(1)]
        if depth > 0 and self.chance(10):
            query += f" {self.random.choice(['UNION', 'UNION ALL', 'INTERSECT', 'EXCEPT'])} {self.query(0)}"
        self.numbers, self.texts = names
        if self.chance(50):
            key = lambda: (self.random.choice(orders) if self.chance(90) else self.random.choice(["x", "2", "3", self.name(), self.aggregate(0)])) + self.random.choice(["", "", " DESC", " NULLS FIRST", " DESC NULLS LAST"])
            query += f" ORDER BY {self.some(key, 3)}"
        self.numbers, self.texts = before
        return query + (f" LIMIT {self.random.choice('0123')}" if self.chance(8) else "") + (" OFFSET 1" if self.chance(4) else "")

    def next(self):
        query = self.query()
        if self.chance(10):
            query = f"WITH {self.random.choice(['x', 't', 's'])}{self.random.choice(['', '(a, b)', '(x)'])} AS ({self.query(1)}) {self.query(1)}" if self.chance(70) else f"SELECT * FROM ({query}) q"
        return on_tables(query)[0]


def questions(count, seed):
    """All of them, with what they're about."""
    for name, queries in WRITTEN.items():
        yield from ((f"syntax: {name}", query) for query in queries)
    yield from ((f"syntax: {name}", query) for name, query in combined())
    queries = Queries(seed)
    yield from (("syntax: random", queries.next()) for _ in range(count))
