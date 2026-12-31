#!/usr/bin/env python3
"""Shows how well queries use many cores: `scripts/scaling.py <folder> <query>...`

The folder has a Parquet file for each table, or `hits_*.parquet` for the table `hits`. A query is `tpcds 59`, `tpch 21`, `clickbench 5`, or SQL about these tables. Each one runs with 1
core, and then with twice as many until all are used. If the CPU time stays the same, but the time on the clock doesn't get shorter, something runs on a single thread, or waits. If the CPU
time grows, the cores are in each other's way. Then `EXPLAIN ANALYZE` says when each step was done. The machine shouldn't do anything else meanwhile.

With `PERF=1`, it shows which functions take more CPU time with all cores than with half of them. That needs `perf`, `sudo sysctl kernel.perf_event_paranoid=1 kernel.kptr_restrict=0`,
and a build that keeps frame pointers, because `perf` can't follow the stack through generated code otherwise:
`RUSTFLAGS="-C target-cpu=native -C force-frame-pointers=yes" cargo build --release -p cli --target-dir target/profiled`. Pass it as `SQLASM`."""
import collections, json, os, re, subprocess, sys, tempfile, time

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# What somebody has in `~/.config/asmsql/init.sql` shouldn't change anything here.
os.environ["XDG_CONFIG_HOME"] = "/nothing"
asmsql = os.environ.get("SQLASM", f"{root}/target/release/asmsql")
folder, queries = os.path.abspath(sys.argv[1]), sys.argv[2:]
cores = sorted(os.sched_getaffinity(0))
# For profiles: samples in each second of CPU time, how often a query runs, and how many functions are shown.
FREQUENCY, PROFILED, SHOWN = 499, 5, 25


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
    process = subprocess.Popen([asmsql, sql], stdout=subprocess.DEVNULL, preexec_fn=lambda: os.sched_setaffinity(0, cores[:count]))
    _, status, usage = os.wait4(process.pid, 0)
    if status:
        sys.exit(f"failed: {sql}")
    return (time.perf_counter() - start) * 1000, usage.ru_utime * 1000, usage.ru_stime * 1000


def short(symbol):
    """The name of a function without its type parameters and hash."""
    symbol = re.sub(r"\+0x[0-9a-f]+$", "", symbol)
    while (shorter := re.sub(r"::<[^<>]*>|(?<=\w)<[^<>]*>", "", symbol)) != symbol:
        symbol = shorter
    return symbol[:110]


def profile(sql, count, used):
    """The CPU time of each function in ms with only the first cores, which `used` this much in total, and where it was called and which addresses in it took the longest. `perf` doesn't know the names of
    generated kernels, but each has its own memory. So they're called after the function that runs them, and how many pages they have."""
    times, callers, places = collections.Counter(), collections.defaultdict(collections.Counter), collections.defaultdict(collections.Counter)
    with tempfile.TemporaryDirectory() as directory:
        for _ in range(PROFILED):
            record = ["perf", "record", "-q", "-F", str(FREQUENCY), "--call-graph", "fp", "-o", f"{directory}/perf", asmsql, views(sql) + sql]
            result = subprocess.run(record, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, preexec_fn=lambda: os.sched_setaffinity(0, cores[:count]))
            if result.returncode:
                sys.exit(f"perf failed: {result.stderr}")
            fields = ["perf", "script", "-i", f"{directory}/perf", "--no-inline", "--show-mmap-events", "-F", "comm,pid,time,period,ip,sym,symoff,dso"]
            text = subprocess.run(fields, capture_output=True, text=True, check=True).stdout
            kernels = {}
            for sample in text.split("\n\n"):
                for start, length in re.findall(r"PERF_RECORD_MMAP2? .*\[(0x[0-9a-f]+)\((0x[0-9a-f]+)\).*r-xp //anon", sample):
                    # Linux joins the memory of neighbours, so only the pages that are new belong to this one.
                    pages = range(int(start, 16), int(start, 16) + int(length, 16), 4096)
                    new = [page for page in pages if page not in kernels] or pages
                    kernels.update((page, (new[0], len(new))) for page in new)
                frames = re.findall(r"^\s+([0-9a-f]+) (.*) \((.*?)\)$", sample, re.M)
                # `perf` samples new threads more often at first, so not every sample stands for the same time.
                header = re.search(r"^\S.* [\d.]+: +(\d+)", sample, re.M)
                if not frames or not header:
                    continue
                cycles = int(header[1])
                address, symbol, library = int(frames[0][0], 16), *frames[0][1:]
                known = [short(name) for _, name, _ in frames[1:] if name != "[unknown]"]
                ours = [name for name in known if "runtime::" in name and "tokio::" not in name and "std::" not in name]
                start, pages = kernels.get(address & ~4095, (None, 0))
                if pages:
                    name, place = f"generated, {pages} pages, in {ours[0] if ours else '?'}", f"+{address - start:x}"
                else:
                    system = "kernel" in library
                    name, place = ("system: " if system else "") + short(symbol), f"+{symbol.rpartition('+0x')[2]}"
                times[name] += cycles
                places[name][place] += cycles
                callers[name][" < ".join((ours[1:] if pages else known)[:5])] += cycles
    in_ms = used / times.total()
    scaled = lambda counter: collections.Counter({key: number * in_ms for key, number in counter.items()})
    return scaled(times), {name: scaled(found) for name, found in callers.items()}, {name: scaled(found) for name, found in places.items()}


def compare(sql, used):
    """Prints what takes more CPU time with more cores. `used` has the CPU time for both numbers of cores."""
    counts = list(used)
    (few, _, _), (many, callers, places) = (profile(sql, count, used[count]) for count in counts)
    print(f"\nCPU time in ms, by how much it grows\n{f'{counts[0]} cores':>9} {f'{counts[1]} cores':>9}\n{few.total():9.1f} {many.total():9.1f}  everything")
    for name in sorted(few | many, key=lambda name: few[name] - many[name])[:SHOWN]:
        print(f"{few[name]:9.1f} {many[name]:9.1f}  {name}")
        if many[name] < many.total() / 50:
            continue
        print(f"{'':21}  hottest: " + ", ".join(f"{place} {time:.0f}" for place, time in places[name].most_common(6)))
        for caller, time in callers[name].most_common(3):
            print(f"{'':21}  {time:.0f} from {caller}")


for query in queries:
    sql = sql_of(query)
    print(f"\n=== {query}\n{'cores':>5} {'clock':>9} {'user':>9} {'system':>9}  cores in use")
    counts = [2**power for power in range(20) if 2**power < len(cores)] + [len(cores)]
    used = {}
    for count in counts:
        # The first run may read from the disk.
        clock, user, system = min(run(views(sql) + sql, count) for _ in range(4))
        used[count] = user + system
        print(f"{count:5} {clock:9.1f} {user:9.1f} {system:9.1f}  {(user + system) / clock:5.1f}")
    if os.environ.get("PERF"):
        compare(sql, {count: used[count] for count in counts[-2:]})
        continue
    plan = subprocess.run([asmsql, views(sql) + "EXPLAIN ANALYZE " + sql], capture_output=True, text=True).stdout.replace(folder + "/", "")
    # Not how the plan was made, only what ran, and when.
    lines = [line for line in plan.splitlines() if re.match(r" *[\d,.]+ ms", line) and " changed query " not in line or " in total" in line]
    print("\n".join(line[:240] for line in lines))
