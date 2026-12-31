#!/usr/bin/env python3
"""Whether a change makes common queries slower: `scripts/quick_check.py <program before> <program after> [part of a name]...`

Runs 21 queries over files with both programs in turns, on a single core, and compares the CPU time and the results. That takes about half a minute. It's for changes in places that
every batch goes through, before they are merged, also if they're only a fix. A single slow loop over the rows of a batch can make a query 60% slower.

Programs come from `cargo build --release -p cli --bin asmsql`. The one before has to be from the commit that the change is based on. For everything else, there's `compare.py`."""
import json, os, re, shutil, subprocess, sys, tempfile

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
data, rounds = f"{root}/local/data", 7
# Two builds of the same code differ by up to 2 or 3% in most queries.
noise = 1.03
# What somebody has in `~/.config/asmsql/init.sql` shouldn't change anything here.
os.environ["XDG_CONFIG_HOME"] = "/nothing"


def text(path):
    return open(f"{root}/{path}").read()


def with_tables(sql, folder):
    tables = [file[:-8] for file in sorted(os.listdir(folder)) if file.endswith(".parquet")]
    return "".join(f"CREATE VIEW {table} AS SELECT * FROM '{folder}/{table}.parquet'; " for table in tables if re.search(rf"\b{table}\b", sql, re.I)) + sql


tpch = json.loads(subprocess.run([f"{root}/local/tools/bin/duckdb", "-no-agent", "-json", "-c", "LOAD tpch; FROM tpch_queries()"], check=True, capture_output=True, text=True).stdout)
tpcds = {query.split("\n", 1)[0].strip(): query.split("\n", 1)[1] for query in text("crates/runtime/tests/queries/tpcds.sql").split("-- query ")[1:]}
clickbench = text("scripts/standard/queries/clickbench.sql").splitlines()
lineitem = "FROM lineitem WHERE l_shipdate <= DATE '1998-09-02' GROUP BY l_shipmode"

queries = {f"TPC-H Q{row['query_nr']}": with_tables(row["query"], f"{data}/tpch/tables") for row in tpch if row["query_nr"] in [1, 3, 12, 14, 19]}
queries |= {f"ClickBench Q{number}": f"CREATE VIEW hits AS SELECT * FROM '{data}/hits/hits_*.parquet'; {clickbench[number - 1]}" for number in [11, 12, 13, 22, 26, 27, 31]}
queries |= {f"TPC-DS Q{number}": with_tables(tpcds[str(number)], f"{data}/tpcds/export") for number in [7, 43, 88]}
queries |= {
    "text key, most rows": with_tables(f"SELECT l_shipmode, sum(l_quantity), max(l_linestatus) {lineitem}", f"{data}/tpch/tables"),
    "text filter, most rows": with_tables("SELECT sum(l_quantity), sum(l_extendedprice) FROM lineitem WHERE l_shipmode <> 'AIR'", f"{data}/tpch/tables"),
    "all rows": with_tables("SELECT sum(l_quantity), sum(l_partkey), min(l_shipdate) FROM lineitem", f"{data}/tpch/tables"),
    "few rows": with_tables("SELECT sum(l_quantity), max(l_comment) FROM lineitem WHERE l_partkey < 2000", f"{data}/tpch/tables"),
}
# These files are made below.
queries |= {kind: f"SELECT l_shipmode, sum(l_quantity), max(l_comment) FROM '{{folder}}/lines.{kind.lower()}' WHERE l_shipdate <= DATE '1998-09-02' GROUP BY 1" for kind in ["CSV", "JSON"]}


def run(program, sql):
    """The CPU time in ms, and the result in any order, without the last digits of floats."""
    with tempfile.TemporaryFile() as output:
        process = subprocess.Popen([program, sql], stdout=output)
        _, status, usage = os.wait4(process.pid, 0)
        output.seek(0)
        result = re.sub(r"-?\d+\.\d+(e[+-]?\d+)?", lambda number: f"{float(number.group()):.9g}", output.read().decode())
    if status:
        sys.exit(f"{program} can't run this: {sql}")
    return (usage.ru_utime + usage.ru_stime) * 1e3, sorted(result.splitlines())


programs, names = sys.argv[1:3], sys.argv[3:]
if len(programs) < 2:
    sys.exit(__doc__)
os.sched_setaffinity(0, {max(os.sched_getaffinity(0)) - 1})
with tempfile.TemporaryDirectory() as folder:
    # A fresh copy starts faster than a program from an hour ago.
    programs = [shutil.copy(program, f"{folder}/{name}") for program, name in zip(programs, ["before", "after"])]
    for kind in ["csv", "json"]:
        subprocess.run([programs[0], f"COPY (SELECT * FROM '{data}/tpch/tables/lineitem.parquet' LIMIT 200000) TO '{folder}/lines.{kind}'"], check=True, stdout=subprocess.DEVNULL)
    sums, slower, wrong = [0, 0], [], []
    print(f"{f'CPU time in ms, best of {rounds}':27}{'before':>9}{'after':>9}")
    for name, sql in queries.items():
        if names and not any(part.lower() in name.lower() for part in names):
            continue
        measured = {program: [] for program in programs}
        for turn in range(rounds):
            for program in programs if turn % 2 == 0 else programs[::-1]:
                measured[program].append(run(program, sql.replace("{folder}", folder)))
        times = [min(time for time, _ in measured[program]) for program in programs]
        sums = [total + time for total, time in zip(sums, times)]
        is_slower, is_wrong = times[1] > noise * times[0], measured[programs[0]][0][1] != measured[programs[1]][0][1]
        slower += [name] * is_slower
        wrong += [name] * is_wrong
        print(f"{name:27}{times[0]:9.1f}{times[1]:9.1f} {times[1] / times[0] - 1:+7.1%}{'   <- slower' if is_slower else ''}{'   <- another result' if is_wrong else ''}", flush=True)
print(f"{'all together':27}{sums[0]:9.1f}{sums[1]:9.1f} {sums[1] / sums[0] - 1:+7.1%}")
if slower:
    print(f"Slower: {', '.join(slower)}. If that stays when you run only these again, look for the reason.")
sys.exit(1 if wrong else 0)
