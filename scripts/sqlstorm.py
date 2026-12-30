#!/usr/bin/env python3
"""Runs queries of SQLStorm (https://github.com/SQL-Storm/SQLStorm) in our engine and in DuckDB, and compares results and times.

    sqlstorm.py fetch               downloads the queries into local/sqlstorm
    sqlstorm.py run [1000] [seed]   runs this many of them, chosen at random. The same seed always chooses the same ones
    sqlstorm.py show tpch/123       prints a query of the open part, with its times

So that we don't overfit to it, only a tenth of the queries is open. It's always the same tenth, whatever the seed is. For all others, this
only prints totals, and `show` refuses them. The only exception are those with a wrong result or a panic. They have to be fixed, so they
move to the open part for good, which is recorded in scripts/sqlstorm_opened.txt. Being slow is no reason, or we'd get to see the slowest
ones over time. If DuckDB doesn't always return the same itself, a different result is no reason either.

Only open queries are plain files, in local/sqlstorm/open. All others are in an archive, so that nobody finds them by accident, such as with
`grep`. Don't unpack it by hand.

What DuckDB returned, and how long it took, is kept in local/sqlstorm, with a folder for each number of cores and limit of memory. Times only mean something if both ran on a quiet
machine. Delete the folder to measure DuckDB again.

Both may use the same amount of memory for a query, 4 GB unless MEMORY says something else, and neither writes anything to disk. All of it needs about 3 GB more than that, so with
MEMORY=3, it fits next to other jobs of scripts/heavy.sh. ROUGH=1 is for that as well: queries don't run again if the machine wasn't quiet, so times are only rough.
"""
import csv, gzip, hashlib, io, json, math, os, random, re, select, shutil, statistics, subprocess, sys, tempfile, time
from collections import Counter
from pathlib import Path

repo = Path(__file__).resolve().parents[1]
home = (repo / "local/data").resolve().parent / "sqlstorm"
archive = home / "closed.json.gz"
duckdb = repo / "local/tools/bin/duckdb"
folders = {"tpch": "tpch/tables", "tpcds": "tpcds/export", "job": "job"}
SECONDS, MOST_ROWS = 5, 100_000
MEMORY = int(os.environ.get("MEMORY", 4))
kept_results = home / f"duckdb-{os.cpu_count()}-cores-{MEMORY}-GB{'-rough' if 'ROUGH' in os.environ else ''}"
# `string_agg` can return texts of any length.
csv.field_size_limit(sys.maxsize)

opened = repo / "scripts/sqlstorm_opened.txt"
moved = set(opened.read_text().split()) if opened.exists() else set()


def is_open(name):
    return name in moved or int(hashlib.md5(name.encode()).hexdigest(), 16) % 10 == 0


def fetch():
    home.mkdir(exist_ok=True)
    closed = {}
    with tempfile.TemporaryDirectory(dir=home) as folder:
        subprocess.run(["git", "clone", "--quiet", "--depth", "1", "--filter=blob:none", "--sparse", "https://github.com/SQL-Storm/SQLStorm.git", folder], check=True)
        subprocess.run(["git", "sparse-checkout", "set", "--no-cone", "/LICENSE", *(f"/v1.0/{name}/queries/" for name in folders)], cwd=folder, check=True)
        shutil.copy(f"{folder}/LICENSE", home)
        for name in folders:
            for file in Path(folder, "v1.0", name, "queries").glob("*.sql"):
                query, sql = f"{name}/{file.stem}", file.read_text().strip().rstrip(";")
                if is_open(query):
                    write_open(query, sql)
                else:
                    closed[query] = sql
    archive.write_bytes(gzip.compress(json.dumps(closed).encode()))
    print(f"{len(open_queries())} open queries, and {len(closed)} closed ones")


def write_open(query, sql):
    file = home / "open" / f"{query}.sql"
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(sql + "\n")


def open_queries():
    return {f"{file.parent.name}/{file.stem}": file.read_text().strip() for file in (home / "open").glob("*/*.sql")}


def all_queries():
    return json.loads(gzip.decompress(archive.read_bytes())) | open_queries()


class DuckDB:
    """A process that runs one query after the other. If one takes too long, it ends, and there's a new one for the next."""

    def __init__(self, name):
        self.name, self.process = name, None

    def start(self, tables=None):
        self.process = subprocess.Popen([duckdb, "-no-agent", "-batch", "-init", "/dev/null"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        os.set_blocking(self.process.stdout.fileno(), False)
        tables = (tables or repo / "local/data" / folders[self.name]).glob("*.parquet")
        views = "".join(f"CREATE VIEW {file.stem} AS SELECT * FROM '{file.resolve()}';\n" for file in tables)
        self.ask(f"SET memory_limit = '{MEMORY}GB'; SET temp_directory = '';\n{views}.mode csv\n.headers off\n.nullvalue NULL\n", 20)

    def ask(self, text, seconds):
        """What it prints, or `None` if that takes too long."""
        self.process.stdin.write((text + "\n.print is-done\n").encode())
        self.process.stdin.flush()
        printed, end = b"", time.monotonic() + seconds
        while b"is-done\n" not in printed:
            left = end - time.monotonic()
            if left <= 0 or not select.select([self.process.stdout], [], [], left)[0]:
                self.stop()
                return None
            part = self.process.stdout.read()
            if part == b"":
                self.stop()
                return None
            printed += part or b""
        return printed.split(b"is-done\n")[0].decode(errors="replace")

    def stop(self):
        if self.process:
            self.process.kill()
            self.process.wait()
            self.process = None

    def run(self, number, sql, keep):
        kept = kept_results / self.name / f"{number}.json.gz"
        if keep and kept.exists():
            return json.loads(gzip.decompress(kept.read_bytes()))
        if not self.process:
            self.start()
        result = {"ms": None, "rows": None, "error": "slow"}
        with tempfile.NamedTemporaryFile(dir=home) as file:
            times, printed = [], self.ask(f".timer on\n.output {file.name}\n{sql}\n;\n.output\n.timer off", 2 * SECONDS)
            # Some results have GBs. Of these, only the end is needed, where the time can be.
            is_large = Path(file.name).stat().st_size > 50_000_000
            lines = sum(part.count(b"\n") for part in iter(lambda: file.read(1 << 20), b"")) if is_large else 0
            file.seek(-1000 if is_large else 0, os.SEEK_END if is_large else os.SEEK_SET)
            text = file.read().decode(errors="replace") if printed is not None else ""
        if printed is not None:
            taken = r"Run Time \(s\): real ([\d.]+).*\n"
            times = re.findall(taken, text + printed)
            text, count = re.subn(taken, "", text)
            if "Error" in printed or not times:
                result["error"] = printed.strip()[:200] or "no time"
            else:
                rows = lines - count if is_large else len(rows := list(csv.reader(io.StringIO(text)))) and rows
                result = {"ms": float(times[0]) * 1000, "rows": rows or [], "error": None}
                if isinstance(rows, list) and len(rows) > MOST_ROWS:
                    result["rows"] = len(rows)
                for _ in range(2 if result["ms"] <= 300 else 1):
                    again = self.ask(f".timer on\n.mode trash\n{sql}\n;\n.mode csv\n.timer off", 2 * SECONDS)
                    result["ms"] = min([result["ms"], *(float(t) * 1000 for t in re.findall(taken, again or ""))])
        if keep:
            kept.parent.mkdir(parents=True, exist_ok=True)
            kept.write_bytes(gzip.compress(json.dumps(result).encode()))
        return result


def number(cell):
    try:
        return float(cell)
    except ValueError:
        return None


def is_same(a, b):
    """Whether two cells are the same, up to the last digits of floats."""
    x, y = number(a), number(b)
    return a == b or x is not None and y is not None and (math.isclose(x, y, rel_tol=1e-6, abs_tol=1e-9) or math.isnan(x) and math.isnan(y))


def in_any_order(rows, sql):
    """`string_agg` without an order may put its texts together in any order, so only their words are compared."""
    if isinstance(rows, int) or "string_agg" not in sql.lower():
        return rows
    is_words = lambda cell: number(cell) is None and not re.match(r"\d{4}-\d\d-\d\d", cell)
    return [[" ".join(sorted(re.findall(r"\w+", cell))) if is_words(cell) else cell for cell in row] for row in rows]


def reversed_tables(name):
    """The same tables with their rows in the opposite order."""
    folder = home / "reversed" / name
    if not folder.exists():
        unfinished = home / "reversed" / f"{name}-unfinished"
        shutil.rmtree(unfinished, ignore_errors=True)
        unfinished.mkdir(parents=True)
        for file in (repo / "local/data" / folders[name]).glob("*.parquet"):
            rows = f"SELECT * EXCLUDE (file_row_number) FROM read_parquet('{file.resolve()}', file_row_number = true) ORDER BY file_row_number DESC"
            subprocess.run([duckdb, "-no-agent", "-batch", "-init", "/dev/null", "-c", f"SET memory_limit = '4GB'; SET temp_directory = '{unfinished}/temp'; COPY ({rows}) TO '{unfinished / file.name}'"], check=True, stdout=subprocess.DEVNULL)
        shutil.rmtree(unfinished / "temp", ignore_errors=True)
        unfinished.rename(folder)
    return folder


def varies(name, sql):
    """Whether DuckDB itself returns something else if the rows of the tables come in the opposite order, or with other threads. For example, `row_number()` numbers equal rows in any order."""
    duckdb, results = DuckDB(name), []
    for threads, tables in ((1, None), (4, None), (8, reversed_tables(name))):
        duckdb.stop()
        duckdb.start(tables)
        assert duckdb.ask(f"SET threads = {threads};", 5) is not None
        results.append(duckdb.run("", sql, False)["rows"])
    duckdb.stop()
    first, *others = [in_any_order(rows, sql) for rows in results if rows is not None] or [None]
    return not all(compare(first, rows) for rows in others)


def compare(ours, theirs):
    if isinstance(theirs, int) or isinstance(ours, int):
        return (ours if isinstance(ours, int) else len(ours)) == (theirs if isinstance(theirs, int) else len(theirs))
    if len(ours) != len(theirs):
        return False
    # Numbers count roughly first, because the last digits of floats can differ. Among rows that are the same like that, all digits count.
    rough = lambda x: round(x, 3 - int(math.log10(abs(x)))) if x and math.isfinite(x) else 0
    key = lambda row: [[(1, "", some(x)) if (x := number(cell)) is not None else (0, cell, 0) for cell in row] for some in (rough, lambda x: x if math.isfinite(x) else 0)]
    return all(len(a) == len(b) and all(map(is_same, a, b)) for a, b in zip(sorted(ours, key=key), sorted(theirs, key=key)))


def reason(error):
    """What an error is about, without the details of the query."""
    error = re.sub(r"`[^`]*`|'[^']*'|\d+", "..", error)
    for part in ("OVER", "STRING_AGG", "ARRAY_AGG", "RECURSIVE"):
        if part in error.upper():
            return part
    return " ".join(error.split()[:7])


def kind(error):
    """Only what kind of error DuckDB had, without anything from the query."""
    found = re.search(r"\b([A-Z][A-Za-z ]*) Error\b", error or "")
    return "too slow" if error == "slow" else found[1].lower() + " error" if found else "something else"


def run(count, seed):
    subprocess.run(["cargo", "bench", "-q", "-p", "cli", "--bench", "sqlstorm", "--no-run"], cwd=repo, check=True)
    queries = all_queries()
    chosen = random.Random(seed).sample(sorted(queries), count)
    print(f"{count} of {len(queries)} queries, seed {seed}\n")
    found = []
    # Not in /dev/shm, because that would count towards the memory of this job.
    with tempfile.TemporaryDirectory(dir=home) as folder:
        for name in folders:
            found += run_set(name, {query.split("/")[1]: queries[query] for query in chosen if query.startswith(name + "/")}, Path(folder, name))
    for query in report(found):
        write_open(query, queries[query])


LIMIT = re.compile(r"\b(LIMIT\s+\d+(\s+OFFSET\s+\d+)?|FETCH\s+(FIRST|NEXT)\s+\d+\s+ROWS?\s+ONLY)\s*$", re.I)


def run_set(name, queries, folder):
    found = run_both(name, queries, folder)
    # With a limit, both can be right if several rows are equal. So these run again without the last one.
    other = [entry for entry in found if entry.get("same") is False]
    whole = {query: LIMIT.sub("", queries[query]) for entry in other if LIMIT.search(queries[query := entry["name"].split("/")[1]])}
    again = {entry["name"]: entry.get("same") for entry in run_both(name, whole, folder / "whole", False)} if whole else {}
    for entry in other:
        # Another one further inside can still make a difference.
        sql = whole.get(entry["name"].split("/")[1], queries[entry["name"].split("/")[1]])
        entry["same"] = again.get(entry["name"]) or (None if re.search(r"\b(LIMIT|FETCH)\b", sql, re.I) or varies(name, sql) else again.get(entry["name"], False))
    return found


def run_both(name, queries, folder, keep=True):
    folder.mkdir()
    for query, sql in queries.items():
        (folder / f"{query}.sql").write_text(sql)
    command = ["cargo", "bench", "-q", "-p", "cli", "--bench", "sqlstorm", "--", repo / "local/data" / folders[name], folder, folder, str(SECONDS), str(MEMORY)]
    printed = subprocess.run(command, input="\n".join(sorted(queries, key=int)), cwd=repo, stdout=subprocess.PIPE, text=True, check=True).stdout
    duckdb, found = DuckDB(name), []
    for line in printed.splitlines():
        query, ms, status, rest = line.split("\t")
        entry = {"name": f"{name}/{query}", "set": name, "ms": float(ms), "status": status, "rest": rest}
        theirs = duckdb.run(query, queries[query], keep)
        entry["duckdb"], entry["why"] = theirs["ms"], theirs["error"]
        if status == "ok" and theirs["error"] is None:
            ours = list(csv.reader(io.StringIO((folder / f"{query}.csv").read_text()))) if int(rest) <= MOST_ROWS else int(rest)
            entry["same"] = compare(*(in_any_order(rows, queries[query]) for rows in (ours, theirs["rows"])))
        found.append(entry)
    duckdb.stop()
    return found


def report(found):
    """Returns the queries that have to be opened."""
    both = lambda part: [entry for entry in part if entry["status"] == "ok" and entry.get("duckdb") is not None]
    print("| | Tried | Run | Compared with DuckDB | On average | Slower | Over 1.5x slower | Over 3x slower | Ours | DuckDB |\n|---|---|---|---|---|---|---|---|---|---|")
    parts = [(name, [e for e in found if e["set"] == name]) for name in folders]
    parts += [("**Open part**", [e for e in found if is_open(e["name"])]), ("**Closed part**", [e for e in found if not is_open(e["name"])]), ("**All**", found)]
    for name, part in parts:
        pairs = both(part)
        # DuckDB only shows whole milliseconds, so everything below that counts as one.
        faster = [max(e["duckdb"], 1) / max(e["ms"], 1) for e in pairs]
        if pairs:
            share = lambda limit: f"{100 * sum(f < limit for f in faster) / len(faster):.0f}%"
            print(f"| {name} | {len(part)} | {sum(e['status'] == 'ok' for e in part)} | {len(pairs)} | {statistics.geometric_mean(faster):.2f}x faster | {share(0.95)} | {share(1 / 1.5)} | {sum(f < 1 / 3 for f in faster)} | {sum(e['ms'] for e in pairs) / 1000:.1f} s | {sum(e['duckdb'] for e in pairs) / 1000:.1f} s |")
    print("\nWhat doesn't run, and how many of these DuckDB has a result for:")
    failed = [e for e in found if e["status"] == "error"]
    for what, times in Counter(reason(e["rest"]) for e in failed).most_common(25):
        same = [e for e in failed if reason(e["rest"]) == what]
        shown = [e["name"] for e in same if is_open(e["name"])]
        print(f"  {times:5} {sum(e.get('duckdb') is not None for e in same):5}  {what}{'   ' + ', '.join(shown) if shown else ''}")
    only = [e for e in found if e["status"] == "ok" and e.get("duckdb") is None]
    slow = [e for e in found if e["status"] == "slow" and e.get("duckdb") is not None]
    print(f"\nOnly we have a result: {len(only)}. In DuckDB: " + (", ".join(f"{what} ({times})" for what, times in Counter(kind(e["why"]) for e in only).most_common()) or "nothing"))
    print(f"Neither finishes within the time: {sum(e['status'] == 'slow' and e.get('duckdb') is None for e in found)}.")
    print(f"Only DuckDB finishes within the time: {len(slow)}. The same result: {sum(e.get('same') is True for e in found)}. Can't tell, because of a limit, or because DuckDB doesn't always return the same either: {sum('same' in e and e['same'] is None for e in found)}")
    wrong = [(e["name"], "another result") for e in found if e.get("same") is False]
    wrong += [(e["name"], "panic") for e in found if e["status"] == "panic"]
    if wrong:
        print("\nHave to be looked at, and are open from now on:")
        for name, what in wrong:
            print(f"  {name}: {what}")
    print("\nThe slowest ones of the open part, compared with DuckDB:")
    for e in sorted((e for e in both(found) if is_open(e["name"])), key=lambda e: e["duckdb"] / e["ms"])[:12]:
        print(f"  {e['name']:14} ours {e['ms']:7.1f} ms, DuckDB {e['duckdb']:6.0f} ms")
    new = {name for name, _ in wrong if not is_open(name)}
    if new:
        opened.write_text("\n".join(sorted(moved | new)) + "\n")
    return new


def show(query):
    if not is_open(query):
        sys.exit(f"{query} is in the closed part")
    print(open_queries()[query])


match sys.argv[1:]:
    case ["fetch"]:
        fetch()
    case ["run", *rest]:
        run(int(rest[0]) if rest else 1000, int(rest[1]) if len(rest) > 1 else 1)
    case ["show", query]:
        show(query)
    case _:
        sys.exit(__doc__)
