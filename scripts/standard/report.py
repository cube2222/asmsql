#!/usr/bin/env python3
"""Writes the tables of a page from the times that `run.py` stored: scripts/standard/report.py docs/benchmarks-large.tsv docs/benchmarks-large.md

They replace everything between two comments in the page, so that the text around them can be written by hand. It also works while the benchmark is still running, and
only takes queries that all engines have tried.
"""

import collections, math, pathlib, re, sys

ENGINES = ["duckdb", "datafusion", "clickhouse", "sqlasm"]
OTHERS = ENGINES[:-1]
NAMES = {"duckdb": "DuckDB", "datafusion": "DataFusion", "clickhouse": "ClickHouse", "sqlasm": "Ours"}
TITLES = {"clickbench": "ClickBench", "tpch": "TPC-H", "tpcds": "TPC-DS", "job": "Join Order Benchmark"}
SAME = 0.05


def average(values):
    return math.exp(sum(map(math.log, values)) / len(values)) if values else math.nan


def ms(result):
    if result is None:
        return ""
    if isinstance(result, str):
        return "timeout" if result.startswith("timeout") else "memory" if re.search("memory|resources exhausted", result, re.I) else "error"
    return f"{result:,.0f}" if result >= 100 or result == int(result) else f"{result:.1f}"


def table(head, rows):
    return "\n".join(f"| {' | '.join(map(str, row))} |" for row in [head, ["---"] * len(head), *rows]) + "\n"


def main():
    source, page = map(pathlib.Path, sys.argv[1:])
    # By benchmark and number of cores, then by query and engine: the best time in ms, or an error.
    found = collections.defaultdict(lambda: collections.defaultdict(dict))
    for line in source.read_text().splitlines():
        if line and not line.startswith("#"):
            benchmark, cores, query, engine, best, _, _, error = line.split("\t")
            found[benchmark.split()[0], int(cores)][query][engine] = float(best) if best else error
    most = max(cores for _, cores in found)
    full = {name: {query: times for query, times in found[name, most].items() if len(times) == len(ENGINES)} for name in TITLES if (name, most) in found}
    ran = lambda times, engines=ENGINES: all(isinstance(times[engine], float) for engine in engines)
    fastest = lambda times: min((times[engine] for engine in OTHERS if isinstance(times[engine], float)), default=None)
    # Nothing to compare with if we failed, or everybody else did.
    speedup = lambda times: fastest(times) / times["sqlasm"] if ran(times, ["sqlasm"]) and fastest(times) else None

    out = ["Added up over all queries. If an engine doesn't finish some of them, it has no total, and there's a second row without these queries:\n"]
    rows = []
    for name, queries in full.items():
        everything = list(queries.values())
        missing = [query for query, times in queries.items() if not ran(times)]
        total = lambda times, engine: f"{sum(time[engine] for time in times) / 1000:.2f} s"
        rows.append([f"{TITLES[name]}, all {len(everything)}", *(total(everything, engine) if all(ran(times, [engine]) for times in everything) else "-" for engine in ENGINES)])
        if missing:
            rest = [times for times in everything if ran(times)]
            rows.append([f"{TITLES[name]}, without {', '.join(query.upper() for query in missing)}", *(total(rest, engine) for engine in ENGINES)])
    out.append(table(["Queries", *(NAMES[engine] for engine in ENGINES)], rows))

    out.append("How many times as fast we are, as a geometric average over each query that both can run, and in how many queries we're faster or slower than the fastest of the others:\n")
    rows = []
    every = [times for queries in full.values() for times in queries.values()]
    for title, queries in [*((TITLES[name], list(queries.values())) for name, queries in full.items()), ("**All**", every)]:
        against = [average([times[engine] / times["sqlasm"] for times in queries if ran(times, [engine, "sqlasm"])]) for engine in OTHERS]
        ratios = [ratio for times in queries if (ratio := speedup(times))]
        faster, slower = sum(ratio > 1 + SAME for ratio in ratios), sum(ratio < 1 - SAME for ratio in ratios)
        rows.append([title, *(f"{ratio:.1f}x" for ratio in against), f"{average(ratios):.1f}x", faster, len(ratios) - faster - slower, slower, sum(isinstance(times["sqlasm"], str) for times in queries)])
    out.append(table(["", *(f"Against {NAMES[engine]}" for engine in OTHERS), "Against the fastest one", "Faster", "Same", "Slower", "We have no result"], rows))

    failed = [(TITLES[name], query, engine, times[engine]) for name, queries in full.items() for query, times in queries.items() for engine in ENGINES if isinstance(times[engine], str)]
    if failed:
        out.append("### Queries without a time\n")
        out.append(table(["Query", "Engine", "Why"], [[f"{title}, {query.upper()}", NAMES[engine], error.replace("|", "\\|")[:160]] for title, query, engine, error in failed]))

    slower = sorted((ratio, TITLES[name], query, times) for name, queries in full.items() for query, times in queries.items() if (ratio := speedup(times)) and ratio < 1 - SAME)
    if slower:
        out.append("### Where we're slower than the fastest one\n")
        out.append(table(["Query", *(NAMES[engine] for engine in ENGINES), "Speedup"], [[f"{title}, {query.upper()}", *(ms(times[engine]) for engine in ENGINES), f"{ratio:.2f}x"] for ratio, title, query, times in slower]))

    fewer = sorted(cores for name, cores in found if name == "clickbench")
    if len(fewer) > 1:
        out.append("### With fewer cores\n\nClickBench on the same machine, with only some of its cores. In brackets is how many times as fast that is as with the number before it, as a geometric average:\n")
        rows = []
        for engine in ENGINES:
            cells, before = [], None
            for cores in fewer:
                times = {query: result[engine] for query, result in found["clickbench", cores].items() if isinstance(result.get(engine), float)}
                total = f"{sum(times.values()) / 1000:.2f} s"
                cells.append(f"{total} ({average([before[query] / times[query] for query in times if query in before]):.2f}x)" if before else total)
                before = times
            rows.append([NAMES[engine], *cells])
        out.append(table(["", *(f"{cores} cores" for cores in fewer)], rows))

    for name, queries in full.items():
        out.append(f"### {TITLES[name]}, all queries\n")
        out.append(table(["", *(NAMES[engine] for engine in ENGINES), "Speedup"], [[query.upper() if query[0] == "q" else query, *(ms(times[engine]) for engine in ENGINES), f"{ratio:.1f}x" if (ratio := speedup(times)) else "-"] for query, times in queries.items()]))

    start, end = "<!-- Everything from here is written by scripts/standard/report.py -->\n", "<!-- Until here -->\n"
    text = page.read_text()
    before, rest = text.split(start)
    page.write_text(before + start + "\n" + "\n".join(out) + "\n" + end + rest.split(end)[1])


main()
