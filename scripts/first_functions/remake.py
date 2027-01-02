#!/usr/bin/env python3
"""Finds out which functions of `asmsql` typical queries need, and writes them to `list.txt`: `scripts/first_functions/remake.py <program> [--check]`

If the program isn't in memory yet, the system reads each part of it once it's needed. A query needs 2 to 3 MB of its 36 MB, but these would be all over it. So `scripts/lld-cc.sh` puts the functions
in the list at the start of the program, in the order in which the queries below call them for the first time. Sorting them by how many queries need them is worse: what only a few need is then all
over them.

The program comes from `cargo build --release`. Only Linux can do this, but the list is the same everywhere. It's fine if it's a bit old: a function that isn't in it is only further away. After a day
with very many changes, 6% of them were missing. `--check` only says how many that are now.

The list has a number for each function, which `stable_names.awk` makes of its name. The names themselves would take 800 KB."""
import json, os, re, subprocess, sys, tempfile
from collections import Counter

here = os.path.dirname(os.path.abspath(__file__))
root = os.path.dirname(os.path.dirname(here))
data = f"{root}/local/data"
if len(sys.argv) < 2:
    sys.exit(__doc__)
program = os.path.abspath(sys.argv[1])


def output(*command, **options):
    return subprocess.run(command, check=True, capture_output=True, text=True, **options).stdout


def over(folder, sql):
    tables = [file[:-8] for file in sorted(os.listdir(folder)) if file.endswith(".parquet")]
    return "".join(f"CREATE VIEW {table} AS SELECT * FROM '{folder}/{table}.parquet'; " for table in tables if re.search(rf"\b{table}\b", sql, re.I)) + sql


def queries(folder):
    """Simple and common ones come first."""
    lineitem = f"'{data}/tpch/tables/lineitem.parquet'"
    yield "SELECT 1"
    for sql in open(f"{root}/scripts/standard/queries/clickbench.sql").read().splitlines():
        yield f"CREATE VIEW hits AS SELECT * FROM '{data}/hits/hits_*.parquet'; {sql}"
    for query in json.loads(output(f"{root}/local/tools/bin/duckdb", "-no-agent", "-json", "-c", "LOAD tpch; FROM tpch_queries()")):
        yield over(f"{data}/tpch/tables", query["query"])
    for kind in ["csv", "json", "csv.gz", "parquet"]:
        lines = f"'{folder}/lines.{kind}'"
        yield f"COPY (SELECT * FROM {lineitem} LIMIT 20000) TO {lines}"
        yield f"SELECT * FROM {lines} LIMIT 10"
        yield f"SELECT count(*) FROM {lines}"
        yield f"SELECT l_shipmode, sum(l_quantity), max(l_comment) FROM {lines} WHERE l_shipdate <= DATE '1998-09-02' GROUP BY 1 ORDER BY 2 DESC"
        yield f"DESCRIBE {lines}"
        yield f"SUMMARIZE {lines}"
    for query in open(f"{root}/crates/runtime/tests/queries/tpcds.sql").read().split("-- query ")[1:]:
        yield over(f"{data}/tpcds/export", query.split("\n", 1)[1])


functions = [line.split() for line in output("nm", "-S", "--defined-only", program).splitlines()]
functions = {int(at, 16): (int(size, 16), name) for at, size, kind, name in (line for line in functions if len(line) == 4) if kind in "tTwW"}
names = output("awk", "-f", f"{here}/stable_names.awk", input="".join(f"{name}\n" for _, name in functions.values()))
numbers = dict(zip(functions, (line.split()[0] for line in names.splitlines())))
needed, first = Counter(), {}
with tempfile.TemporaryDirectory() as folder:
    subprocess.run(["cc", "-O1", "-shared", "-fPIC", "-o", f"{folder}/called.so", f"{here}/called.c"], check=True)
    with open(f"{folder}/functions", "w") as file:
        file.writelines(f"{at:x}\n" for at in functions)
    traced = {**os.environ, "FUNCTIONS": f"{folder}/functions", "CALLED": f"{folder}/called", "LD_PRELOAD": f"{folder}/called.so"}
    for count, sql in enumerate(queries(folder), 1):
        output(program, "--no-init", sql, env=traced)
        called = [numbers[int(line, 16)] for line in open(f"{folder}/called")]
        needed.update(set(called))
        for number in called:
            first.setdefault(number, len(first))

size = lambda wanted: sum(size for at, (size, _) in functions.items() if numbers[at] in wanted) / 1e6
before = set(open(f"{here}/list.txt").read().split()) if os.path.exists(f"{here}/list.txt") else set()
most = {number for number in needed if needed[number] * 2 > count}
print(f"{count} queries need {len(needed)} functions with {size(needed):.1f} MB, and most of them {len(most)} with {size(most):.1f} MB.")
print(f"{len(set(needed) - before)} of these {len(needed)} aren't in the list yet, and {len(most - before)} of the {len(most)}.")
if "--check" not in sys.argv:
    with open(f"{here}/list.txt", "w") as file:
        file.writelines(f"{number}\n" for number in first)
