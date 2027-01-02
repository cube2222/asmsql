#!/usr/bin/env python3
"""Writes the results of `run.sh` as tables in Markdown: `scripts/clickbench/report.py <folder with logs> [<files>] [<name>=<result.json>...]`

The files are `parquet-partitioned`, which is the default, or `parquet`, `vortex` or `vortex-partitioned`.

The files with a name are results from ClickBench's repository. They're shown in the table of totals, but our comparison is only with what ran on the same machine.

The score is the one of ClickBench: for each query (10 ms + time) / (10 ms + best time), and the geometric mean of these. The cold times have the time of a start added, as there. The best time is the
best one of the engines in the table, so scores are different on ClickBench's page, where there are more of them.
"""
import json, math, pathlib, re, sys

NAMES = {"duckdb": "DuckDB", "datafusion": "DataFusion", "clickhouse": "ClickHouse", "asmsql": "asmsql"}


def entry(engine, files):
    """What ClickBench calls it. DataFusion's entries leave out the Parquet, and so does ours for several files."""
    if engine == "datafusion" or (engine, files) == ("asmsql", "parquet-partitioned"):
        files = files.removeprefix("parquet").removeprefix("-")
    return f"{engine}-{files}".rstrip("-")


def table(head, rows):
    return "\n".join("| " + " | ".join(map(str, row)) + " |" for row in [head, ["---"] * len(head), *rows]) + "\n"


def of_log(text):
    runs = [json.loads(line.rstrip(",")) for line in text.splitlines() if line.startswith("[")]
    return runs, float(re.search(r"Startup time: ([\d.]+)", text)[1])


def of_json(text):
    found = json.loads(text)
    return found["result"], found["startup_time"]


def main():
    folder = pathlib.Path(sys.argv[1])
    files = next((arg for arg in sys.argv[2:] if "=" not in arg), "parquet-partitioned")
    own = {name: of_log((folder / f"{entry(engine, files)}.log").read_text()) for engine, name in NAMES.items()}
    published = {name: of_json(pathlib.Path(file).read_text()) for name, file in (arg.split("=", 1) for arg in sys.argv[2:] if "=" in arg)}
    for name, (runs, _) in {**own, **published}.items():
        assert len(runs) == 43 and all(None not in times for times in runs), f"{name} doesn't have all results"
    cold = lambda runs: [times[0] for times in runs]
    hot = lambda runs: [min(times[1:]) for times in runs]

    def score(of, engine, extra):
        best = [min(of(runs)[query] + extra * start for runs, start in own.values()) for query in range(43)]
        runs, start = engine
        return math.exp(sum(math.log((0.01 + time + extra * start) / (0.01 + least)) for time, least in zip(of(runs), best)) / 43)

    rows = []
    for name, engine in [*own.items(), *published.items()]:
        runs, start = engine
        scores = [f"{score(hot, engine, 0):.2f}", f"{score(cold, engine, 1):.2f}"] if name in own else ["", ""]
        rows.append([name, f"{sum(hot(runs)):.2f} s", scores[0], f"{sum(cold(runs)):.1f} s", scores[1], f"{start:.2f} s"])
    print(table(["", "Hot, all 43", "Score, hot", "Cold, all 43", "Score, cold", "Start"], rows))
    for title, of in [("Hot", hot), ("Cold", cold)]:
        others = [of(own[name][0]) for name in own if name != "asmsql"]
        mine = of(own["asmsql"][0])
        ratios = [min(times) / time for *times, time in zip(*others, mine)]
        print(f"{title}: faster than all others in {sum(ratio > 1.05 for ratio in ratios)} queries, the same in {sum(0.95 <= ratio <= 1.05 for ratio in ratios)}, slower in {sum(ratio < 0.95 for ratio in ratios)}.\n")
    form = lambda time: f"{time * 1000:,.0f}" if time >= 0.01 else f"{time * 1000:.1f}"
    print(table(["Query", *(f"{name}, hot" for name in own), *(f"{name}, cold" for name in own)], [[f"Q{query + 1}", *(form(hot(runs)[query]) for runs, _ in own.values()), *(form(cold(runs)[query]) for runs, _ in own.values())] for query in range(43)]))


if __name__ == "__main__":
    main()
