#!/usr/bin/env python3
"""What small queries return in PostgreSQL, DuckDB, DataFusion and our engine, for research/20261223-sql-semantics.md.

    scripts/semantics/compare.py [part of a name]

PostgreSQL has to run already, see local/tools/postgres/run.sh. The engine is target/debug/sqlasm, or whatever SQLASM says.
"""
import csv, io, os, pathlib, subprocess, sys
from concurrent.futures import ThreadPoolExecutor

ROOT = pathlib.Path(__file__).resolve().parents[2]
TOOLS = ROOT / "local/tools"
SQLASM = os.environ.get("SQLASM", str(ROOT / "target/debug/sqlasm"))

INTS = "(VALUES (1), (NULL), (3), (2)) t(x)"
LARGE = "(VALUES (2147483647), (1)) t(x)"
GROUPED = "(VALUES (1, 1, 10), (1, 2, 20), (2, NULL, 30), (NULL, 1, 40)) t(a, b, x)"
JSON = "(SELECT CAST('{\"x\": 7, \"s\": \"abc\", \"t\": \"7\", \"b\": true, \"z\": null, \"o\": {\"y\": 1}}' AS {json}) AS n) t"
# The name, the query, and the one for PostgreSQL if it has to be written in another way there.
CASES = [
    ("order: nulls", f"SELECT x FROM {INTS} ORDER BY x"),
    ("order: nulls with DESC", f"SELECT x FROM {INTS} ORDER BY x DESC"),
    ("order: ORDER BY -1", f"SELECT x FROM {INTS} ORDER BY -1"),
    ("order: alias or column, x + 0", "SELECT -x AS x FROM (VALUES (1), (2)) t(x) ORDER BY x + 0"),
    ("order: alias or column, x", "SELECT -x AS x FROM (VALUES (1), (2)) t(x) ORDER BY x"),
    ("order: alias in HAVING", "SELECT y AS z, count(*) FROM (VALUES (1)) t(y) GROUP BY y HAVING z > 0"),
    ("order: text", "SELECT s FROM (VALUES ('z'), ('é'), ('B'), ('a'), ('')) t(s) ORDER BY s"),
    ("order: alias or column in GROUP BY", "SELECT x % 2 AS x, count(*) FROM (VALUES (1), (2), (3)) t(x) GROUP BY x ORDER BY 1, 2"),
    ("order: alias or column in HAVING", "SELECT -x AS x, count(*) FROM (VALUES (1), (2)) t(x) GROUP BY x HAVING x > 0 ORDER BY 1"),
    ("order: two columns of the same name in a result", "SELECT 1 AS x, 2 AS x"),
    ("order: LIMIT '1'", f"SELECT x FROM {INTS} ORDER BY x LIMIT '1'"),
    ("order: COUNT(DISTINCT) of nulls, DISTINCT of nulls", "SELECT count(DISTINCT x), (SELECT count(*) FROM (SELECT DISTINCT x FROM (VALUES (CAST(NULL AS INTEGER)), (NULL)) t(x)) t) FROM (VALUES (CAST(NULL AS INTEGER)), (NULL)) t(x)"),
    ("order: ORDER BY ALL", f"SELECT x FROM {INTS} ORDER BY ALL"),
    ("order: DISTINCT with another key", "SELECT DISTINCT a FROM (VALUES (1, 2), (1, 3)) t(a, b) ORDER BY b"),
    ("order: DISTINCT with the same expression", "SELECT DISTINCT a + 1 FROM (VALUES (2), (1), (1)) t(a) ORDER BY a + 1"),
    ("order: LIMIT 1.7", f"SELECT x FROM {INTS} ORDER BY x LIMIT 1.7"),
    ("numbers: INTEGER + INTEGER overflows", f"SELECT x + 1 FROM {LARGE}"),
    ("numbers: sum of INTEGER beyond 32 bits", "SELECT sum(x) FROM (VALUES (2147483647), (2147483647)) t(x)"),
    ("numbers: sum of BIGINT beyond 64 bits", "SELECT sum(x) FROM (VALUES (9223372036854775807), (1)) t(x)"),
    ("numbers: sum(x + 5) with a large x", f"SELECT sum(x + 5) FROM {LARGE}"),
    ("numbers: avg of INTEGER", "SELECT avg(x) FROM (VALUES (1), (2), (2)) t(x)"),
    ("numbers: avg of a decimal", "SELECT avg(x) FROM (VALUES (1.50), (2.25), (2.25)) t(x)"),
    ("numbers: 5 / 2", "SELECT 5 / 2"),
    ("numbers: -7 / 2", "SELECT -7 / 2"),
    ("numbers: 1 / 0", "SELECT 1 / 0"),
    ("numbers: 1.5 / 0", "SELECT 1.5 / 0"),
    ("numbers: a float / 0", "SELECT CAST(1 AS DOUBLE PRECISION) / 0"),
    ("numbers: decimal / decimal", "SELECT 0.3 / 0.1, 1.0 / 3.0"),
    ("numbers: -7 % 3", "SELECT -7 % 3"),
    ("numbers: 1 % 0", "SELECT 1 % 0"),
    ("numbers: 7.5 % 0 with floats, decimals in PostgreSQL", "SELECT CAST(7.5 AS DOUBLE PRECISION) % 0", "SELECT 7.5 % 0"),
    ("numbers: 1.5 * 1.5", "SELECT 1.5 * 1.5"),
    ("numbers: 2.5 and 1.5 to whole numbers", "SELECT CAST(2.5 AS INTEGER), CAST(1.5 AS INTEGER), CAST(-2.5 AS INTEGER)"),
    ("numbers: the same from floats", "SELECT CAST(CAST(2.5 AS DOUBLE PRECISION) AS INTEGER), CAST(CAST(1.5 AS DOUBLE PRECISION) AS INTEGER), CAST(CAST(-2.5 AS DOUBLE PRECISION) AS INTEGER)"),
    ("numbers: 1e300 to FLOAT", "SELECT CAST(CAST(1e300 AS DOUBLE PRECISION) AS REAL)"),
    ("numbers: FLOAT = 0.1", "SELECT f = 0.1 FROM (SELECT CAST(0.1 AS REAL) AS f) t"),
    ("numbers: float overflow", "SELECT x * x FROM (SELECT CAST(1e200 AS DOUBLE PRECISION) AS x) t"),
    ("numbers: true = 1", "SELECT b = 1 FROM (SELECT true AS b) t"),
    ("numbers: sum of true", "SELECT sum(b) FROM (VALUES (true), (false), (true)) t(b)"),
    ("numbers: round of floats", "SELECT round(CAST(2.5 AS DOUBLE PRECISION)), round(CAST(-2.5 AS DOUBLE PRECISION))"),
    ("numbers: round(2.345, 2), round(1234.5, -2)", "SELECT round(2.345, 2), round(1234.5, -2)"),
    ("numbers: floor of a decimal", "SELECT floor(2.5), ceil(2.5)"),
    ("numbers: abs of the smallest", "SELECT abs(x) FROM (SELECT CAST(-2147483648 AS INTEGER) AS x) t"),
    ("numbers: aggregates of no rows", f"SELECT sum(x), min(x), avg(x), count(x) FROM {INTS} WHERE x > 5"),
    ("numbers: stddev of one value", "SELECT stddev(x), stddev_pop(x) FROM (VALUES (5)) t(x)"),
    ("types: INTEGER + 1, decimal * decimal, decimal / decimal", "SELECT typeof(x + 1), typeof(d * d), typeof(d / d) FROM (SELECT CAST(1 AS INTEGER) AS x, CAST(1 AS DECIMAL(15, 2)) AS d) t", "SELECT pg_typeof(x + 1), pg_typeof(d * d), pg_typeof(d / d) FROM (SELECT CAST(1 AS INTEGER) AS x, CAST(1 AS DECIMAL(15, 2)) AS d) t"),
    ("types: FLOAT + 1.5, extract, CASE with 1 and 1.5", "SELECT typeof(f + 1.5), typeof(extract(year FROM d)), typeof(CASE WHEN f > 0 THEN 1 ELSE 1.5 END) FROM (SELECT CAST(1 AS REAL) AS f, DATE '2024-01-01' AS d) t", "SELECT pg_typeof(f + 1.5), pg_typeof(extract(year FROM d)), pg_typeof(CASE WHEN f > 0 THEN 1 ELSE 1.5 END) FROM (SELECT CAST(1 AS REAL) AS f, DATE '2024-01-01' AS d) t"),
    ("types: avg of a decimal, sum of BIGINT", "SELECT typeof(avg(d)), typeof(sum(b)) FROM (SELECT CAST(1 AS DECIMAL(15, 2)) AS d, CAST(1 AS BIGINT) AS b) t", "SELECT pg_typeof(avg(d)), pg_typeof(sum(b)) FROM (SELECT CAST(1 AS DECIMAL(15, 2)) AS d, CAST(1 AS BIGINT) AS b) t"),
    ("numbers: 5 // 2", "SELECT 5 // 2"),
    ("nan: compared", "SELECT x = x, x > 100, x < 100 FROM (SELECT CAST('NaN' AS DOUBLE PRECISION) AS x) t"),
    ("nan: max and min", "SELECT max(x), min(x) FROM (SELECT CAST(s AS DOUBLE PRECISION) AS x FROM (VALUES ('NaN'), ('1')) t(s)) t"),
    ("nan: to INTEGER", "SELECT CAST(x AS INTEGER) FROM (SELECT CAST('NaN' AS DOUBLE PRECISION) AS x) t"),
    ("nan: a group of -0 and 0", "SELECT x FROM (SELECT CAST(s AS DOUBLE PRECISION) AS x FROM (VALUES ('-0'), ('0')) t(s)) t GROUP BY x"),
    ("nan: 0 = -0", "SELECT count(*) FROM (SELECT CAST(s AS DOUBLE PRECISION) AS x FROM (VALUES ('0'), ('-0')) t(s) GROUP BY 1) t"),
    ("text: 'a' || NULL", "SELECT 'a' || s FROM (SELECT CAST(NULL AS VARCHAR) AS s) t"),
    ("text: concat with null", "SELECT concat('a', NULL, 'b')"),
    ("text: 'a' || 1.50, 'a' || true", "SELECT 'a' || x, 'a' || b FROM (SELECT 1.50 AS x, true AS b) t"),
    ("text: a float as text", "SELECT CAST(x AS VARCHAR), CAST(y AS VARCHAR) FROM (SELECT CAST(1 AS DOUBLE PRECISION) AS x, CAST(1e20 AS DOUBLE PRECISION) AS y) t"),
    ("text: .5 as text", "SELECT CAST(x AS VARCHAR) FROM (SELECT CAST(0.5 AS DECIMAL(3, 2)) AS x) t"),
    ("text: '2.5' to INTEGER", "SELECT CAST(s AS INTEGER) FROM (SELECT '2.5' AS s) t"),
    ("text: ' 7 ' to INTEGER", "SELECT CAST(s AS INTEGER) FROM (SELECT ' 7 ' AS s) t"),
    ("text: 'abc' to INTEGER", "SELECT CAST(s AS INTEGER) FROM (SELECT 'abc' AS s) t"),
    ("text: 'yes' to BOOLEAN", "SELECT CAST(s AS BOOLEAN) FROM (SELECT 'yes' AS s) t"),
    ("text: text = number", "SELECT s = 7 FROM (SELECT CAST('7' AS VARCHAR) AS s) t"),
    ("text: upper of ß and ﬁ", "SELECT upper('straße ﬁ'), lower('İ'), lower('ΣΑΣ')"),
    ("text: LIKE with \\", "SELECT 'a%b' LIKE 'a\\%b', 'axb' LIKE 'a\\%b'"),
    ("text: LIKE, ends with ESCAPE", "SELECT s LIKE 'a#' ESCAPE '#' FROM (SELECT 'a#' AS s) t"),
    ("text: LIKE, ESCAPE ''", "SELECT s LIKE 'a\\%' ESCAPE '' FROM (SELECT 'a\\b' AS s) t"),
    ("text: ILIKE", "SELECT 'İ' ILIKE 'i', 'ς' ILIKE 'Σ', 'ſ' ILIKE 's', 'É' ILIKE 'é'"),
    ("text: length and _", "SELECT length('é'), 'é' LIKE '_'"),
    ("text: substring before the start", "SELECT substring('hello' FROM -1 FOR 4), substring('hello' FROM 0 FOR 3)"),
    ("text: substring, positions that aren't constant", "SELECT substring('hello' FROM x FOR x) FROM (VALUES (2)) t(x)"),
    ("text: substring, negative length", "SELECT substring('hello' FROM 3 FOR -1)"),
    ("text: '' is null", "SELECT '' IS NULL"),
    ("text: \\w", "SELECT regexp_replace('Müller', '\\w+', '#')"),
    ("text: CASE with text and numbers", "SELECT CASE WHEN x = 1 THEN 'a' ELSE x END FROM (VALUES (1), (2)) t(x)"),
    ("dates: date + interval", "SELECT DATE '2024-01-31' + INTERVAL '1' MONTH"),
    ("dates: date + hours", "SELECT DATE '2024-01-31' + INTERVAL '5' HOUR"),
    ("dates: date + 1, difference", "SELECT DATE '2024-01-31' + 1, DATE '2024-03-01' - DATE '2024-02-01'"),
    ("dates: date + BIGINT", "SELECT DATE '2024-01-31' + CAST(1 AS BIGINT)"),
    ("dates: number to date", "SELECT CAST(15901 AS DATE)"),
    ("dates: extract", "SELECT extract(year FROM DATE '2024-01-31'), extract(dow FROM DATE '2024-02-04')"),
    ("dates: 24:00", "SELECT TIMESTAMP '2024-01-31 24:00:00'"),
    ("dates: timestamp to date", "SELECT CAST(TIMESTAMP '1969-12-31 23:59:59.9' AS DATE)"),
    ("dates: timestamp with a time zone", "SELECT CAST('2024-01-31 10:00:00+02:00' AS TIMESTAMP)"),
    ("dates: difference of timestamps", "SELECT TIMESTAMP '2024-01-02 03:00:00' - TIMESTAMP '2024-01-01 00:00:00'"),
    ("dates: date = timestamp", "SELECT DATE '2024-01-31' = TIMESTAMP '2024-01-31 00:00:00'"),
    ("dates: date = text", "SELECT d = '2024-01-31' FROM (SELECT DATE '2024-01-31' AS d) t"),
    ("dates: median, percentile_disc in PostgreSQL", "SELECT median(d) FROM (VALUES (DATE '2024-01-01'), (DATE '2024-01-02')) t(d)", "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY d) FROM (VALUES (DATE '2024-01-01'), (DATE '2024-01-02')) t(d)"),
    ("errors: a row that another condition rules out", "SELECT x FROM (VALUES (1), (0)) t(x) WHERE 10 % x = 0 AND x <> 0"),
    ("errors: a cast, ruled out by a join", "SELECT a.k FROM (VALUES (1, '7'), (2, 'abc')) a(k, s) JOIN (VALUES (1), (3)) b(k) ON a.k = b.k WHERE CAST(a.s AS INTEGER) > 5"),
    ("errors: a cast as the key of a join", "SELECT a.k FROM (VALUES (1, '7'), (2, 'abc')) a(k, s) JOIN (VALUES (7)) b(k) ON CAST(a.s AS INTEGER) = b.k"),
    ("errors: a subquery with several rows", f"SELECT (SELECT x FROM {INTS})"),
    ("joins: FROM a, b JOIN c ON a.k = c.k", "SELECT count(*) FROM (VALUES (1)) a(k), (VALUES (1)) b(k) JOIN (VALUES (1)) c(k) ON a.k = c.k"),
    ("joins: the same table twice", "WITH t AS (SELECT 1 AS k) SELECT count(*) FROM t, t"),
    ("joins: JOIN without ON", "SELECT count(*) FROM (VALUES (1)) a(k) JOIN (VALUES (1), (2)) b(k)"),
    ("joins: NaN = NaN, null = null", "SELECT count(*) FROM (SELECT CAST(s AS DOUBLE PRECISION) AS x FROM (VALUES ('NaN'), (NULL)) t(s)) a JOIN (SELECT CAST(s AS DOUBLE PRECISION) AS x FROM (VALUES ('NaN'), (NULL)) t(s)) b ON a.x = b.x"),
    ("subqueries: NOT IN with a null", f"SELECT 5 NOT IN (SELECT x FROM {INTS})"),
    ("subqueries: two columns of the same name", "SELECT x FROM (SELECT 1 AS x, 2 AS x) t"),
    ("subqueries: ORDER BY in FROM", f"SELECT x FROM (SELECT x FROM {INTS} ORDER BY x DESC NULLS LAST) t"),
    ("subqueries: an outer aggregate", "SELECT k, (SELECT max(a.x) + count(*) FROM (VALUES (1), (2)) b(y)) FROM (VALUES (1, 5), (1, 6)) a(k, x) GROUP BY k"),
    ("sets: types of 1, 1.5", "SELECT 1 AS a UNION ALL SELECT 1.5 ORDER BY 1"),
    ("sets: number and text", "SELECT 1 UNION ALL SELECT 'a'"),
    ("sets: INTERSECT comes first", "SELECT 1 UNION SELECT 2 INTERSECT SELECT 3"),
    ("sets: EXCEPT ALL", "SELECT count(*) FROM (SELECT x FROM (VALUES (1), (1), (1), (2)) t(x) EXCEPT ALL SELECT 1) t"),
    ("sets: nulls are equal", "SELECT NULL INTERSECT SELECT NULL"),
    ("json: -> and ->>", f"SELECT n->'s', n->>'s', n->'z', n->>'z', n->'nothing' FROM {JSON}"),
    ("json: (n->'x') > 5", f"SELECT (n->'x') > 5 FROM {JSON}"),
    ("json: n->'x' > 5 without brackets", f"SELECT n->'x' > 5 FROM {JSON}"),
    ("json: string > 5", f"SELECT (n->'s') > 5 FROM {JSON}"),
    ("json: = 'abc'", f"SELECT (n->'s') = 'abc' FROM {JSON}"),
    ("json: = '\"abc\"'", f"SELECT (n->'s') = '\"abc\"' FROM {JSON}"),
    ("json: = '7'", f"SELECT (n->'x') = '7', (n->'t') = '7' FROM {JSON}"),
    ("json: ->> = text", f"SELECT (n->>'s') = 'abc', (n->>'x') = '7' FROM {JSON}"),
    ("json: ->> = 7", f"SELECT (n->>'x') = 7 FROM {JSON}"),
    ("json: ->> and ::", f"SELECT n->>'x'::INTEGER FROM {JSON}"),
    ("json: number to INTEGER", f"SELECT CAST(n->'x' AS INTEGER) FROM {JSON}"),
    ("json: string \"7\" to INTEGER", f"SELECT CAST(n->'t' AS INTEGER) FROM {JSON}"),
    ("json: string \"abc\" to INTEGER", f"SELECT CAST(n->'s' AS INTEGER) FROM {JSON}"),
    ("json: true to INTEGER", f"SELECT CAST(n->'b' AS INTEGER) FROM {JSON}"),
    ("json: null to INTEGER", f"SELECT CAST(n->'z' AS INTEGER) FROM {JSON}"),
    ("json: 2.5 to INTEGER", "SELECT CAST(CAST('2.5' AS {json}) AS INTEGER), CAST(CAST('3.5' AS {json}) AS INTEGER)"),
    ("json: to text", f"SELECT CAST(n->'s' AS VARCHAR) FROM {JSON}"),
    ("json: 10 < 9", "SELECT CAST('10' AS {json}) < CAST('9' AS {json})"),
    ("json: 1 = 1.0", "SELECT CAST('1' AS {json}) = CAST('1.0' AS {json})"),
    ("json: CASE with text", f"SELECT CASE WHEN true THEN n->'s' ELSE 'x y' END FROM {JSON}"),
    ("groups: ROLLUP", f"SELECT a, b, sum(x) FROM {GROUPED} GROUP BY ROLLUP (a, b) ORDER BY 1, 2, 3"),
    ("groups: CUBE", f"SELECT a, b, sum(x) FROM {GROUPED} GROUP BY CUBE (a, b) ORDER BY 1, 2, 3"),
    ("groups: nulls as keys", f"SELECT a, b, grouping(a), grouping(b), grouping(a, b), grouping(b, a), count(*) FROM {GROUPED} GROUP BY ROLLUP (a, b) ORDER BY 5, 1, 2"),
    ("groups: no rows", f"SELECT a, sum(x), count(*) FROM {GROUPED} WHERE x > 100 GROUP BY ROLLUP (a)"),
    ("groups: no rows without the total", f"SELECT a, sum(x), count(*) FROM {GROUPED} WHERE x > 100 GROUP BY GROUPING SETS ((a), (a, b))"),
    ("groups: no rows, two totals", f"SELECT sum(x), count(*) FROM {GROUPED} WHERE x > 100 GROUP BY GROUPING SETS ((), ())"),
    ("groups: GROUP BY ()", f"SELECT 1 FROM {GROUPED} WHERE x > 100 GROUP BY ()"),
    ("groups: GROUP BY (), a", f"SELECT a, count(*) FROM {GROUPED} GROUP BY (), a ORDER BY 1"),
    ("groups: GROUP BY (a, b)", f"SELECT a, b, count(*) FROM {GROUPED} GROUP BY (a, b) ORDER BY 1, 2"),
    ("groups: the same set twice", f"SELECT a, count(*) FROM {GROUPED} GROUP BY GROUPING SETS ((a), (a)) ORDER BY 1"),
    ("groups: ROLLUP (a, a)", f"SELECT a, count(*) FROM {GROUPED} GROUP BY ROLLUP (a, a) ORDER BY 1, 2"),
    ("groups: ROLLUP (a), a", f"SELECT a, grouping(a), count(*) FROM {GROUPED} GROUP BY ROLLUP (a), a ORDER BY 1, 2"),
    ("groups: ROLLUP (a), CUBE (b)", f"SELECT a, b, count(*) FROM {GROUPED} GROUP BY ROLLUP (a), CUBE (b) ORDER BY 1, 2, 3"),
    ("groups: ROLLUP ((a, b), c)", f"SELECT a, b, x, count(*) FROM {GROUPED} GROUP BY ROLLUP ((a, b), x) ORDER BY 1, 2, 3, 4"),
    ("groups: GROUPING SETS (ROLLUP (a), b)", f"SELECT a, b, count(*) FROM {GROUPED} GROUP BY GROUPING SETS (ROLLUP (a), b) ORDER BY 1, 2, 3"),
    ("groups: GROUPING SETS (ROLLUP ((a, b)), CUBE (b))", f"SELECT a, b, count(*) FROM {GROUPED} GROUP BY GROUPING SETS (ROLLUP ((a, b)), CUBE (b)) ORDER BY 1, 2, 3"),
    ("groups: GROUPING SETS (GROUPING SETS (a), b)", f"SELECT a, b, count(*) FROM {GROUPED} GROUP BY GROUPING SETS (GROUPING SETS (a), b) ORDER BY 1, 2, 3"),
    ("groups: expressions over keys", f"SELECT a + 1, coalesce(a, 0), a IS NULL, count(*) FROM {GROUPED} GROUP BY ROLLUP (a) ORDER BY 1, 4"),
    ("groups: expressions as keys", f"SELECT a + 1, count(*) FROM {GROUPED} GROUP BY ROLLUP (a + 1) ORDER BY 1, 2"),
    ("groups: a and a + 1 as keys", f"SELECT a, a + 1, count(*) FROM {GROUPED} GROUP BY CUBE (a, a + 1) ORDER BY 1, 2, 3"),
    ("groups: a + 1 as a key, and a in another set", f"SELECT a + 1, count(*) FROM {GROUPED} GROUP BY GROUPING SETS ((a), (a + 1)) ORDER BY 1, 2"),
    ("groups: constants as keys", f"SELECT 'x', count(*) FROM {GROUPED} GROUP BY ROLLUP (1)"),
    ("groups: constants of a subquery as keys", f"SELECT k, count(*) FROM (SELECT 'x' AS k FROM {GROUPED}) t GROUP BY ROLLUP (k)"),
    ("groups: constants of a subquery with WHERE", f"SELECT k, count(*) FROM (SELECT 5 AS k FROM {GROUPED}) t WHERE k = 5 GROUP BY ROLLUP (k)"),
    ("groups: an alias and a position", f"SELECT a AS k, b, count(*) FROM {GROUPED} GROUP BY ROLLUP (k, 2) ORDER BY 1, 2, 3"),
    ("groups: HAVING grouping", f"SELECT a, b, count(*) FROM {GROUPED} GROUP BY ROLLUP (a, b) HAVING grouping(b) = 1 ORDER BY 1"),
    ("groups: ORDER BY grouping", f"SELECT a, count(*) FROM {GROUPED} GROUP BY ROLLUP (a) ORDER BY grouping(a) DESC, a"),
    ("groups: HAVING a > 1", f"SELECT a, count(*) FROM {GROUPED} GROUP BY ROLLUP (a) HAVING a > 1 ORDER BY 1"),
    ("groups: DISTINCT", f"SELECT DISTINCT a FROM {GROUPED} GROUP BY ROLLUP (a, b) ORDER BY 1"),
    ("groups: LIMIT", f"SELECT a, b, sum(x) FROM {GROUPED} GROUP BY ROLLUP (a, b) ORDER BY 3 DESC, 1, 2 LIMIT 3"),
    ("groups: grouping without ROLLUP", f"SELECT a, grouping(a), count(*) FROM {GROUPED} GROUP BY a ORDER BY 1"),
    ("groups: grouping of something that isn't a key", f"SELECT grouping(x) FROM {GROUPED} GROUP BY ROLLUP (a)"),
    ("groups: grouping without GROUP BY", f"SELECT grouping(x) FROM {GROUPED}"),
    ("groups: grouping of an expression", f"SELECT grouping(a + 1), count(*) FROM {GROUPED} GROUP BY ROLLUP (a + 1) ORDER BY 1, 2"),
    ("groups: grouping within an aggregate", f"SELECT sum(grouping(a)) FROM {GROUPED} GROUP BY ROLLUP (a)"),
    ("groups: grouping in WHERE", f"SELECT a FROM {GROUPED} WHERE grouping(a) = 0 GROUP BY ROLLUP (a)"),
    ("groups: type of grouping", f"SELECT DISTINCT typeof(grouping(a)) FROM {GROUPED} GROUP BY ROLLUP (a)", f"SELECT DISTINCT pg_typeof(grouping(a)) FROM {GROUPED} GROUP BY ROLLUP (a)"),
    ("groups: grouping in a subquery", f"SELECT a, (SELECT grouping(a)), (SELECT max(y) + grouping(a) FROM (VALUES (1), (2)) u(y)) FROM {GROUPED} GROUP BY ROLLUP (a) ORDER BY 1, 2"),
    ("groups: count(DISTINCT)", f"SELECT a, count(DISTINCT x), sum(DISTINCT x) FROM {GROUPED} GROUP BY ROLLUP (a) ORDER BY 1, 2"),
    ("groups: a total that doesn't fit", "SELECT k, sum(x) FROM (VALUES (1, 9223372036854775807), (2, 9223372036854775807)) t(k, x) GROUP BY ROLLUP (k)"),
    ("groups: a subquery for each row, with a total", f"SELECT k, (SELECT count(*) FROM (SELECT a, count(*) AS n FROM {GROUPED} WHERE t.x = o.k GROUP BY ROLLUP (a)) s) FROM (VALUES (1), (100)) o(k) ORDER BY 1"),
    ("groups: EXISTS with a total", f"SELECT k FROM (VALUES (1), (100)) o(k) WHERE EXISTS (SELECT a FROM {GROUPED} WHERE t.x = o.k GROUP BY ROLLUP (a)) ORDER BY 1"),
    ("groups: conditions around it", f"SELECT * FROM (SELECT a, b, count(*) AS n FROM {GROUPED} GROUP BY ROLLUP (a, b)) s WHERE a = 1 ORDER BY 2, 3"),
]


def run(command, sql):
    result = subprocess.run([*command, sql], capture_output=True, text=True, timeout=60)
    return result.stdout, " ".join(result.stderr.split())


def table(out, separator=","):
    rows = list(csv.reader(io.StringIO(out), delimiter=separator, quoting=csv.QUOTE_MINIMAL if separator == "," else csv.QUOTE_NONE))[1:]
    return "; ".join(", ".join(value or "''" for value in row) for row in rows) or "no rows"


def postgres(sql):
    out, error = run([TOOLS / "postgres/run.sh"], sql.replace("{json}", "jsonb"))
    return error or table(out)


def duckdb(sql):
    out, error = run(["duckdb", "-no-agent", "-init", "/dev/null", "-csv", "-nullvalue", "NULL", "-c"], sql.replace("{json}", "JSON"))
    return error or table(out)


def datafusion(sql):
    if "{json}" in sql:
        return "-"
    out, error = run([TOOLS / "bin/datafusion-cli", "-q", "--format", "csv", "-c"], sql)
    return f"ERROR: {out}{error}" if error or out.startswith("Error") else table(out)


def ours(sql):
    out, error = run([SQLASM], sql.replace("{json}", "JSON"))
    return error or table(out, "\t")


ENGINES = [("PostgreSQL", postgres), ("DuckDB", duckdb), ("DataFusion", datafusion), ("Ours", ours)]


def main():
    wanted = sys.argv[1] if len(sys.argv) > 1 else ""
    cases = [case for case in CASES if wanted in case[0]]
    with ThreadPoolExecutor(4) as pool:
        results = [[pool.submit(engine, case[2] if name == "PostgreSQL" and len(case) > 2 else case[1]) for name, engine in ENGINES] for case in cases]
        for (name, *_), engines in zip(cases, results):
            print(name)
            for (engine, _), result in zip(ENGINES, engines):
                print(f"    {engine:11}{result.result()[:150]}")


main()
