#!/usr/bin/env python3
"""Runs ClickBench, TPC-H, TPC-DS and the Join Order Benchmark in four engines, each through its own command-line tool:

    scripts/standard/run.py --scale 100 --hits 100                         # everything
    scripts/standard/run.py --scale 100 --hits 100 --only tpch,job --engines asmsql,duckdb
    scripts/standard/run.py --scale 100 --hits 100 --check                 # compares results instead of measuring

It needs the data from `scripts/standard/data.sh`, the engines in `local/tools/bin`, and `asmsql` from `cargo build --release`.

Each query first runs once in a process of its own, with a time limit. Then a second process runs it again a few times, and the best and the median of these count, unless the first run took longer than a minute. All
engines have the same limit of memory. Times go to a file with tabs, one line for each query and engine, and a query that's in there already isn't run again. So the
benchmark can go on after it was stopped.
"""

import argparse, csv, io, math, os, pathlib, re, signal, statistics, subprocess, sys, tempfile, time

ROOT = pathlib.Path(__file__).resolve().parents[2]
BIN = ROOT / "local/tools/bin"
# What somebody has in `~/.config/asmsql/init.sql` shouldn't change anything here.
os.environ["XDG_CONFIG_HOME"] = "/nothing"
ENGINES = ["asmsql", "duckdb", "datafusion", "clickhouse"]
BENCHMARKS = ["clickbench", "tpch", "tpcds", "job"]
UNITS = {"ns": 1e-6, "µs": 1e-3, "ms": 1.0, "s": 1000.0}

# What standard SQL expects, but isn't ClickHouse's default.
CLICKHOUSE = {
    "join_use_nulls": 1, "group_by_use_nulls": 1, "aggregate_functions_null_for_empty": 1, "union_default_mode": "DISTINCT", "intersect_default_mode": "DISTINCT",
    "except_default_mode": "DISTINCT", "allow_experimental_correlated_subqueries": 1, "data_type_default_nullable": 1, "cast_keep_nullable": 1,
}

# If a name is both a column and an alias, some queries mean the one and some the other. ClickHouse has to be told, so the second is tried if the first is an error.
ALIASES = set()

# Queries of ClickBench where several rows are equally good for the last places before the `LIMIT`. So engines return different ones, and we do from one run to the next, because it depends on which
# thread is first. That was checked on 2026-12-31 with 10 of the 100 files: sorted by all columns, two versions of ours return the same. With other files, there may be more of them.
TIES = {
    "q18": "It has no order at all",
    "q22": "Few of the texts have a count of their own",
    "q25": "Several rows have the same second in `EventTime`",
    "q31": "Several groups have the same count",
    "q32": "Nearly all groups have a single row",
    "q33": "Nearly all groups have a single row",
    "q39": "After the first 1,000 groups, many have the same count",
    "q40": "After the first 1,000 groups, many have the same count",
    "q41": "After the first 100 groups, many have the same count",
    "q42": "After the first 10,000 groups, nearly all have the same count",
}


def with_all_columns(sql, count):
    """The same query, but rows that are equal in its order are sorted by all of its columns."""
    start, limit = sql.rsplit(" LIMIT ", 1)
    columns = ", ".join(str(number) for number in range(1, count + 1))
    return f"{start}{',' if ' ORDER BY ' in start else ' ORDER BY'} {columns} LIMIT {limit}"


def queries(benchmark, scale):
    """The names of all queries, with their SQL in a single line."""
    here = ROOT / "scripts/standard/queries"
    one_line = lambda sql: " ".join(" ".join(line.split("--")[0] for line in sql.splitlines()).split()).rstrip("; ")
    if benchmark == "clickbench":
        return [(f"q{i}", sql.rstrip(";")) for i, sql in enumerate((here / "clickbench.sql").read_text().splitlines(), 1)]
    if benchmark == "tpch":
        found = []
        for i in range(1, 23):
            own = here / f"tpch_q{i:02}.sql"
            sql = (own if own.exists() else ROOT / f"crates/cli/benches/tpch/q{i:02}.sql").read_text()
            # The specification divides this by the scale factor.
            sql = sql.replace("0.0001000000", f"{0.0001 / scale:.10f}") if i == 11 else sql
            found.append((f"q{i}", re.sub(r"\{(\w+)\}", r"\1", one_line(sql))))
        return found
    if benchmark == "tpcds":
        parts = (ROOT / "crates/runtime/tests/queries/tpcds.sql").read_text().split("-- query ")[1:]
        return [(f"q{number}", one_line(sql)) for number, sql in (part.split("\n", 1) for part in parts)]
    files = [file for file in (ROOT / "local/data/job/queries").glob("*.sql") if file.stem[0].isdigit()]
    files.sort(key=lambda file: (int(file.stem[:-1]), file.stem))
    # `at` is a keyword for some.
    return [(file.stem, re.sub(r"\bat\b(?=\.|,| )", "akat", one_line(file.read_text()))) for file in files]


def tables(benchmark, scale, hits):
    """The names of all tables, with their files."""
    if benchmark == "clickbench":
        return {"hits": f"{ROOT}/local/data/standard/hits-{hits}/hits_*.parquet"}
    folder = ROOT / ("local/data/job" if benchmark == "job" else f"local/data/standard/{benchmark}-{scale}")
    return {file.stem: str(file) for file in sorted(folder.glob("*.parquet"))}


def clickhouse_sql(sql):
    """The same query in its dialect. Only these changes are needed, for ClickBench's Q19 and Q43, and TPC-DS's Q47, Q49, Q57 and Q75."""
    # Columns of a subquery keep the name of the table in theirs.
    sql = re.sub(r"\bv2 AS \(SELECT .*? psum", lambda found: re.sub(r"\bv1\.(\w+)", r"v1.\1 AS \1", found[0]), sql)
    # Names of tables are case-sensitive, and `0.0` is a float.
    sql = re.sub(r"\) CATALOG WHERE", ") catalog WHERE", sql)
    sql = re.sub(r"(COALESCE\(\w+, ?)0\.0\)", r"\1CAST(0 AS DECIMAL(7, 2)))", sql)
    return re.sub(r'make_timestamp\(("\w+") \* 1000000\)', r"toDateTime(\1, 'UTC')", sql).replace("\\", "\\\\")


def command(engine, tables, sql, runs, show):
    """What to run, and its input. With `show`, it prints the result as CSV or similar, instead of only the time."""
    words = set(re.findall(r"\w+", sql))
    used = {name: file for name, file in tables.items() if name in words}
    repeated = f"{sql};\n" * runs
    if engine == "asmsql":
        views = "".join(f"CREATE VIEW {name} AS SELECT * FROM '{file}'; " for name, file in used.items())
        return [str(ROOT / "target/release/asmsql"), "--timing", views + repeated.rstrip(";\n")], ""
    if engine == "duckdb":
        views = "".join(f"CREATE VIEW {name} AS SELECT * FROM '{file}';\n" for name, file in used.items())
        mode = ".mode csv\n.nullvalue NULL\n" if show else ".mode trash\n"
        return [str(BIN / "duckdb"), "-no-agent", "-batch", "-bail"], f"SET enable_progress_bar = false;\nSET binary_as_string = true;\n{views}{mode}.timer on\n{repeated}"
    if engine == "datafusion":
        folder = lambda file: file.replace("hits_*.parquet", "")
        views = "".join(f"CREATE EXTERNAL TABLE {name} STORED AS PARQUET LOCATION '{folder(file)}';\n" for name, file in used.items())
        for ours, theirs in [(" // ", " / "), ("make_timestamp(", "to_timestamp_micros(")]:
            repeated = repeated.replace(ours, theirs)
        shown = ["--format", "csv", "--maxrows", "inf"] if show else ["--format", "table", "--maxrows", "0"]
        return [str(BIN / "datafusion-cli"), *shown], f"SET datafusion.execution.parquet.binary_as_string = true;\n{views}SELECT 'measured from here';\n{repeated}"
    views = "".join(f"CREATE VIEW {name} AS SELECT * FROM file('{file}', Parquet);\n" for name, file in used.items())
    sql = clickhouse_sql(sql)
    settings = [f"--{name}={value}" for name, value in {**CLICKHOUSE, "prefer_column_name_to_alias": int(sql not in ALIASES)}.items()]
    ending = "FORMAT CSVWithNames" if show else "FORMAT Null"
    return [str(BIN / "clickhouse"), "local", "--tmp", "--time", *settings], views + f"SELECT 'measured from here' FORMAT Null;\n" + f"{sql} {ending};\n" * runs


def times(engine, out, err, runs):
    """The milliseconds of each run, or none if there aren't enough."""
    if engine == "asmsql":
        found = [float(number) * UNITS[unit] for number, unit in re.findall(r"^([\d.]+)(ns|µs|ms|s) in total", err, re.M)]
    elif engine == "duckdb":
        found = [float(seconds) * 1000 for seconds in re.findall(r"Run Time \(s\): real ([\d.]+)", out)]
    elif engine == "datafusion":
        found = [float(seconds) * 1000 for seconds in re.findall(r"^Elapsed ([\d.]+) seconds", out, re.M)]
    else:
        found = [float(seconds) * 1000 for seconds in re.findall(r"^([\d.]+)$", err, re.M)]
    return found[-runs:] if len(found) >= runs else []


class Failed(Exception):
    pass


def execute(engine, tables, sql, runs, limit, show=False, cores=None):
    """Its times and what it prints."""
    args, text = command(engine, tables, sql, runs, show)
    if cores:
        args = ["taskset", "-c", f"0-{cores - 1}", *args]
    if MEMORY:
        args = ["systemd-run", "--user", "--scope", "--quiet", "-p", f"MemoryMax={MEMORY}G", "-p", "MemorySwapMax=0", *args]
    # ClickHouse keeps its views in the current directory, and others spill there.
    with tempfile.TemporaryDirectory() as folder, tempfile.TemporaryFile("w+", errors="replace") as out, tempfile.TemporaryFile("w+", errors="replace") as err, tempfile.TemporaryFile("w+") as given:
        given.write(text)
        given.seek(0)
        process = subprocess.Popen(args, stdin=given, stdout=out, stderr=err, cwd=folder, start_new_session=True)
        try:
            code = process.wait(limit)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise Failed(f"timeout: longer than {limit} s")
        out.seek(0), err.seek(0)
        out, err = out.read(), err.read()
    found = times(engine, out, err, runs)
    if code != 0 or not found:
        message = next((line.strip() for line in (err + "\n" + out).splitlines() if re.search(r"error|exception|panicked", line, re.I)), "")
        kind = "killed, probably for its memory" if code in (-9, 137) else f"exit code {code}"
        raise Failed(f"error: {message[:300] or kind}")
    return found, out


def once(engine, tables, sql, limit, show=False, cores=None):
    try:
        return execute(engine, tables, sql, 1, limit, show, cores)
    except Failed as error:
        if engine != "clickhouse" or not re.search("NOT_AN_AGGREGATE|ILLEGAL_AGGREGATION|UNKNOWN_IDENTIFIER|not under aggregate|Unknown expression|inside another", str(error)):
            raise
    ALIASES.add(clickhouse_sql(sql))
    return execute(engine, tables, sql, 1, limit, show, cores)


def measure(engine, tables, sql, limit, cores):
    first = once(engine, tables, sql, limit, cores=cores)[0][0]
    if first > 60_000:
        return first, first, 1
    # As in `cargo bench`: fewer runs for long queries, and at least 0.1 s of warm-up in the new process.
    runs, warmups = (3 if first > 1000 else 9), math.ceil(100 / max(first, 1))
    found = execute(engine, tables, sql, warmups + runs, limit * (warmups + runs), cores=cores)[0][warmups:]
    return min(found), statistics.median(found), runs


def rows(engine, text):
    """The rows of a result, sorted, with numbers that can be compared."""
    if engine == "asmsql":
        lines = [line.split("\t") for line in text.rstrip("\n").split("\n")]
    else:
        kept = [line for line in text.splitlines(keepends=True) if not re.match(r"Run Time|Elapsed |\d+ row\(s\) |DataFusion CLI|\\q$", line)]
        # DataFusion also prints the marker before the query.
        lines = list(csv.reader(io.StringIO("".join(kept).split("measured from here\n")[-1])))
        lines = [line for line in lines if line]

    def value(cell):
        if cell in ("NULL", "\\N", ""):
            return ""
        if cell in ("true", "false"):
            return cell == "true" and 1.0 or 0.0
        try:
            return float(cell)
        except ValueError:
            return re.sub(r"(\d)T(\d)", r"\1 \2", cell)

    return sorted(([value(cell) for cell in line] for line in lines[1:]), key=lambda row: [(isinstance(v, str), f"{v:.4g}" if isinstance(v, float) else v) for v in row])


def same(a, b):
    near = lambda x, y: x == y or isinstance(x, float) and isinstance(y, float) and (math.isclose(x, y, rel_tol=1e-6, abs_tol=1e-6) or math.isnan(x) and math.isnan(y))
    return len(a) == len(b) and all(len(x) == len(y) and all(map(near, x, y)) for x, y in zip(a, b))


def check(benchmark, all_tables, chosen, engines, limit):
    """Compares with DuckDB. If it's [known](TIES) that different rows can be right, they're sorted by all columns. There can be more queries like that."""
    for name, sql in chosen:
        results = {}
        if benchmark == "clickbench" and name in TIES:
            found = rows("duckdb", once("duckdb", all_tables, sql, limit, show=True)[1])
            sql = with_all_columns(sql, len(found[0]))
        for engine in dict.fromkeys(["duckdb", *engines]):
            try:
                results[engine] = rows(engine, once(engine, all_tables, sql, limit, show=True)[1])
            except Failed as error:
                print(benchmark, name, engine, error, sep="\t", flush=True)
        for engine in results.keys() - {"duckdb"} if "duckdb" in results else []:
            theirs, own = results["duckdb"], results[engine]
            if not same(theirs, own):
                columns = lambda rows: [sorted(map(str, column)) for column in zip(*[[f"{v:.5g}" if isinstance(v, float) else v for v in row] for row in rows])]
                equal = f"{sum(a == b for a, b in zip(columns(theirs), columns(own)))} of {len(theirs[0]) if theirs else 0} columns are the same"
                example = next(((a, b) for a, b in zip(theirs, own) if not same([a], [b])), "")
                print(benchmark, name, engine, f"different: {len(theirs)} rows in DuckDB, {len(own)} here, {equal}", str(example)[:300], sep="\t", flush=True)
        print(benchmark, name, "checked", sep="\t", flush=True)


def warm(files):
    """Reads all files from the start to the end, so that they're in memory. How they got there can make a difference, so they're dropped first."""
    subprocess.run("sync; echo 1 | sudo -n tee /proc/sys/vm/drop_caches > /dev/null", shell=True, check=True)
    subprocess.run(f"ls {' '.join(files)} | xargs -P 8 -n 1 cat > /dev/null", shell=True, check=True)


def main():
    global MEMORY
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--scale", type=int, default=1)
    parser.add_argument("--hits", type=int, default=10)
    parser.add_argument("--only", default=",".join(BENCHMARKS))
    parser.add_argument("--engines", default=",".join(ENGINES))
    parser.add_argument("--queries", help="only these, such as q1,q6")
    parser.add_argument("--limit", type=int, default=120, help="seconds for one run of a query")
    parser.add_argument("--memory", type=int, default=0, help="GB for one engine. 0 for no limit")
    parser.add_argument("--cores", type=int, help="only use this many")
    parser.add_argument("--output", type=pathlib.Path, default=ROOT / "local/standard.tsv")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    MEMORY = args.memory
    cores = args.cores or os.cpu_count()
    engines = args.engines.split(",")
    done = {tuple(line.split("\t")[:4]) for line in args.output.read_text().splitlines()} if args.output.exists() else set()
    for benchmark in args.only.split(","):
        all_tables = tables(benchmark, args.scale, args.hits)
        size = {"clickbench": f"{args.hits} files", "job": "all"}.get(benchmark, f"sf{args.scale}")
        chosen = [(name, sql) for name, sql in queries(benchmark, args.scale) if not args.queries or name in args.queries.split(",")]
        warm(all_tables.values())
        if args.check:
            check(benchmark, all_tables, chosen, engines, args.limit)
            continue
        for name, sql in chosen:
            for engine in engines:
                if (f"{benchmark} {size}", str(cores), name, engine) in done:
                    continue
                try:
                    best, median, runs = measure(engine, all_tables, sql, args.limit, args.cores)
                    result = [f"{best:.3f}", f"{median:.3f}", str(runs), ""]
                except Failed as error:
                    result = ["", "", "0", str(error).replace("\t", " ")]
                with args.output.open("a") as file:
                    print(f"{benchmark} {size}", cores, name, engine, *result, sep="\t", file=file)
                print(time.strftime("%H:%M:%S"), benchmark, name, engine, *result, flush=True)


if __name__ == "__main__":
    main()
