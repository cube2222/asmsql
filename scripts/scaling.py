#!/usr/bin/env python3
"""Shows how well queries use many cores: `scripts/scaling.py <folder> <query>...`

The folder has a Parquet file for each table, or `hits_*.parquet` for the table `hits`. A query is `tpcds 59`, `tpch 21`, `clickbench 5`, or SQL about these tables. Each one runs with 1
core, and then with twice as many until all are used. If the CPU time stays the same, but the time on the clock doesn't get shorter, something runs on a single thread, or waits. If the CPU
time grows, the cores are in each other's way. Then `EXPLAIN ANALYZE` says when each step was done. The machine shouldn't do anything else meanwhile.

With `PERF=1`, it shows where the CPU time goes with half of the cores and with all of them instead. That needs `perf`, and `sudo sysctl kernel.perf_event_paranoid=1`."""
import json, os, re, subprocess, sys, tempfile, time

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sqlasm = os.environ.get("SQLASM", f"{root}/target/release/sqlasm")
folder, queries = os.path.abspath(sys.argv[1]), sys.argv[2:]
cores = sorted(os.sched_getaffinity(0))


def sql_of(query):
    benchmark = re.fullmatch(r"(tpch|tpcds|clickbench) q?(\d+)", query)
    if not benchmark:
        return query
    name, number = benchmark.groups()
    if name == "clickbench":
        return open(f"{root}/scripts/standard/queries/clickbench.sql").read().splitlines()[int(number) - 1]
    command = f"LOAD {name}; SELECT query FROM {name}_queries() WHERE query_nr = {number}"
    return json.loads(subprocess.run([f"{root}/local/tools/bin/duckdb", "-no-agent", "-json", "-c", command], check=True, capture_output=True, text=True).stdout)[0]["query"]


def views(sql):
    """Only for the tables that it has."""
    files = [name for name in sorted(os.listdir(folder)) if name.endswith(".parquet")]
    paths = {"hits": f"{folder}/hits_*.parquet"} if any(name.startswith("hits_") for name in files) else {name[:-8]: f"{folder}/{name}" for name in files}
    return "".join(f"CREATE VIEW {name} AS SELECT * FROM '{path}'; " for name, path in paths.items() if re.search(rf"\b{re.escape(name)}\b", sql, re.I))


def run(sql, count):
    """The times on the clock and of the CPU in ms, with only the first cores."""
    start = time.perf_counter()
    process = subprocess.Popen([sqlasm, sql], stdout=subprocess.DEVNULL, preexec_fn=lambda: os.sched_setaffinity(0, cores[:count]))
    _, status, usage = os.wait4(process.pid, 0)
    if status:
        sys.exit(f"failed: {sql}")
    return (time.perf_counter() - start) * 1000, usage.ru_utime * 1000, usage.ru_stime * 1000


def profile(sql, count):
    """Where the CPU time goes, with only the first cores. Generated code has no names."""
    with tempfile.TemporaryDirectory() as directory:
        run = ["perf", "record", "-q", "-F", "499", "--call-graph", "dwarf,16384", "-o", f"{directory}/perf", sqlasm, views(sql) + sql]
        result = subprocess.run(run, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, preexec_fn=lambda: os.sched_setaffinity(0, cores[:count]))
        if result.returncode:
            sys.exit(f"perf failed: {result.stderr}")
        report = lambda *options: subprocess.run(["perf", "report", "-i", f"{directory}/perf", "--stdio", "-q", "--no-inline", *options], capture_output=True, text=True).stdout
        flat = [line for line in report("--no-children", "-g", "none", "--sort", "dso,symbol").splitlines() if "%" in line]
        print(f"\n--- {count} cores, by function\n" + "\n".join(line[:180] for line in flat[:25]))
        callers = [line for line in report("--no-children", "-g", "caller,0.5,callee,function,percent", "--max-stack", "12", "--sort", "symbol", "--percent-limit", "4").splitlines() if line.strip()]
        print(f"\n--- {count} cores, who calls the largest ones\n" + "\n".join(line[:180] for line in callers[:110]))


for query in queries:
    sql = sql_of(query)
    print(f"\n=== {query}\n{'cores':>5} {'clock':>9} {'user':>9} {'system':>9}  cores in use")
    counts = [2**power for power in range(20) if 2**power < len(cores)] + [len(cores)]
    for count in counts:
        # The first run may read from the disk.
        clock, user, system = min(run(views(sql) + sql, count) for _ in range(4))
        print(f"{count:5} {clock:9.1f} {user:9.1f} {system:9.1f}  {(user + system) / clock:5.1f}")
    if os.environ.get("PERF"):
        for count in counts[-2:]:
            profile(sql, count)
        continue
    plan = subprocess.run([sqlasm, views(sql) + "EXPLAIN ANALYZE " + sql], capture_output=True, text=True).stdout.replace(folder + "/", "")
    # Not how the plan was made, only what ran, and when.
    lines = [line for line in plan.splitlines() if re.match(r" *[\d,.]+ ms", line) and " changed query " not in line or " in total" in line]
    print("\n".join(line[:240] for line in lines))
