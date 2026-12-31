#!/usr/bin/env python3
"""Where PostgreSQL, DuckDB and DataFusion all agree, and we do something else.

    scripts/semantics/differences.py [part of a question] [--all] [--two] [--random=5000] [--seed=1]

It asks all four engines thousands of small questions: every function, operator, cast and aggregate that the three others have, with values at the limits of each type, and the
statements in `syntax.py`, of which some are random. The ones of `compare.py` come on top. What it compares is the value, its type, how it's printed if all others print the same,
the names of the columns, and whether it's an error. It takes about a minute.

DataFusion understands more with the dialects of PostgreSQL and DuckDB. So whatever it doesn't understand on its own is asked again with these.

We're asked everything twice, once with constants and once with the same values in the columns of a table, which has to give the same.

Where we differ on purpose, or know what's missing, there's a reason in `ON_PURPOSE`. `--all` shows these as well. With `--two`, it's enough if PostgreSQL and DuckDB agree.

PostgreSQL has to run already, see local/tools/postgres/run.sh. The engine is target/debug/asmsql, or whatever SQLASM says.
"""
import collections, csv, decimal, functools, io, itertools, os, re, subprocess, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor
import compare, syntax
from compare import SQLASM, TOOLS

decimal.getcontext().prec = 400

# ---- What is asked ----

# Values at the limits of each type, and a few usual ones.
NUMBERS = {
    "SMALLINT": ["0", "7", "-1", "32767", "-32768"],
    "INTEGER": ["0", "1", "-1", "42", "-13", "2147483647", "-2147483648"],
    "BIGINT": ["0", "3", "-2", "1000000007", "9223372036854775807", "-9223372036854775808"],
    "DECIMAL(10,2)": ["0", "1.50", "-2.25", "0.01", "99999999.99", "-99999999.99"],
    "DECIMAL(38,0)": ["0", "17", "99999999999999999999999999999999999999", "-99999999999999999999999999999999999999"],
    "DECIMAL(30,20)": ["0", "1.00000000000000000001", "-0.5", "9999999999.99999999999999999999"],
    "REAL": ["0", "0.1", "-2.5", "16777216", "3.4028235e38", "1e-45", "NaN", "Infinity", "-Infinity"],
    "DOUBLE PRECISION": ["0", "-0", "0.5", "0.1", "-2.5", "3", "1e15", "123456789.125", "1e22", "1.7976931348623157e308", "5e-324", "NaN", "Infinity", "-Infinity"],
}
WHOLE = ["SMALLINT", "INTEGER", "BIGINT"]
OTHERS = {
    "VARCHAR": ["", "a", "Hello World", "  pad  ", "żółć", "👩🏽‍🚀x", "12", "-7.5", "a,b,,c", "50%_\\", "NULL", "2024-02-29", "true", "AbC", "ß", "x" * 300],
    # A backslash means something else in each of them.
    "BYTEA": ["", "a", "abc", "abd", "ABC", "a text with more than 12 bytes"],
    "BOOLEAN": ["true", "false"],
    "DATE": ["1970-01-01", "2024-02-29", "0001-01-01", "9999-12-31", "1582-10-10", "2000-12-31", "2021-01-03", "infinity", "-infinity"],
    "TIMESTAMP": ["1970-01-01 00:00:00", "2024-02-29 23:59:59.999999", "1969-12-31 23:59:59.5", "0001-01-01 00:00:00", "9999-12-31 23:59:59", "2024-12-30 12:00:00", "infinity", "-infinity"],
    "TIMESTAMP WITH TIME ZONE": ["1970-01-01 00:00:00+00", "2024-07-01 12:34:56.789+02", "1901-12-13 00:00:00+00", "infinity"],
    "TIME": ["00:00:00", "23:59:59.999999", "12:34:56.5"],
    "INTERVAL": ["0 seconds", "1 day", "1 month", "-1 day", "25 hours", "14 months 3 days 04:05:06.789", "-1 month 1 day", "1000000 years 5 days", "-2147483647 days"],
}
VALUES = {**NUMBERS, **OTHERS}
LISTS = {
    "INTEGER[]": ["1,2,3", "3,NULL,1,3", "", "NULL"],
    "VARCHAR[]": ["'b','a'", "'x',NULL,''", "", "'a b','c,d','\"'"],
    "DOUBLE PRECISION[]": ["0.5,-1.5", "1,NULL"],
}


def literal(ty, value):
    if value is None:
        return f"CAST(NULL AS {ty})"
    if ty == "INTERVAL":
        return f"INTERVAL '{value}'"
    if ty.endswith("[]"):
        return f"CAST(ARRAY[{value}] AS {ty})"
    return f"CAST('{value}' AS {ty})"


def all_of(*types):
    """Every value of these types, and null."""
    return [literal(ty, value) for ty in types for value in [*(VALUES.get(ty) or LISTS[ty]), None]]


def some_of(*types):
    """Fewer of them, for combining them."""
    return [literal(ty, value) for ty in types for value in [*(VALUES.get(ty) or LISTS[ty])[:: 1 if len(VALUES.get(ty) or LISTS[ty]) < 7 else 2], None]]


REAL_TYPES = list(NUMBERS)
FIELDS = ["year", "quarter", "month", "week", "day", "dow", "doy", "hour", "minute", "second", "millisecond", "microsecond", "epoch", "isodow", "decade", "century", "millennium", "isoyear", "timezone"]
UNITS = ["year", "quarter", "month", "week", "day", "hour", "minute", "second", "millisecond", "microsecond", "decade", "century"]
MOMENTS = ["DATE", "TIMESTAMP", "TIMESTAMP WITH TIME ZONE"]
TEXTS = [literal("VARCHAR", text) for text in OTHERS["VARCHAR"][:-1]] + ["CAST(NULL AS VARCHAR)"]
SHORT_TEXTS = [literal("VARCHAR", text) for text in ["", "a", "Hello World", "żółć", "👩🏽‍🚀x", "a,b,,c"]] + ["CAST(NULL AS VARCHAR)"]
COUNTS = ["0", "1", "2", "-1", "-3", "100", "NULL"]


def of_one(names, values):
    for name in names.split():
        yield name, [f"{name}({value})" for value in values]


def of_several(names, *values):
    for name in names.split():
        yield name, [f"{name}({', '.join(some)})" for some in itertools.product(*values)]


def functions():
    math_names = "sqrt exp ln log10 sin cos tan cot asin acos atan sinh cosh tanh asinh acosh atanh cbrt degrees radians"
    yield from of_one(math_names, all_of("INTEGER", "DECIMAL(10,2)", "REAL", "DOUBLE PRECISION"))
    yield from of_one("abs ceil floor round trunc", all_of(*REAL_TYPES))
    yield from of_one("{sign}", all_of("INTEGER", "DECIMAL(10,2)", "DOUBLE PRECISION"))
    yield from of_one("factorial to_hex chr", all_of(*WHOLE))
    yield from of_one("chr", ["65", "8364", "128640", "1114111", "1114112", "55296", "0"])
    yield "pi", ["pi()"]
    yield from of_several("timezone", ["'UTC'", "'Europe/Warsaw'", "NULL"], all_of("TIMESTAMP", "TIMESTAMP WITH TIME ZONE"))
    yield from of_several("atan2 power pow log", some_of("DOUBLE PRECISION", "INTEGER"), some_of("DOUBLE PRECISION", "DECIMAL(10,2)"))
    yield from of_several("round trunc", some_of("DECIMAL(10,2)", "DOUBLE PRECISION", "DECIMAL(30,20)", "INTEGER"), ["0", "1", "-1", "5", "-20", "NULL"])
    yield from of_several("gcd lcm", all_of("INTEGER", "BIGINT"), ["0", "6", "-4", "CAST('-9223372036854775808' AS BIGINT)", "NULL"])
    yield from of_several("greatest least coalesce nullif", some_of("INTEGER", "DECIMAL(10,2)", "DOUBLE PRECISION"), some_of("INTEGER", "DOUBLE PRECISION"))
    for ty in ["VARCHAR", "DATE", "TIMESTAMP", "INTERVAL", "BOOLEAN"]:
        yield from of_several("greatest least coalesce nullif", some_of(ty), some_of(ty))

    yield from of_one("ascii bit_length char_length character_length length octet_length lower upper reverse trim ltrim rtrim md5 initcap", all_of("VARCHAR"))
    yield from of_one("sha256", ["CAST('abc' AS VARCHAR)"])
    yield from of_several("starts_with strpos concat", TEXTS, ["'a'", "''", "'żó'", "'l'", "NULL"])
    yield from of_several("concat_ws", ["','", "''", "NULL"], SHORT_TEXTS, SHORT_TEXTS)
    yield from of_several("left right repeat substr", TEXTS, COUNTS)
    yield from of_several("substr substring", SHORT_TEXTS, COUNTS, COUNTS)
    yield from of_several("lpad rpad", SHORT_TEXTS, COUNTS, ["'*'", "'ab'", "''"])
    yield from of_several("lpad rpad", SHORT_TEXTS, COUNTS)
    yield from of_several("ltrim rtrim trim", SHORT_TEXTS, ["'H'", "'aczć'", "''", "NULL"])
    yield from of_several("split_part", SHORT_TEXTS, ["','", "'l'", "''"], ["1", "2", "-1", "0", "9", "NULL"])
    yield from of_several("replace translate", SHORT_TEXTS, ["'l'", "''", "'żć'", "'a,'"], ["'X'", "''", "'12'", "NULL"])
    yield from of_several("regexp_replace", SHORT_TEXTS, ["'l+'", "'[a-z]'", "'^'", "'(.)(.)'", "'ó'", "''"], ["'X'", "''", "'\\2\\1'"])
    yield from of_several("regexp_replace", SHORT_TEXTS, ["'l'", "'[A-Z]'", "'.'"], ["'X'"], ["'g'", "'i'", "'gi'"])
    yield from of_several("string_to_array", SHORT_TEXTS, ["','", "''", "'l'", "NULL"])
    yield from of_several("string_to_array", SHORT_TEXTS, ["','"], ["''", "'b'"])
    yield "position", [f"position({part} IN {text})" for text in TEXTS for part in ["'a'", "''", "'ó'"]]
    yield "overlay", [f"overlay({text} PLACING 'XY' FROM {start} FOR {count})" for text in SHORT_TEXTS for start in ["1", "3", "20"] for count in ["0", "1", "50"]]
    yield "overlay", [f"overlay({text} PLACING 'XY' FROM 2)" for text in SHORT_TEXTS]
    yield "trim", [f"trim({side} {what} FROM {text})" for side in ["BOTH", "LEADING", "TRAILING"] for what in ["' '", "'a'", "'Hd'"] for text in SHORT_TEXTS]
    yield "substring", [f"substring({text} FROM {start} FOR {count})" for text in SHORT_TEXTS for start in ["1", "2", "0", "-2"] for count in ["0", "2", "10"]]
    for op in ["LIKE", "NOT LIKE", "ILIKE", "SIMILAR TO", "~", "~*", "!~"]:
        yield op, [f"{text} {op} {pattern}" for text in TEXTS for pattern in ["'%a%'", "''", "'_'", "'H%d'", "'a'", "'%ż%'", "'50\\%%'", "NULL"]]
    yield "||", [f"{a} || {b}" for a in SHORT_TEXTS for b in [*SHORT_TEXTS, "1", "1.50", "true", "DATE '2024-01-01'"]]

    for ty in ["DATE", "TIMESTAMP", "TIMESTAMP WITH TIME ZONE", "TIME", "INTERVAL"]:
        yield "extract", [f"extract({field} FROM {value})" for field in FIELDS for value in all_of(ty)]
        yield "date_part", [f"date_part('{field}', {value})" for field in FIELDS for value in all_of(ty)]
    yield "date_trunc", [f"date_trunc('{unit}', {value})" for unit in UNITS for value in all_of(*MOMENTS, "INTERVAL", "TIME")]
    yield from of_several("make_date", ["2024", "1", "9999", "0", "-1", "NULL"], ["1", "2", "13", "0"], ["1", "29", "31", "0"])
    yield from of_several("make_time", ["0", "23", "24", "NULL"], ["0", "59", "60"], ["0", "59", "61"])
    yield from of_one("to_timestamp", ["0", "1", "1700000000", "-1", "CAST('1.5' AS DOUBLE PRECISION)", "253402300799", "NULL"])
    yield "AT TIME ZONE", [f"{value} AT TIME ZONE '{zone}'" for value in all_of("TIMESTAMP", "TIMESTAMP WITH TIME ZONE") for zone in ["UTC", "Europe/Warsaw", "America/New_York", "Nowhere/Else"]]
    for op in "+-":
        yield f"moment {op} interval", [f"{a} {op} {b}" for a in all_of(*MOMENTS, "TIME", "INTERVAL") for b in all_of("INTERVAL")]
    yield "moment - moment", [f"{a} - {b}" for ty in [*MOMENTS, "TIME"] for a in all_of(ty) for b in all_of(ty)]
    yield "date + number", [f"{a} {op} {b}" for a in all_of("DATE") for op in "+-" for b in ["1", "-400", "0"]]
    yield "interval * number", [f"{a} {op} {b}" for a in all_of("INTERVAL") for op in "*/" for b in ["2", "CAST('0.5' AS DOUBLE PRECISION)", "0"]]
    yield "- interval", [f"-{a}" for a in all_of("INTERVAL")]

    lists = all_of("INTEGER[]", "VARCHAR[]")
    yield from of_one("array_reverse array_sort cardinality array_length", lists)
    yield from of_several("array_length", lists, ["1", "2"])
    yield from of_several("array_append array_position", all_of("INTEGER[]"), ["3", "NULL"])
    yield from of_several("array_prepend", ["3", "NULL"], all_of("INTEGER[]"))
    yield from of_several("array_append array_position", all_of("VARCHAR[]"), ["'a'", "NULL"])
    yield from of_several("array_cat", all_of("INTEGER[]"), all_of("INTEGER[]"))
    yield from of_several("array_to_string", all_of("INTEGER[]", "VARCHAR[]", "DOUBLE PRECISION[]"), ["','", "''"])
    yield from of_several("array_to_string", lists, ["','"], ["'?'"])
    yield "list[i]", [f"({a})[{i}]" for a in lists for i in ["1", "2", "0", "9", "NULL"]]
    yield "list[i:j]", [f"({a})[{i}:{j}]" for a in lists for i in ["1", "2"] for j in ["1", "2", "9"]]
    for op in ["=", "<>", "<", ">=", "&&", "@>", "<@"]:
        yield f"list {op} list", [f"{a} {op} {b}" for ty in ["INTEGER[]", "VARCHAR[]"] for a in all_of(ty) for b in all_of(ty)]
    yield "= ANY(list)", [f"{x} = ANY({a})" for a in all_of("INTEGER[]") for x in ["1", "9", "NULL"]]


def operators():
    for op in ["+", "-", "*", "/", "%"]:
        yield f"number {op} number", [f"{a} {op} {b}" for a in some_of(*NUMBERS) for b in some_of(*NUMBERS)]
    for op in ["=", "<", ">=", "<>"]:
        yield f"number {op} number", [f"{a} {op} {b}" for a in some_of(*NUMBERS) for b in some_of(*NUMBERS)]
        for ty in OTHERS:
            yield f"{ty.lower()} {op} {ty.lower()}", [f"{a} {op} {b}" for a in some_of(ty) for b in some_of(ty)]
    yield "- number", [f"-{a}" for a in all_of(*NUMBERS)]
    yield "concat", [f"concat('<', {a}, '>')" for a in all_of(*WHOLE, "DECIMAL(10,2)", "DOUBLE PRECISION", "BOOLEAN", "DATE", "TIMESTAMP", "TIME", "INTERVAL")] + ["concat(NULL)", "concat(NULL, NULL)", "concat('a', NULL, 'b')", "concat(1, 2.50, true)"]
    yield "different values", [f"(SELECT count(*) FROM (SELECT DISTINCT x FROM (VALUES {', '.join(f'({value})' for value in all_of(ty) * 2)}) t(x)) u)" for ty in VALUES]
    yield "groups of values", [f"(SELECT max(n) FROM (SELECT count(*) AS n FROM (VALUES {', '.join(f'({value})' for value in all_of(ty) * 2)}) t(x) GROUP BY x) u)" for ty in VALUES]
    yield "joined values", [f"(SELECT count(*) FROM (VALUES {', '.join(f'({value})' for value in all_of(ty))}) t(x) JOIN (VALUES {', '.join(f'({value})' for value in all_of(ty))}) u(y) ON x = y)" for ty in VALUES]
    yield "values before others", [f"(SELECT count(*) FROM (VALUES {', '.join(f'({value})' for value in all_of(ty))}) t(x) JOIN (VALUES {', '.join(f'({value})' for value in all_of(ty))}) u(y) ON x < y)" for ty in VALUES]
    for op in ["&", "|", "<<", ">>"]:
        yield f"number {op} number", [f"{a} {op} {b}" for a in some_of(*WHOLE) for b in ["0", "1", "5", "-1", "31", "NULL"]]
    booleans = ["true", "false", "CAST(NULL AS BOOLEAN)"]
    yield "and, or, not", [f"{a} {op} {b}" for a in booleans for op in ["AND", "OR", "=", "<", "IS DISTINCT FROM"] for b in booleans] + [f"NOT {a}" for a in booleans]
    yield "is", [f"{a} IS {no}{what}" for a in booleans for no in ["", "NOT "] for what in ["NULL", "TRUE", "FALSE", "UNKNOWN"]]
    yield "in", [f"{x} IN ({some})" for x in ["1", "3", "NULL"] for some in ["1, 2", "1, NULL", "NULL", "1.0, 2"]] + [f"{x} NOT IN ({some})" for x in ["1", "3", "NULL"] for some in ["1, 2", "2, NULL"]]
    yield "between", [f"{x} BETWEEN {a} AND {b}" for x in ["1", "3", "NULL"] for a in ["0", "2", "NULL"] for b in ["1", "9", "NULL"]]
    yield "case", ["CASE WHEN NULL THEN 1 END", "CASE 1 WHEN 1.0 THEN 'a' ELSE 'b' END", "CASE NULL WHEN NULL THEN 1 ELSE 2 END", "CASE WHEN true THEN 1 ELSE 2.5 END", "CASE WHEN false THEN 1 END",
        "CASE WHEN true THEN CAST('1' AS INTEGER) ELSE CAST('1' AS BIGINT) END", "CASE WHEN true THEN CAST('1' AS REAL) ELSE CAST('1' AS DECIMAL(10,2)) END", "CASE WHEN true THEN DATE '2024-01-01' ELSE CAST('2024-01-01 10:00:00' AS TIMESTAMP) END"]


def casts():
    for ty in VALUES:
        targets = [other for other in [*NUMBERS, *OTHERS, "DECIMAL(5,1)"] if other != ty]
        for target in targets:
            yield f"{ty.lower()} to {target.lower()}", [f"CAST({value} AS {target})" for value in all_of(ty)]
    texts = {
        "BOOLEAN": ["t", "f", "yes", "no", "1", "0", "TRUE", " true ", "on", "y", "tru", ""],
        "INTEGER": ["1", " 1 ", "+1", "1.5", "1e3", "", "2147483648", "0x10", "1_000", "-0", "abc", "1 2"],
        "DOUBLE PRECISION": ["1", " 1.5 ", ".5", "5.", "1e400", "-1e400", "1e-400", "inf", "nan", "+inf", "1,5", "", "infinity", "0x1p3"],
        "DECIMAL(5,2)": ["1", "1.005", "1.004", "999.99", "999.995", "1000", "-1.005", "1e2", ".5", "", "NaN"],
        "DATE": ["2024-01-31", "2024-02-30", "2024-1-5", "20240131", "2024-01-31 10:00:00", " 2024-01-31 ", "", "10000-01-01", "2024-13-01"],
        "TIMESTAMP": ["2024-01-31", "2024-01-31T10:20:30", "2024-01-31 10:20", "2024-01-31 24:00:00", "2024-01-31 10:20:60", "2024-01-31 10:20:30.123456789", "2024-01-31 25:00:00", ""],
        "TIME": ["10:20", "10:20:30", "24:00:00", "25:00:00", "10:20:30.1234567", "", "1:2:3"],
    }
    for ty, some in texts.items():
        yield f"'...' to {ty.lower()}", [literal(ty, text) for text in some]


def aggregates():
    sets = {ty: ["CAST(NULL AS {0}), CAST(NULL AS {0})".format(ty), ", ".join(all_of(ty)), ", ".join([literal(ty, values[1])] * 2 + [literal(ty, values[0])])] for ty, values in VALUES.items()}
    finite = {ty: ", ".join(literal(ty, value) for value in values if value not in ["NaN", "Infinity", "-Infinity"] and len(value) < 5) for ty, values in NUMBERS.items()}
    calls = {
        "min(x) max(x) count(x) count(DISTINCT~x) any_value(x)": list(VALUES),
        "sum(x) avg(x) sum(DISTINCT~x) stddev(x) stddev_pop(x) stddev_samp(x) variance(x) var_pop(x) var_samp(x)": [*NUMBERS, "INTERVAL"],
        "bit_and(x) bit_or(x) bit_xor(x)": WHOLE,
        "bool_and(x) bool_or(x)": ["BOOLEAN"],
        "string_agg(x,~','~ORDER~BY~x) string_agg(x,~''~ORDER~BY~x~DESC)": ["VARCHAR"],
        "array_agg(x~ORDER~BY~x)": ["INTEGER", "VARCHAR", "DATE", "DOUBLE PRECISION"],
        "corr(x,~x) covar_pop(x,~x) covar_samp(x,~x) regr_count(x,~x) regr_slope(x,~x) regr_intercept(x,~x) regr_r2(x,~x) regr_avgx(x,~x) regr_avgy(x,~x) regr_sxx(x,~x) regr_syy(x,~x) regr_sxy(x,~x)": ["INTEGER", "DOUBLE PRECISION"],
        "sum(x)~FILTER~(WHERE~x~>~0) count(*)~FILTER~(WHERE~x~IS~NULL)": ["INTEGER", "DOUBLE PRECISION"],
    }
    for names, types in calls.items():
        for name in names.split():
            name = name.replace("~", " ")
            questions = []
            for ty in types:
                for values in [*sets[ty], *([finite[ty]] if ty in finite else [])]:
                    rows = ", ".join(f"({value})" for value in re.split(r", (?=CAST|INTERVAL)", values))
                    questions.append(f"(SELECT {name} FROM (VALUES {rows}) t(x))")
                    if values == sets[ty][0]:
                        questions.append(f"(SELECT {name} FROM (VALUES {rows}) t(x) WHERE false)")
            yield name, questions


# These return several rows. In DataFusion, null looks like an empty text there.
def statements():
    rows = "(VALUES (1, 1, 10), (1, 2, 20), (1, 2, NULL), (1, NULL, 40), (2, 5, 50), (2, 5, 60), (3, 3, NULL)) t(p, o, x)"
    calls = ["row_number()", "rank()", "dense_rank()", "percent_rank()", "cume_dist()", "ntile(2)", "ntile(5)", "lag(x)", "lag(x, 2)", "lag(x, 1, 0)", "lead(x)", "lead(x, 0)", "lead(x, -1)", "first_value(x)", "last_value(x)", "nth_value(x, 2)", "nth_value(x, 9)", "sum(x)", "avg(x)", "count(*)", "min(x)", "max(x)"]
    overs = ["PARTITION BY p ORDER BY o, x", "ORDER BY p, o, x", "ORDER BY x DESC", "PARTITION BY p", "ORDER BY p, o, x ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING", "ORDER BY p, o, x ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING", "ORDER BY p RANGE BETWEEN 1 PRECEDING AND CURRENT ROW"]
    for call in calls:
        for over in overs:
            if "ORDER BY x DESC" in over and call.startswith(("lag", "lead", "row_number", "ntile", "first", "last", "nth")) or over == "PARTITION BY p" and not call.startswith(("sum", "avg", "count", "min", "max")):
                continue
            yield call.split("(")[0] + "() OVER", f"SELECT p, o, x, {call} OVER ({over}) AS v FROM {rows} ORDER BY p, o, x, v"
    yield from ((name, sql) for name, some in SYNTAX.items() for sql in some)


T, U = "(VALUES (1, 'a', 10.5), (2, 'b', 20.0), (2, 'c', NULL), (NULL, 'd', 1.25)) t(a, b, c)", "(VALUES (1, 'x'), (2, 'y'), (3, 'z'), (NULL, 'n')) u(a, d)"
LIST = "(SELECT 1 AS k, ARRAY[3, 1, 2] AS l UNION ALL SELECT 2, ARRAY[5]) t"
SYNTAX = {
    "joins": [
        f"SELECT * FROM {T} JOIN {U} USING (a) ORDER BY 1, 2", f"SELECT * FROM {T} LEFT JOIN {U} USING (a) ORDER BY 1, 2", f"SELECT * FROM {T} FULL JOIN {U} USING (a) ORDER BY 1, 2, 4", f"SELECT * FROM {T} RIGHT JOIN {U} USING (a) ORDER BY 1, 2, 4",
        f"SELECT * FROM {T} NATURAL JOIN {U} ORDER BY 1, 2", f"SELECT * FROM {T} CROSS JOIN {U} ORDER BY 1, 2, 4, 5", f"SELECT * FROM {T}, {U} WHERE t.a = u.a ORDER BY 1, 2", f"SELECT t.*, u.d FROM {T} INNER JOIN {U} ON t.a = u.a ORDER BY 1, 2",
        f"SELECT t.a, u.a FROM {T} LEFT OUTER JOIN {U} ON t.a < u.a ORDER BY 1, 2", f"SELECT t.b, u.d FROM {T} FULL OUTER JOIN {U} ON t.a = u.a AND u.d > 'x' ORDER BY 1, 2", f"SELECT count(*) FROM {T} JOIN {U} ON true", f"SELECT a FROM {T} JOIN {U} USING (a) GROUP BY a ORDER BY a",
        f"SELECT t.b, s.d FROM {T} CROSS JOIN LATERAL (SELECT d FROM {U} WHERE u.a = t.a) s ORDER BY 1", f"SELECT t.b, s.d FROM {T} LEFT JOIN LATERAL (SELECT max(d) AS d FROM {U} WHERE u.a > t.a) s ON true ORDER BY 1",
        f"SELECT x.a FROM ({T} JOIN {U} ON t.a = u.a) x(a, b, c, e, d)", f"SELECT t.a FROM {T} JOIN ({U} JOIN (VALUES (2)) v(e) ON u.a = v.e) ON t.a = u.a ORDER BY 1",
    ],
    "sets": [
        "SELECT 1 UNION SELECT 1", "SELECT 1 UNION ALL SELECT 1", "SELECT 1 UNION DISTINCT SELECT 2 ORDER BY 1", "SELECT 1 INTERSECT SELECT 1", "SELECT 1 EXCEPT SELECT 2", "SELECT NULL UNION SELECT NULL", "SELECT 1 UNION SELECT 1.5 ORDER BY 1", "SELECT 1 AS x UNION SELECT 2 AS y ORDER BY x",
        "SELECT a FROM (VALUES (1), (1), (2)) t(a) INTERSECT ALL SELECT a FROM (VALUES (1), (1), (3)) t(a)", "SELECT a FROM (VALUES (1), (1), (2)) t(a) EXCEPT ALL SELECT a FROM (VALUES (1), (3)) t(a) ORDER BY 1", "(SELECT 1 LIMIT 1) UNION ALL (SELECT 2 LIMIT 1) ORDER BY 1",
        "SELECT 1 UNION ALL SELECT 2 INTERSECT SELECT 2 ORDER BY 1", "VALUES (1, 'a'), (2, 'b')", "SELECT * FROM (VALUES (1, 'a'), (2, 'b')) AS t (x, y) ORDER BY 1", "SELECT 1 UNION ALL VALUES (2) ORDER BY 1", "(SELECT 2) ORDER BY 1 LIMIT 1", "SELECT 'a' UNION ALL SELECT NULL ORDER BY 1", "SELECT count(*) FROM (SELECT 1 UNION ALL SELECT 1) t",
    ],
    "groups": [
        f"SELECT a, count(*) FROM {T} GROUP BY a ORDER BY a", f"SELECT a, b, count(*) FROM {T} GROUP BY ROLLUP (a, b) ORDER BY 1, 2, 3", f"SELECT a, b, count(*) FROM {T} GROUP BY CUBE (a, b) ORDER BY 1, 2, 3", f"SELECT a, b, sum(c) FROM {T} GROUP BY GROUPING SETS ((a), (b), ()) ORDER BY 1, 2, 3",
        f"SELECT a, grouping(a), count(*) FROM {T} GROUP BY ROLLUP (a) ORDER BY 1, 2", f"SELECT grouping(a, b), count(*) FROM {T} GROUP BY CUBE (a, b) ORDER BY 1, 2", f"SELECT a, count(*) FROM {T} GROUP BY a HAVING count(*) > 1", f"SELECT count(*) FROM {T} HAVING count(*) > 10", f"SELECT a % 2, count(*) FROM {T} GROUP BY a % 2 ORDER BY 1",
        f"SELECT a % 2 AS m, count(*) FROM {T} GROUP BY 1 ORDER BY m", f"SELECT DISTINCT a FROM {T} ORDER BY a", f"SELECT DISTINCT ON (a) a, b FROM {T} ORDER BY a, b", f"SELECT count(DISTINCT a), sum(DISTINCT a), count(DISTINCT b) FROM {T}", f"SELECT sum(c) FILTER (WHERE a = 2), count(*) FILTER (WHERE a IS NULL) FROM {T}",
        f"SELECT a, string_agg(b, '-' ORDER BY b DESC) FROM {T} GROUP BY a ORDER BY a", f"SELECT array_agg(b ORDER BY b) FROM {T}", f"SELECT array_agg(a ORDER BY b) FROM {T}", f"SELECT array_agg(DISTINCT a ORDER BY a) FROM {T}", f"SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY c) FROM {T}", f"SELECT max(b), min(c), avg(a) FROM {T}",
        f"SELECT max(a) + 1, a FROM {T} GROUP BY a ORDER BY a", f"SELECT CASE WHEN a = 1 THEN 'one' ELSE 'other' END AS w, count(*) FROM {T} GROUP BY w ORDER BY w", f"SELECT count(a), count(*), count(1) FROM {T}", f"SELECT sum(a) FROM {T} WHERE false", f"SELECT a FROM {T} GROUP BY a ORDER BY count(*) DESC, a", f"SELECT count(*) AS n FROM {T} GROUP BY a ORDER BY n, a",
        f"SELECT sum(a) * 1.0 / count(*) FROM {T}", f"SELECT a, sum(count(*)) OVER () FROM {T} GROUP BY a ORDER BY a", f"SELECT count(*) FROM {T} GROUP BY ()",
    ],
    "windows": [
        f"SELECT b, sum(a) OVER w FROM {T} WINDOW w AS (ORDER BY b) ORDER BY b", f"SELECT b, sum(a) OVER (w ROWS UNBOUNDED PRECEDING) FROM {T} WINDOW w AS (ORDER BY b) ORDER BY b", f"SELECT b, count(*) FILTER (WHERE a = 2) OVER (ORDER BY b) FROM {T} ORDER BY b", f"SELECT b, string_agg(b, ',') OVER (ORDER BY b) FROM {T} ORDER BY b",
        f"SELECT b, array_agg(a) OVER (ORDER BY b) FROM {T} ORDER BY b", f"SELECT b, max(b) OVER (PARTITION BY a) FROM {T} ORDER BY b", f"SELECT b, avg(c) OVER (ORDER BY b ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM {T} ORDER BY b", f"SELECT b, stddev(c) OVER (ORDER BY b) FROM {T} ORDER BY b", f"SELECT b, bool_and(a = 2) OVER (ORDER BY b) FROM {T} ORDER BY b",
        f"SELECT b, sum(a) OVER (ORDER BY b GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM {T} ORDER BY b", f"SELECT b, rank() OVER (ORDER BY a DESC NULLS LAST) FROM {T} ORDER BY b", f"SELECT b FROM {T} ORDER BY row_number() OVER (ORDER BY b DESC)", f"SELECT b, a - lag(a) OVER (ORDER BY b) AS d FROM {T} ORDER BY b",
        f"SELECT b, corr(a, c) OVER (ORDER BY b) FROM {T} ORDER BY b", f"SELECT b, bit_or(a) OVER (ORDER BY b) FROM {T} ORDER BY b", f"SELECT b, var_pop(a) OVER (PARTITION BY a) FROM {T} ORDER BY b", f"SELECT b, count(DISTINCT a) OVER (ORDER BY b) FROM {T} ORDER BY b", f"SELECT b, lag(b, 1, '-') OVER (ORDER BY b) FROM {T} ORDER BY b",
        f"SELECT b, first_value(b) OVER (PARTITION BY a ORDER BY b DESC) FROM {T} ORDER BY b", f"SELECT b, nth_value(b, 2) OVER (ORDER BY b ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM {T} ORDER BY b", f"SELECT b, sum(a) OVER (ORDER BY b RANGE UNBOUNDED PRECEDING) FROM {T} ORDER BY b",
    ],
    "subqueries": [
        f"SELECT (SELECT max(a) FROM {U})", f"SELECT b FROM {T} WHERE a IN (SELECT a FROM {U} WHERE d > 'x') ORDER BY b", f"SELECT b FROM {T} WHERE a NOT IN (SELECT a FROM {U} WHERE a = 1) ORDER BY b", f"SELECT b FROM {T} WHERE EXISTS (SELECT 1 FROM {U} WHERE u.a = t.a) ORDER BY b", f"SELECT b FROM {T} WHERE NOT EXISTS (SELECT 1 FROM {U} WHERE u.a = t.a) ORDER BY b",
        f"SELECT b FROM {T} WHERE a > ANY (SELECT a FROM {U}) ORDER BY b", f"SELECT b FROM {T} WHERE a >= ALL (SELECT a FROM {U} WHERE a < 3) ORDER BY b", f"SELECT b FROM {T} WHERE a = (SELECT max(a) FROM {T}) ORDER BY b", f"SELECT b, (SELECT count(*) FROM {U} WHERE u.a <= t.a) FROM {T} ORDER BY b", f"SELECT b FROM {T} WHERE (a, b) IN (SELECT 2, 'b')",
        f"SELECT b FROM {T} WHERE (a, b) IN ((1, 'a'), (2, 'c')) ORDER BY b", f"SELECT b FROM {T} WHERE (a, b) = (1, 'a')", f"SELECT b FROM {T} WHERE (a, b) < (2, 'c') ORDER BY b", "WITH x AS (SELECT 1 AS a), y AS (SELECT a + 1 AS b FROM x) SELECT * FROM x, y", "WITH x(a, b) AS (VALUES (1, 2)) SELECT b, a FROM x", "WITH x AS MATERIALIZED (SELECT 1 AS a) SELECT * FROM x",
        "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT sum(n) FROM r", "WITH RECURSIVE r(n) AS (VALUES (1) UNION SELECT (n * 2) % 7 FROM r) SELECT count(*) FROM r", "SELECT * FROM (SELECT 1 AS a) t", "SELECT * FROM (SELECT 1 AS a)", "SELECT x FROM (SELECT 1) t(x)", f"SELECT (SELECT d FROM {U} WHERE u.a = 9)", f"SELECT (SELECT a FROM {U})",
    ],
    "random": [
        "SELECT random() >= 0, random() < 1, random() = random()", "SELECT count(*) FROM (SELECT DISTINCT r FROM (SELECT random() AS r FROM generate_series(1, 9) t(x)) q) p", f"SELECT count(*) FROM {T} WHERE random() < 0",
        f"SELECT count(*) FROM (SELECT random() AS r, a FROM {T}) q WHERE r <> r OR r >= 1", f"SELECT count(*) FROM (SELECT * FROM {T} ORDER BY random() LIMIT 2) q", f"SELECT a, count(*) FROM {T} WHERE random() < 2 GROUP BY a ORDER BY a",
        f"SELECT min(r) = max(r) FROM (SELECT (SELECT random()) AS r FROM {T}) q", f"SELECT count(DISTINCT r) FROM (SELECT a, random() AS r FROM {T} GROUP BY a) q", f"SELECT count(*) FROM {T} JOIN {U} ON random() >= 0",
    ],
    "small": [
        "SELECT 1 AS \"Name\", 2 AS name", "SELECT 1 a, 2 b", "SELECT ALL 1", "SELECT 'it''s'", "SELECT E'a\\nb' = chr(97) || chr(10) || chr(98)", "SELECT $$a'b$$", "SELECT 1 -- a comment", "SELECT /* a /* nested */ comment */ 1", "SELECT 'a' 'b'", "SELECT 1e3, 1.5e-2, .5, 5.", "SELECT 10 / 4.0", "SELECT 7::text || 'x'", "SELECT CAST('5' AS INT) + 1",
        "SELECT 'abc'::varchar(2)", "SELECT 'abc'::char(5) = 'abc'", "SELECT 1::int4, 2::int8, 3::int2, 1.5::float4, 1.5::float8, 1.5::numeric(3, 1), true::bool, 'a'::text", "SELECT TRUE AND NOT FALSE", "SELECT NOT NULL IS NULL", "SELECT 3 BETWEEN SYMMETRIC 5 AND 1", "SELECT 1 <> 2, 1 != 2", "SELECT 5 % 3, mod(5, 3)", "SELECT 'a' LIKE ANY (ARRAY['a%', 'b%'])", "SELECT 1 = ALL (ARRAY[1, 1])",
        f"SELECT b FROM {T} ORDER BY c DESC NULLS FIRST, b LIMIT 2 OFFSET 1", f"SELECT b FROM {T} ORDER BY a NULLS FIRST, b DESC", f"SELECT b FROM {T} ORDER BY 1 OFFSET 2 ROWS FETCH NEXT 1 ROWS ONLY", f"SELECT b FROM {T} ORDER BY b LIMIT ALL", f"SELECT b FROM {T} ORDER BY b LIMIT 1 + 1", f"SELECT b AS x FROM {T} ORDER BY x DESC", f"SELECT b FROM {T} ORDER BY lower(b), a", f"SELECT b FROM {T} WHERE c IS NULL OR c > 5 ORDER BY b",
        f"SELECT t FROM {T} WHERE a = 1", f"SELECT * FROM {T} WHERE a = 1", f"SELECT t.b, t.* FROM {T} WHERE a = 1", f"SELECT count(*) FROM {T} t2(x, y, z) WHERE x = 2", "SELECT current_date = CAST(now() AS DATE), current_timestamp = now()", "SELECT DATE '2024-01-31' + INTERVAL '1 month', DATE '2024-03-01' - DATE '2024-02-01'", "SELECT TIMESTAMP '2024-01-01 10:00:00' > DATE '2024-01-01'",
        "SELECT INTERVAL '1' DAY, INTERVAL '2' HOUR, INTERVAL '1-2' YEAR TO MONTH", "SELECT INTERVAL '1 day' = INTERVAL '24 hours', INTERVAL '1 month' > INTERVAL '29 days'", "SELECT TIME '10:00' + INTERVAL '30 minutes'", "SELECT extract(epoch FROM INTERVAL '1 day')", "SELECT '2024-01-01' < DATE '2024-01-02'", "SELECT upper('a') || lower('B') || 1", "SELECT GREATEST(1, NULL, 3), LEAST(2, 1)", "SELECT ROW(1, 'a')", "SELECT (1, 'a') = (1, 'a')", "SELECT 'x' IS NOT NULL",
        "SELECT unnest(ARRAY[1, 2, 3])", "SELECT * FROM unnest(ARRAY[1, 2, 3]) AS u(x)", "SELECT * FROM unnest(ARRAY[1, 2], ARRAY['a', 'b']) AS u(x, y)", "SELECT x, i FROM unnest(ARRAY['a', 'b']) WITH ORDINALITY AS u(x, i)", f"SELECT k, x FROM {LIST}, unnest(l) AS u(x) ORDER BY k, x", f"SELECT k, unnest(l) AS x FROM {LIST} ORDER BY 1, 2", f"SELECT k, (SELECT sum(x) FROM unnest(l) AS u(x)) FROM {LIST} ORDER BY 1", "SELECT ARRAY(SELECT 1 UNION ALL SELECT 2)",
        "SELECT ARRAY[1, 2] || 3, ARRAY[1, 2] || ARRAY[3], 0 || ARRAY[1]", "SELECT ARRAY[[1, 2], [3, 4]]", "SELECT (ARRAY[[1, 2], [3, 4]])[2][1]", "SELECT ARRAY[1, 2, 3] @> ARRAY[2, 3], ARRAY[1] <@ ARRAY[1, 2], ARRAY[1, 2] && ARRAY[2, 3]", "SELECT 3 = ANY(ARRAY[1, 3])", "SELECT cardinality(ARRAY[1, 2]), array_length(ARRAY[1, 2], 1)",
        "SELECT * FROM generate_series(1, 3)", "SELECT generate_series(1, 3)", "SELECT * FROM generate_series(1, 10, 4) AS g(x)", "EXPLAIN SELECT 1", "SELECT position('b' IN 'abc'), substring('abc' FROM 2), trim(BOTH 'x' FROM 'xax'), overlay('abc' PLACING 'X' FROM 2 FOR 1)", "SELECT 'a' COLLATE \"C\" < 'b'", "SELECT nullif(1, 1), coalesce(NULL, 2)", "SELECT CASE WHEN 1 = 1 THEN NULL ELSE 1 END",
    ],
}


# Where we differ on purpose, or where it's known what's missing: what the difference and the question look like, and why.
CLARIFICATIONS, CHOICES = "docs/clarifications.md", "docs/workdocs/choices-to-review.md"
ON_PURPOSE = [
    ("an error in all others", r"^SELECT a\.k FROM .* JOIN .* CAST\(a\.s|10 % x", f"An error in a row that the result doesn't need may disappear. {CLARIFICATIONS}#errors"),
    ("not supported here", r"^regexp_replace\(CAST\(NULL.*\\2\\1", f"A constant regular expression that's broken is always an error. {CLARIFICATIONS}#choices-that-kuba-doesnt-oppose"),
    ("with columns", r"AS DATE\) [+-] (INTERVAL|CAST\(NULL AS INTERVAL)", "A date plus days is a date, but an interval from a column could also have hours, so it's a timestamp. docs/sql-semantics.md#dates-and-timestamps"),
    ("with columns", r"DECIMAL\((30,20|38,0)\)", "Both sides get as many digits after the point first, which can be more than 38 together. That's an error, as in DuckDB and DataFusion. docs/sql-semantics.md#numbers"),
    ("with columns", r"array_append.*VARCHAR.*NULL\)", "A null of no type fits anywhere"),
    ("an error in all others", r"infinity' AS TIMESTAMP.* - CAST", "Without infinite intervals, any difference with an infinite timestamp is null. docs/sql-semantics.md#infinite-dates"),
    ("with columns", r"NULL AS TIMESTAMP WITH TIME ZONE\) [+-] INTERVAL '-?2147483647 days", "That's too long for any timestamp, so it's an error before anybody looks for nulls"),
    ("not supported here", r"NULL AS SMALLINT\) AS BYTEA", "A number can't become bytes, because engines don't agree on their order. The others return null for null. docs/sql-semantics.md#bytes"),
    ("not supported here", r"week.*NULL AS INTERVAL", "There's no `week` of an interval. The others return null for null"),
    ("another type", r"<< NULL", "`<<` always returns a BIGINT"),
    ("another order", r"", "Rows with the same key can come in any order, and others often agree about these anyway"),
    ("only works here", r" MINUS ", "Another word for `EXCEPT`, as in Oracle"),
    ("only works here", r"SELECT TOP \d", "`TOP` is from SQL Server. docs/sql-semantics.md#names-from-other-databases"),
    ("only works here", r'(?i)AS (\w+),.*\b\1"? AS \1\b', "A name from the same `SELECT` can be used again under the same name"),
    ("another value", r"(LIMIT|OFFSET) \d", "Which rows a `LIMIT` leaves is only certain if there's an order for all of them"),
    ("another value", r"chr\(10\)|E'a", "Only how it looks here: we print one line for each row, and this has line breaks"),
]

# ---- How they're asked ----

SIGN = {"DataFusion": "signum"}
MARK = "mark"
ZONE = "UTC"


def in_dialect(sql, engine):
    sql = sql.replace("{sign}", SIGN.get(engine, "sign"))
    if engine == "PostgreSQL" and sql.count("(") > sql.count(")"):
        # That's certainly a mistake in the syntax, but its tool would wait for the end of the bracket.
        return "SELECT 1 1"
    if engine == "DataFusion":
        # Its usual timestamps have nanoseconds, and end in 2262.
        sql = re.sub(r"\bAS TIMESTAMP\)", "AS TIMESTAMP(6))", sql)
    return sql


def one_value(expr, engine):
    """The value, whether it's null, and its type."""
    value, ty = {"PostgreSQL": ("v", "pg_typeof(v)"), "DuckDB": ("v", "typeof(v)"), "DataFusion": ("CAST(v AS VARCHAR)", "arrow_typeof(v)"), "Ours": ("v", "typeof(v)")}[engine]
    return f"SELECT {value} AS v, v IS NULL AS is_null, {ty} AS ty FROM (SELECT {in_dialect(expr, engine)} AS v) q"


LITERAL = re.compile(r"CAST\((?:'(?:[^']|'')*'|NULL|ARRAY\[(?:'[^']*'|[^\]'])*\]) AS [A-Z]+(?: PRECISION| WITH TIME ZONE)?(?:\(\d+(?:,\d+)?\))?(?:\[\])?\)|\bINTERVAL '[^']*'")


def with_columns(expr):
    """The same for us with a table that has the values in its columns, twice, because constants are calculated while planning. `None` if there are none, or if it's a subquery."""
    literals = list(dict.fromkeys(LITERAL.findall(expr)))
    if not literals or expr.startswith("(SELECT"):
        return None
    names = {literal: f"c{number}" for number, literal in enumerate(literals)}
    row = f"({', '.join(literals)})"
    of_columns = LITERAL.sub(lambda match: names[match[0]], in_dialect(expr, "Ours"))
    return f"SELECT v, v IS NULL AS is_null, typeof(v) AS ty FROM (SELECT {of_columns} AS v FROM (VALUES {row}, {row}) t({', '.join(names.values())})) q"


def rows_of(text, separator=","):
    return list(csv.reader(io.StringIO(text), delimiter=separator, quoting=csv.QUOTE_MINIMAL if separator == "," else csv.QUOTE_NONE))


def with_marks(questions):
    return "".join(f"SELECT '{MARK} {number}' AS {MARK};\n{question}\n;\n" for number, question in enumerate([*questions, f"SELECT '{MARK} end' AS {MARK}"]))


def at_marks(out):
    return re.split(rf"^{MARK}\n{MARK} \d+\n", out, flags=re.M)[1:-1]


DIALECTS = ["PostgreSQL", "DuckDB"]


def in_other_dialect(dialect, questions):
    return in_one_process(COMMANDS["DataFusion"], [f"SET datafusion.sql_parser.dialect = '{dialect}'", *questions])[1:]


ENVIRONMENT = {
    **os.environ, "TZ": ZONE, "PGTZ": ZONE, "DATAFUSION_EXECUTION_TIME_ZONE": ZONE,
    "LD_LIBRARY_PATH": str(TOOLS / "postgres/root/usr/lib/aarch64-linux-gnu"), "PGOPTIONS": "-c statement_timeout=10s -c temp_file_limit=2GB",
}


def in_one_process(command, questions):
    """The output for each of them, from an engine that goes on after an error."""
    with tempfile.NamedTemporaryFile("w", suffix=".sql") as file:
        file.write(with_marks(questions))
        file.flush()
        # DuckDB only goes on after an error if it reads the questions like somebody's input, and DataFusion after a mistake in the syntax only if it's a file.
        with open(file.name) as input:
            result = subprocess.run([*command, file.name] if command[-1] == "-f" else command, stdin=input, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=ENVIRONMENT)
    parts = at_marks(result.stdout)
    assert len(parts) == len(questions), f"{command[0]} stopped after {len(parts)} of {len(questions)} questions: {result.stdout[-500:]}"
    return parts


def ask_ours(questions, before=""):
    """The same for us. We stop at the first error, so then each half gets a process of its own. `before` are statements that return nothing, such as views."""
    result = subprocess.run([SQLASM, before + (with_marks(questions) if len(questions) > 1 else questions[0])], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=ENVIRONMENT, timeout=60)
    if len(questions) == 1:
        return [result.stdout if result.returncode in [0, 1] else f"error: it crashed with {result.returncode}: {result.stdout}"]
    if result.returncode == 0:
        # There's an empty line between all results.
        return [out.removeprefix("\n").removesuffix("\n") for out in at_marks(result.stdout)]
    middle = len(questions) // 2
    return ask_ours(questions[:middle], before) + ask_ours(questions[middle:], before)


COMMANDS = {
    "PostgreSQL": [TOOLS / "postgres/root/usr/lib/postgresql/18/bin/psql", "-h", TOOLS / "postgres", "-U", "postgres", "-X", "-q", "--csv", "-v", "VERBOSITY=verbose"],
    "DuckDB": ["duckdb", "-no-agent", "-init", "/dev/null", "-csv", "-cmd", "SET memory_limit = '4GB'"],
    "DataFusion": [TOOLS / "bin/datafusion-cli", "-q", "--format", "csv", "-f"],
}
ERRORS = {
    "PostgreSQL": r"^ERROR:  ",
    "DuckDB": r"^(\w+ )+Error: ",
    "DataFusion": r"^(Arrow error|Error|Execution error|Optimizer rule|SQL error|This feature|Internal error|Schema error|External error|type_coercion|\w+ error|\w+ rule|Cast error|thread|Resources)\b",
}
# These are about the question itself, such as an unknown function or a type that it doesn't take.
UNKNOWN = {
    "PostgreSQL": r"^ERROR:  (42|0A)",
    "DuckDB": r"^(Binder|Catalog|Parser|Not implemented|Invalid Type) Error",
    "DataFusion": r"Error during planning|SQL error|Schema error|not implemented|Unsupported|not supported",
    "Ours": r"^error: (not supported|sql parser error)|isn't supported",
}


class Answer:
    """`kind` is `value`, `error`, `unprinted`, or `unknown` if the engine doesn't understand the question."""
    def __init__(self, engine, out, is_single):
        self.text, self.rows, self.ty, self.names = out.strip("\n"), None, None, None
        failed = re.search(ERRORS.get(engine, r"^error: "), out, re.M)
        if failed:
            # DataFusion's tool can't print a list next to other columns, so the two others have to be enough there.
            self.kind = "unprinted" if "is not supported in CSV" in out else "unknown" if re.search(UNKNOWN[engine], out, re.M) else "error"
            return
        self.kind = "value"
        rows = rows_of(out, "\t" if engine == "Ours" else ",")
        # DataFusion prints nothing at all if there are no rows. And an empty line is a null if there's one column.
        names, rows = (tuple(rows[0]), [row or [""] for row in rows[1:]]) if rows else (None, [])
        if is_single:
            # Two rows if the values were in columns.
            assert rows and all(row == rows[0] for row in rows) and len(rows[0]) == 3, (engine, out)
            value, is_null, ty = rows[0]
            self.ty = type_class(ty)
            self.text = "NULL" if is_null in ["t", "true"] else value
            value = digits_of(value, engine) if self.ty == "bytes" else value
            self.rows = None if self.text == "NULL" and is_null in ["t", "true"] else canonical(value, self.ty)
        else:
            self.names = names
            self.rows = [tuple(None if value in ["", "NULL"] else canonical(value, None) for value in row) for row in rows]

    def shown(self):
        first = " / ".join(self.text.split("\n"))
        return (first if len(first) <= 90 else first[:87] + "...") + (f"  ({self.ty})" if self.kind == "value" and self.ty else "")


def type_class(name):
    name = name.lower()
    if match := re.fullmatch(r"(?:list|largelist)\((?:field \{ name: \"\w+\", data_type: )?(.*?)(?:, field: '\w+')?\)|(.*)\[\]", name):
        return type_class(match[1] or match[2]) + "[]"
    for pattern, wanted in [
        (r"smallint|int16|int2", "smallint"), (r"integer|int32|int4", "integer"), (r"bigint|int64|int8", "bigint"), (r"hugeint", "decimal"), (r"(numeric|decimal\d*)(\(.*\))?", "decimal"),
        (r"real|float|float32", "real"), (r"double( precision)?|float64", "double"), (r"text|varchar|utf8|utf8view|largeutf8|character varying|unknown", "text"), (r"boolean", "boolean"), (r"date|date32", "date"),
        (r"timestamp without time zone|timestamp(_ns)?|timestamp\(.?s\)|timestamp\(\w+, none\)", "timestamp"), (r"timestamp(tz)? with time zone|timestamp\(.*\)", "timestamptz"),
        (r"time without time zone|time(_ns)?|time64\(.*\)", "time"), (r"interval.*", "interval"), (r"blob|bytea|binary.*", "bytes"), (r'"?null"?', "null"),
    ]:
        if re.fullmatch(pattern, name):
            return wanted
    return name


def digits_of(text, engine):
    """Bytes as hexadecimal digits. Everybody prints them in another way."""
    if engine == "DuckDB":
        return "".join(match[1] or f"{ord(match[0]):02x}" for match in re.finditer(r"\\x([0-9A-F]{2})|.", text, re.S)).lower()
    # It's asked for a text there, which has the same characters.
    return text.encode().hex() if engine == "DataFusion" else text.removeprefix("\\x")


def canonical(text, ty):
    """The same for the same value, however it's printed."""
    if ty and ty.endswith("[]"):
        inner = text[1:-1]
        items = next(csv.reader([inner.replace(", ", ",").replace("'", "")], escapechar="\\"), [])
        return tuple(None if item == "NULL" else canonical(item, ty[:-2]) for item in items)
    if ty in ["text", "bytes"]:
        return text
    lower = text.lower()
    if lower in ["t", "true", "f", "false"] and ty in ["boolean", None]:
        return lower[0] == "t"
    if lower.lstrip("-") in ["inf", "infinity", "nan"]:
        return lower.lstrip("-")[0] + ("-" if lower[0] == "-" else "")
    if ty == "interval":
        return interval(text)
    if ty is None and re.fullmatch(r"[\[{].*[\]}]", text):
        return canonical(text, "null[]")
    if re.fullmatch(r"-?\d+(\.\d*)?(e[+-]?\d+)?", lower):
        number = decimal.Decimal(lower)
        if ty is None and abs(number) < 2**53:
            return float(f"{number:.14e}")
        # Floats may differ in the last digit.
        return float(f"{number:.14e}") if ty in ["double", "real", None] and "." in lower or "e" in lower else number + 0
    if match := re.fullmatch(r"(\d{4,}-\d\d-\d\d)(?:[T ](\d\d:\d\d:\d\d)(\.\d+)?(Z|[+-]\d\d(?::?\d\d)?)?)?( BC)?", text):
        rest = (match[3] or "").rstrip("0").rstrip(".")
        return (match[1], match[2] or "00:00:00", rest, match[5] or "")
    if match := re.fullmatch(r"(\d\d:\d\d:\d\d)(\.\d+)?", text):
        return (match[1], (match[2] or "").rstrip("0").rstrip("."))
    return text


def interval(text):
    months = days = 0
    micros = decimal.Decimal(0)
    for number, unit in re.findall(r"(-?\d+(?:\.\d+)?) (year|mon|day|hour|min|sec)", text):
        number = decimal.Decimal(number)
        if unit in ["year", "mon"]:
            months += number * (12 if unit == "year" else 1)
        elif unit == "day":
            days += number
        else:
            micros += number * {"hour": 3600, "min": 60, "sec": 1}[unit]
    if match := re.search(r"(-?)\+?(\d+):(\d\d):(\d\d(?:\.\d+)?)", text):
        seconds = int(match[2]) * 3600 + int(match[3]) * 60 + decimal.Decimal(match[4])
        micros += -seconds if match[1] else seconds
    return (months, days, micros.normalize())


# ---- What's shown ----

def is_out_of_order(question, answer):
    """Whether the rows aren't sorted by the first keys, as far as these are columns of the result."""
    inner, depth = "", 0
    for char in question:
        depth += (char == "(") - (char == ")")
        inner += char if depth == 0 else " "
    if " ORDER BY " not in inner or not answer.names:
        return False
    keys = question[inner.rindex(" ORDER BY ") + 10:]
    keys = re.sub(r" (LIMIT|OFFSET|FETCH) .*", "", keys)
    if "(" in keys:
        return False
    rows = [()] * len(answer.rows)
    for key in keys.split(","):
        match = re.fullmatch(r"\s*(\d+|\w+)( ASC| DESC)?( NULLS FIRST| NULLS LAST)?\s*", key)
        names = [name.lower() for name in answer.names]
        if not match or not match[1].isdigit() and names.count(match[1].lower()) != 1:
            break
        column = int(match[1]) - 1 if match[1].isdigit() else names.index(match[1].lower())
        values = [row[column] for row in answer.rows]
        # A text that looks like a number is one here.
        if len({type(value) for value in values if value is not None}) > 1 or match[1] == "0" or column >= len(names):
            break
        place = {value: number for number, value in enumerate(sorted({value for value in values if value is not None}, key=lambda value: value.encode() if isinstance(value, str) else value))}
        null = -len(place) - 1 if "FIRST" in (match[3] or "") else len(place) + 1
        rows = [(*row, null if value is None else -place[value] if match[2] == " DESC" else place[value]) for row, value in zip(rows, values)]
    return any(first > second for first, second in itertools.pairwise(rows))


def difference(others, ours, is_ordered):
    """What we do in another way than all others, who all do the same."""
    others = [answer for answer in others if answer.kind != "unprinted"]
    kinds = {answer.kind for answer in others}
    if kinds == {"error"} and ours.kind == "value":
        return "an error in all others"
    # Functions and types that only we have are fine.
    if kinds <= {"error", "unknown"} and ours.kind == "value" and ours.names:
        return "only works here"
    if kinds != {"value"}:
        return None
    if any(answer.rows != others[0].rows and (is_ordered or sorted(answer.rows, key=repr) != sorted(others[0].rows, key=repr)) for answer in others[1:]):
        return None
    if ours.kind != "value":
        return "an error only here" if ours.kind == "error" else "not supported here"
    if ours.rows != others[0].rows:
        # Nobody has to agree about rows with the same key, but then they're often the same anyway.
        has_same = isinstance(ours.rows, list) and sorted(ours.rows, key=repr) == sorted(others[0].rows, key=repr)
        if not has_same or is_ordered:
            return "another order" if has_same else "another value"
    names = {answer.names for answer in others if answer.names}
    if len(names) == 1 and ours.names and ours.names not in names:
        return "another name"
    # A null of no type fits anywhere.
    if len({answer.ty for answer in others}) == 1 and ours.ty not in [others[0].ty, "null"]:
        return "another type"
    # The last digit of a float can be different.
    if len({answer.text for answer in others}) == 1 and ours.text != others[0].text and ours.ty not in ["double", "real", None]:
        return "printed in another way"
    return None


def main():
    start_time = time.time()
    wanted = [argument for argument in sys.argv[1:] if not argument.startswith("--")]
    shows_all = "--all" in sys.argv
    count, seed, shown = [int(next((argument.split("=")[1] for argument in sys.argv if argument.startswith(name)), usual)) for name, usual in [("--random=", 5000), ("--seed=", 1), ("--show=", 3)]]
    # The name of what it's about, the question, and whether it has a single value.
    asked = [(name, question, True) for name, questions in itertools.chain(functions(), operators(), casts(), aggregates()) for question in questions]
    asked += [(name, question, False) for name, question in itertools.chain(statements(), syntax.questions(count, seed))]
    asked += [(case[0], case, False) for case in compare.CASES if "{json}" not in case[1]]
    asked = [one for one in asked if all(part in one[0] or part in str(one[1]) for part in wanted)]

    def question_for(engine, question, is_single):
        if isinstance(question, tuple):
            return question[2] if engine == "PostgreSQL" and len(question) > 2 else question[1]
        if engine == "Columns":
            return is_single and with_columns(question) or "SELECT 1"
        return one_value(question, engine) if is_single else in_dialect(question, engine)

    answers = {}
    with ThreadPoolExecutor(12) as pool:
        # A few processes for each engine, because some of them take a while for each question.
        waiting = {}
        for engine in [*COMMANDS, "Ours", "Columns"]:
            questions = [question_for(engine, question, is_single) for _, question, is_single in asked]
            size, ask = (32, ask_ours) if engine in ["Ours", "Columns"] else (len(questions) // 3 + 1, functools.partial(in_one_process, COMMANDS[engine]))
            waiting[engine] = [pool.submit(ask, questions[start:start + size]) for start in range(0, len(questions), size)]
        for engine, parts in waiting.items():
            answers[engine] = [out for part in parts for out in part.result()]
            if "--times" in sys.argv:
                print(f"{engine} was done after {time.time() - start_time:.1f} s", file=sys.stderr)
        for dialect in DIALECTS:
            left = [number for number, (_, _, is_single) in enumerate(asked) if Answer("DataFusion", answers["DataFusion"][number], is_single).kind == "unknown"]
            questions = [question_for("DataFusion", *asked[number][1:]) for number in left]
            size = len(questions) // 6 + 1
            parts = [pool.submit(in_other_dialect, dialect, questions[start:start + size]) for start in range(0, len(questions), size)]
            understood = [(number, out) for number, out in zip(left, itertools.chain(*(part.result() for part in parts))) if Answer("DataFusion", out, asked[number][2]).kind != "unknown"]
            for number, out in understood:
                answers["DataFusion"][number] = out
            names = ", ".join(dict.fromkeys(asked[number][0] for number, _ in understood))
            print(f"DataFusion understands {len(understood)} of {len(left)} more with the dialect of {dialect}{': ' if names else ''}{names}", file=sys.stderr)

    found, on_purpose = collections.defaultdict(list), collections.Counter()

    def note(kind, question, others, ours):
        reason = next((reason for what, pattern, reason in ON_PURPOSE if re.search(what, kind[1]) and re.search(pattern, question)), None)
        if reason and not shows_all:
            on_purpose[reason] += 1
        else:
            found[kind].append((question, others, ours, reason))

    for number, (name, question, is_single) in enumerate(asked):
        every = {engine: Answer(engine, outs[number], is_single) for engine, outs in answers.items() if engine != "Columns" and (engine != "DataFusion" or "--two" not in sys.argv)}
        ours = every.pop("Ours")
        if is_single and with_columns(question):
            of_columns = Answer("Ours", answers["Columns"][number], True)
            # Which mistake comes first is up to the plan. And if a constant is null, it doesn't always need a type.
            if (ours.kind, ours.rows) != (of_columns.kind, of_columns.rows) or ours.ty not in [of_columns.ty, "null"]:
                # A null fits anywhere if it's a constant, also where nothing is supported for its type.
                if (ours.text, of_columns.kind) != ("NULL", "unknown"):
                    note((name, "another result with columns"), question, {"a constant": ours}, of_columns)
        what = difference(list(every.values()), ours, is_single or "ORDER BY" in str(question))
        if not is_single and isinstance(question, str) and ours.kind == "value" and is_out_of_order(question, ours):
            what = "a wrong order"
        # In the notes on semantics, there's a line about each of those from `compare.py`.
        if what is None or what == "only works here" and isinstance(question, tuple):
            continue
        note((name, what), question[1] if isinstance(question, tuple) else question, every, ours)

    for (name, what), some in found.items():
        print(f"\n{name}: {what}, {len(some)} times")
        for text, every, ours, reason in some[: 1000 if shows_all else shown]:
            print(f"    {text if len(text) < 300 else text[:297] + '...'}")
            texts = {answer.shown() for answer in every.values()}
            for engine, answer in [("others", next(iter(every.values())))] if len(texts) == 1 < len(every) else every.items():
                print(f"        {engine:11}{answer.shown()}")
            print(f"        {'columns' if 'columns' in what else 'ours':11}{ours.shown()}")
            if reason:
                print(f"        why        {reason}")
    print(f"\n{len(asked)} questions, {sum(map(len, found.values()))} differences of {len(found)} kinds" + "".join(f"\n{count} more: {reason}" for reason, count in on_purpose.most_common()))


if __name__ == "__main__":
    main()
