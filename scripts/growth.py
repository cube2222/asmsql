#!/usr/bin/env python3
"""Finds queries whose time grows faster than their data: `scripts/growth.py [part of a name]...`

Runs TPC-H and TPC-DS at scale factor 1 and 5, and compares the CPU time. If a query takes much more than 5 times as long, something in it may depend on the square of the size.
That's how TPC-H Q21 could take 0.1 s at scale factor 1, and over 120 s at 100. The larger data is made in `local/data/growth` at the first run, about 4 GB.
It's fine if other programs run next to it, because it doesn't measure the time on the clock."""
import json, os, re, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
data, factor, limit = f"{root}/local/data", 5, 90
# What somebody has in `~/.config/asmsql/init.sql` shouldn't change anything here.
os.environ["XDG_CONFIG_HOME"] = "/nothing"
asmsql = os.environ.get("SQLASM", f"{root}/target/release/asmsql")


def duckdb(sql):
    settings = "SET memory_limit = '6GB'; SET threads = 4; LOAD tpch; LOAD tpcds; "
    return subprocess.run([f"{root}/local/tools/bin/duckdb", "-no-agent", "-json", "-c", settings + sql], check=True, capture_output=True, text=True).stdout


folders = {"tpch": (f"{data}/tpch/tables", f"{data}/growth/tpch"), "tpcds": (f"{data}/tpcds/export", f"{data}/growth/tpcds")}
for name, (_, large) in folders.items():
    if not os.path.isdir(large):
        os.makedirs(os.path.dirname(large), exist_ok=True)
        # Under another name until it's complete.
        duckdb(f"CALL {dict(tpch='dbgen', tpcds='dsdgen')[name]}(sf = {factor}); EXPORT DATABASE '{large}.part' (FORMAT parquet)")
        os.rename(f"{large}.part", large)


def seconds(sql, folder):
    """The CPU time of a query, or why there's none."""
    tables = [file[:-8] for file in sorted(os.listdir(folder)) if file.endswith(".parquet")]
    views = "".join(f"CREATE VIEW {table} AS SELECT * FROM '{folder}/{table}.parquet'; " for table in tables if re.search(rf"\b{table}\b", sql, re.I))
    with tempfile.TemporaryFile() as output:
        process = subprocess.Popen(["timeout", str(limit), asmsql, views + sql], stdout=subprocess.DEVNULL, stderr=output)
        _, status, usage = os.wait4(process.pid, 0)
        output.seek(0)
        error = output.read().decode().strip()
    code = os.waitstatus_to_exitcode(status)
    return usage.ru_utime + usage.ru_stime if code == 0 else f"over {limit} s" if code == 124 else error[:200] or f"exit code {code}"


queries = [(name, row["query_nr"], row["query"]) for name in folders for row in json.loads(duckdb(f"SELECT query_nr, query FROM {name}_queries()"))]
queries = [query for query in queries if not sys.argv[1:] or any(word in f"{query[0]} q{query[1]}" for word in sys.argv[1:])]


def compared(query):
    name, number, sql = query
    # The better one of two, because the first one may include reading from the disk.
    small, large = [min((seconds(sql, folder) for _ in range(2)), key=str) for folder in folders[name]]
    return f"{name} q{number}", small, large


with ThreadPoolExecutor(2) as pool:
    results = list(pool.map(compared, queries))
failed = [(query, small, large) for query, small, large in results if isinstance(small, str) or isinstance(large, str)]
growth = sorted(((large / small, query, small, large) for query, small, large in results if (query, small, large) not in failed), reverse=True)
print(f"{len(results)} queries. With {factor} times the data, these take the most times as long, in seconds of CPU time:")
for times, query, small, large in growth[:15]:
    print(f"{query:12} {times:5.1f}x  {small:7.3f} -> {large:7.3f}{'   <- look at this' if times > 1.6 * factor and large > 0.3 else ''}")
for query, small, large in failed:
    print(f"{query}: {small} -> {large}")
