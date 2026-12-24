#!/usr/bin/env python3
"""Compares the engine with an earlier version of it: compare.py <revision> [part of a query's name]

Both run in processes of their own and take turns, because the machine gets slower over time, and because it matters on
Linux how files got into the page cache. Prints the best time of each query in ms, before and after, and the ratio. On
the M4, two rounds with the same version differed by up to 9%, and by 40% for a query that only takes 0.4 ms.
"""
import re, shutil, subprocess, sys
from pathlib import Path

ROUNDS, SECONDS = 5, "0.1"
repo = Path(__file__).resolve().parents[2]
work = repo / "target/compare"
data = f"{repo}/local/data/"

I, D = f"'{data}ints_plain.parquet'", f"'{data}ints_delta.parquet'"
K1, K2, KP = (f"'{data}bench/kinds_{w}.parquet'" for w in ["duckdb_v1", "duckdb_v2", "pyarrow"])
H, L, LP = f"'{data}hits/*.parquet'", f"'{data}tpch/lineitem_duckdb.parquet'", f"'{data}tpch/lineitem_pyarrow.parquet'"
KEYS = f"'{data}keys.parquet'"
J, C = f"'{data}reviews/books.json'", f"'{data}csv/lineitem.csv'"
Q = {
 "plain 50%": f"SELECT sum(v), count(*) FROM {I} WHERE a < 500000",
 "delta 50%": f"SELECT sum(v), count(*) FROM {D} WHERE a < 500000",
 "delta 5 agg 50%": f"SELECT sum(v), sum(b), sum(k), sum(a), count(*) FROM {D} WHERE a < 500000",
 "delta 1%": f"SELECT sum(v), count(*) FROM {D} WHERE a < 10000",
 "delta 10%": f"SELECT sum(v), count(*) FROM {D} WHERE a < 100000",
 "delta 20%": f"SELECT sum(v), count(*) FROM {D} WHERE a < 200000",
 "plain 5 agg 1%": f"SELECT sum(v), sum(b), sum(k), sum(a), count(*) FROM {I} WHERE a < 10000",
 "plain 5 agg 10%": f"SELECT sum(v), sum(b), sum(k), sum(a), count(*) FROM {I} WHERE a < 100000",
 "pyarrow nulls": f"SELECT sum(some_nulls), count(*) FROM {KP} WHERE a < 500000",
 "pyarrow nulls 1%": f"SELECT sum(some_nulls), count(*) FROM {KP} WHERE a < 10000",
 "narrow sorted": f"SELECT sum(random), count(*) FROM {K2} WHERE sorted < 600000",
 "narrow pyarrow": f"SELECT sum(random), count(*) FROM {KP} WHERE sorted < 600000",
 "lineitem": f"SELECT sum(l_partkey), sum(l_linenumber), count(*) FROM {L} WHERE l_suppkey < 5000",
 "hits sums": f'SELECT sum("AdvEngineID"), count(*), sum("ResolutionWidth") FROM {H}',
 "hits counter": f'SELECT count(*), sum("IsRefresh"), sum("RegionID") FROM {H} WHERE "CounterID" = 62',
 "hits ads": f'SELECT count(*), sum("RegionID") FROM {H} WHERE "AdvEngineID" <> 0',
 "hits user": f'SELECT "UserID" FROM {H} WHERE "UserID" = 435090932899640449',
 "group many": f"SELECT k, sum(v), count(*) FROM {D} GROUP BY k HAVING sum(v) < 100",
 "group 10%": f"SELECT k, sum(v), count(*) FROM {D} WHERE a < 100000 GROUP BY k HAVING sum(v) < 100",
 "group 50%": f"SELECT k, sum(v), count(*) FROM {D} WHERE a < 500000 GROUP BY k HAVING sum(v) < 100",
 "group 1%": f"SELECT k, sum(v), count(*) FROM {D} WHERE a < 10000 GROUP BY k HAVING sum(v) < 100",
 "sort 1%": f"SELECT random, wide FROM {K2} WHERE a < 10000 ORDER BY random LIMIT 5 OFFSET 190000",
 "top 10": f"SELECT random, a FROM {K2} ORDER BY random LIMIT 10",
 "top 10 wide": f"SELECT wide, random, sorted, repeated, skewed, some_nulls, mostly_nulls, a FROM {K2} ORDER BY random LIMIT 10",
 "top 10 wide v1": f"SELECT wide, random, sorted, repeated, skewed, some_nulls, mostly_nulls, a FROM {K1} ORDER BY random LIMIT 10",
 "top 100 filter": f"SELECT random, wide FROM {K2} WHERE a < 100000 ORDER BY wide DESC LIMIT 100",
 "top few keys": f"SELECT repeated, a FROM {K2} ORDER BY repeated DESC, a LIMIT 10",
 "sort url": f'SELECT "URL", "UserID" FROM {H} WHERE "RegionID" = 229 ORDER BY "URL"',
 "sort shipmode": f"SELECT l_shipmode, l_orderkey FROM {L} ORDER BY l_shipmode, l_orderkey",
 "top phrase": f"""SELECT "SearchPhrase" FROM {H} WHERE "SearchPhrase" <> '' ORDER BY "SearchPhrase" LIMIT 10""",
 "top urls": f'SELECT "URL", count(*) AS n FROM {H} GROUP BY "URL" ORDER BY n DESC LIMIT 10',
 "limit filter": f"SELECT random, wide FROM {K2} WHERE a = 5 LIMIT 10",
 "limit": f"SELECT random, wide FROM {K2} LIMIT 10",
 "limit half": f"SELECT random, wide FROM {K2} WHERE a < 500000 LIMIT 10",
 "limit half 1M": f"SELECT random, wide FROM {K2} WHERE a < 500000 LIMIT 1000000",
 "rows 10%": f"SELECT random, wide FROM {K2} WHERE a < 100000",
 "rows all": f"SELECT random, wide FROM {K2}",
 "q6": f"SELECT sum(l_extendedprice * l_discount) FROM {L} WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1995-01-01' AND l_discount BETWEEN 0.05 AND 0.07 AND l_quantity < 24",
 "q6 pyarrow": f"SELECT sum(l_extendedprice * l_discount) FROM {LP} WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1995-01-01' AND l_discount BETWEEN 0.05 AND 0.07 AND l_quantity < 24",
 "4 cond 1%": f"SELECT count(*), sum(v) FROM {D} WHERE a < 100000 AND b BETWEEN 200000 AND 400000 AND k > 1000000 AND v <> 7",
 "4 cond 95%": f"SELECT count(*), sum(v) FROM {D} WHERE a < 980000 AND b BETWEEN 10000 AND 990000 AND k > 10000 AND v <> 7",
 "json count": f"SELECT count(*) FROM {J}",
 "json 6th": f"SELECT avg(overall) FROM {J}",
 "json 8 of 9": f'SELECT max(asin), max(length("reviewText")), avg(overall), max("reviewTime"), max("reviewerID"), max("reviewerName"), max(length(summary)), sum("unixReviewTime") FROM {J}',
 "csv count": f"SELECT count(*) FROM {C}",
 "csv last": f"SELECT max(length(l_comment)) FROM {C}",
 "csv group": f"SELECT l_returnflag, l_linestatus, sum(l_quantity), count(*) FROM {C} GROUP BY l_returnflag, l_linestatus",
}


def build(name, source):
    """A program that runs queries with the engine in this directory."""
    crate = work / name
    (crate / "src").mkdir(parents=True, exist_ok=True)
    shutil.copy(Path(__file__).with_name("main.rs"), crate / "src/main.rs")
    dependency = f'runtime = {{ path = "{source}/crates/runtime" }}'
    package = 'name = "repeat"\nversion = "0.1.0"\nedition = "2024"'
    (crate / "Cargo.toml").write_text(f"[package]\n{package}\n[dependencies]\n{dependency}\n[workspace]\n")
    subprocess.run(["cargo", "build", "--release", "--quiet"], cwd=crate, check=True)
    return crate / "target/release/repeat"

revision, wanted = sys.argv[1], sys.argv[2] if len(sys.argv) > 2 else ""
before = work / "source"
shutil.rmtree(before, ignore_errors=True)
before.mkdir(parents=True)
commit = subprocess.run(["jj", "log", "--no-graph", "-r", revision, "-T", "commit_id"], cwd=repo, capture_output=True, text=True, check=True).stdout
archive = subprocess.Popen(["git", "archive", commit], cwd=repo, stdout=subprocess.PIPE)
subprocess.run(["tar", "-x", "-C", before], stdin=archive.stdout, check=True)
binaries = [build("before", before), build("after", repo)]

queries = {name: sql for name, sql in Q.items() if wanted in name}
best = {name: [float("inf")] * 2 for name in queries}
for _ in range(ROUNDS):
    for i, binary in enumerate(binaries):
        times = subprocess.run([binary, SECONDS], input="\n".join(queries.values()), capture_output=True, text=True, check=True).stdout.split()
        for name, time in zip(queries, times, strict=True):
            best[name][i] = min(best[name][i], float(time))
for name, (old, new) in best.items():
    print(f"{name:18}{old:9.2f}{new:9.2f}{new / old:7.2f}x")
