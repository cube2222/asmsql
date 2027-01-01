#!/usr/bin/env python3
"""Runs every query that we have with joined tables, stored results, groups and sorted rows on disk, and compares the results with those from memory: `scripts/on_disk.py [set]...`

That's for after larger changes to what goes to disk. The sets are `job`, `tpcds`, `tpch`, `by_hand` and the open tenth of SQLStorm, which is `storm-job`, `storm-tpcds` and `storm-tpch`.
Without any, it's all of them, but only an eighth of SQLStorm. `ALL=1` is for all of that as well.

Each query runs three times: once with everything on disk that can be, and twice with only about half of the joined tables and stored results. Don't leave out the other two to save time: on 2026-12-31, left
joins returned wrong values if a table on disk had found rows of another one in memory. That can't be tested with everything on disk. Which of them are on disk depends on
`ON_DISK=<number>`. If a query returns other rows, the test finds out whether that's from a `LIMIT` at the end, from the order of texts in `string_agg`, or also happens in memory. All others have
to be looked at, and are in `SEEN` after that. Everything goes through `scripts/heavy.sh`, in jobs of up to 5 minutes.
"""
import json, os, re, shutil, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

repo = Path(__file__).resolve().parents[1]
heavy, seed = repo / "scripts/heavy.sh", int(os.environ.get("ON_DISK", 1))
# In how many parts each set runs.
PARTS = {"job": 4, "tpcds": 4, "tpch": 1, "by_hand": 3, "storm-job": 32, "storm-tpcds": 32, "storm-tpch": 32}

# Queries that leave open which rows they return, in a way that the test doesn't find out itself. Only add one after looking at it: what differs has to be from there.
SEEN = {
    "storm-tpcds/27587": "`row_number()` over customers with the same estimate",
    "storm-tpcds/27062": "a subquery with `LIMIT 1` and no order",
    "storm-job/5561": "`string_agg(DISTINCT x)` without an order",
    "storm-job/1991": "`row_number()` by the place of an actor, which several have",
    "storm-job/3806": "`row_number()` by what's the same in each partition",
    "storm-job/20095": "`row_number()` by year, where an actor has several movies",
    "storm-job/3269": "`row_number()` by a count that several movies have, and `LIMIT 1` without an order",
    "storm-job/33888": "`row_number()` by a count that several movies have",
    "storm-job/29986": "groups by what `string_agg(DISTINCT x)` returns without an order",
    "storm-job/25386": "`row_number()` by a count that several movies have",
    "storm-job/272": "`string_agg(DISTINCT x)` without an order",
    "storm-job/31704": "`row_number()` by year, where an actor has several movies",
    "storm-job/1311": "`row_number()` by title, which several movies have",
    "storm-job/6996": "`row_number()` by title, which several movies have",
    "storm-job/23972": "`row_number()` by year, where an actor has several movies",
    "storm-job/25991": "`row_number()` by year, where a keyword has several movies",
    "storm-job/23270": "a subquery with `LIMIT 1` and no order",
    "storm-job/29246": "a subquery with `LIMIT 1` and no order",
    "storm-job/27990": "`string_agg(DISTINCT x)` without an order",
    "storm-tpch/21070": "a subquery with `LIMIT 1` and no order",
    "storm-tpch/22278": "a subquery with `LIMIT 1` and no order, which decides between no rows and far too many",
    "storm-tpch/27276": "`string_agg(DISTINCT x)` of many groups, whose texts have to fit into memory",
    "storm-tpch/30125": "`row_number()` by date, where a customer has two orders on the same day",
    "storm-tpch/1014": "`row_number()` by a price, where a supplier has two parts with the same",
    "storm-tpch/6582": "`row_number()` by something that's the same for all rows of an order",
    "storm-tpch/9340": "a subquery with `LIMIT 1` and no order",
    "storm-tpch/22754": "`row_number()` by a price that's the same for all rows of a part",
    "storm-tpch/26591": "`string_agg(DISTINCT x)` of many groups, whose texts have to fit into memory",
    "storm-tpch/22836": "a `LIMIT` over far too many rows to compare all of them, where thousands count as the same",
    "storm-tpch/2903": "a subquery with `LIMIT 1` and no order",
    "storm-tpch/29782": "a subquery with `LIMIT 1` and no order",
    "storm-tpch/6700": "a subquery with `LIMIT 1` and no order",
    "storm-tpch/33504": "a subquery with `LIMIT 1` and no order",
    "storm-tpch/5436": "a subquery with `LIMIT 1` and no order",
    "storm-tpch/21255": "a subquery with `ORDER BY` a date and `LIMIT 1`, where several orders have the same date",
    "storm-tpch/4496": "a subquery with `LIMIT 1` and no order",
    "storm-tpch/6980": "`LIMIT 10` within a `WITH`, where several parts have the same price",
    "storm-tpch/4363": "a subquery with `LIMIT 1` and no order",
}

sets = sys.argv[1:] or list(PARTS)
if unknown := set(sets) - set(PARTS):
    sys.exit(f"there's no {', '.join(unknown)}. {__doc__}")
build = subprocess.run([heavy, "cargo", "test", "--workspace", "--test", "queries", "--no-run", "--message-format=json"], cwd=repo, stdout=subprocess.PIPE, text=True)
if build.returncode:
    sys.exit("it doesn't compile")
messages = [json.loads(line) for line in build.stdout.splitlines() if line.startswith("{")]
# Other crates have tests with this name, too.
built = next(message["executable"] for message in messages if message.get("executable") and message["target"]["src_path"].endswith("runtime/tests/queries/main.rs"))


def run(job):
    """The result of a part, and what went wrong."""
    name, part = job
    if name == "by_hand":
        # Its own test compares it with DuckDB.
        test, settings = ["by_hand::by_hand_on_disk"], {} if part == 1 else {"ON_DISK": str(seed + part)}
    else:
        test, settings = ["every_query_on_disk", "--ignored"], {"QUERIES": name, "PART": f"{part}/{PARTS[name]}", "ON_DISK": str(seed), "SEEN": ",".join(SEEN)}
    for _ in range(3):
        done = subprocess.run([heavy, "timeout", "300", program, *test, "--nocapture"], cwd=repo / "crates/runtime", env={**os.environ, **settings}, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
        # Two results of 2 GB can be there for each query. If that was too much, one query runs at a time.
        if done.returncode == 143:
            settings["AT_ONCE"] = "1"
        # It was stopped because others needed the memory.
        elif done.returncode != 75:
            break
    lines = done.stdout.splitlines()
    result = next((line[7:] for line in lines if line.startswith("RESULT ")), None) or f"{name} {part}: " + next((line for line in lines if line.startswith("test result")), "no result")
    file = folder / f"{name}-{part}.txt"
    file.write_text(done.stdout)
    print(result + ("" if done.returncode == 0 else f"\n    FAILED with {done.returncode}, see {file}"), flush=True)
    return done.returncode == 0


folder = Path(tempfile.mkdtemp(prefix="on-disk-"))
# So that the next build doesn't replace it.
program = shutil.copy(built, folder / "queries")
jobs = [(name, part) for name in sets for part in range(1, PARTS[name] + 1) if not name.startswith("storm") or sys.argv[1:] or "ALL" in os.environ or part % 8 == 1]
# With `JOBS=2`, others get their turn more often.
with ThreadPoolExecutor(int(os.environ.get("JOBS", 4))) as pool:
    good = list(pool.map(run, jobs))
os.remove(program)
print(f"{sum(good)} of {len(jobs)} parts are fine")
sys.exit(not all(good))
