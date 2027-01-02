#!/usr/bin/env python3
"""Says where we'd be on ClickBench's page: `scripts/clickbench/rank.py <data.generated.js> <folder with logs> <machine>`

The first file is https://raw.githubusercontent.com/ClickHouse/ClickBench/main/data.generated.js. The formulas are those of their `index.html`, as of 2027-01-02. Only other entries for Parquet files in
several parts on the same type of machine count, and none that are tuned.
"""
import json, math, pathlib, re, sys

from report import of_log


def timings(entry, query):
    times = entry["result"][query]
    start = entry.get("startup_time") or 0
    if not times or times[0] is None or excludes(entry, "cold") or entry.get("query_time_includes_startup") == "yes":
        return times
    return [times[0] + start, *times[1:]]


def excludes(entry, metric):
    tags = entry.get("tags") or []
    if metric == "cold":
        return "in-memory" in tags or "no-cold" in tags
    if metric == "load":
        return not (entry.get("load_time") or 0) >= 5 or "stateless" in tags or "in-memory" in tags
    if metric == "size":
        return not (entry.get("data_size") or 0) >= 1e9
    return metric == "combined" and "in-memory" in tags


def pick(times, metric):
    if not times:
        return None
    return times[0] if metric == "cold" else None if None in times[1:] else min(times[1:])


def relative(entries, entry, metric):
    missing = 2 * max(300, *(time for query in range(43) if (time := pick(timings(entry, query), metric)) is not None))
    logs = []
    for query in range(43):
        # The best of each run on its own, as there.
        runs = [0] if metric == "cold" else [1, 2]
        known = [times[run] for other in entries if not excludes(other, metric) and (times := timings(other, query)) for run in runs if times[run] is not None]
        if known:
            time = pick(timings(entry, query), metric)
            logs.append(math.log((0.01 + (missing if time is None else time)) / (0.01 + min(known))))
    return math.exp(sum(logs) / len(logs))


def combined(entries, entry):
    cold, load, size = (not excludes(entry, metric) for metric in ["cold", "load", "size"])
    least = lambda metric, field: min(other[field] for other in entries if not excludes(other, metric))
    total = (0.6 if cold else 0.8) * math.log(relative(entries, entry, "hot")) + (0.2 * math.log(relative(entries, entry, "cold")) if cold else 0)
    total += 0.1 * math.log(entry["load_time"] / least("load", "load_time")) if load else 0
    total += 0.1 * math.log(entry["data_size"] / least("size", "data_size")) if size else 0
    return math.exp(total / (1 - (0 if load else 0.1) - (0 if size else 0.1)))


def main():
    text = pathlib.Path(sys.argv[1]).read_text()
    data = json.loads(re.sub(r",(\s*[\]}])", r"\1", text[text.index("["):text.rindex("]") + 1]))
    log = (pathlib.Path(sys.argv[2]) / "asmsql-partitioned.log").read_text()
    runs, start = of_log(log)
    ours = {"system": "asmsql", "result": runs, "startup_time": start, "data_size": int(re.search(r"Data size: (\d+)", log)[1]), "load_time": 0, "tags": ["stateless"], "date": "", "category": "enthusiast"}
    others = [entry for entry in data if entry["machine"] == sys.argv[3] and "(Parquet, partitioned" in entry["system"] + entry["system"].replace("(SQL, Parquet", "(Parquet") and entry["tuned"] == "no" and entry["hardware"] == "cpu"]
    for title, hidden in [("Us and what the page shows at first, without the categories \"enthusiast\" and \"joke\". We'd be an \"enthusiast\" as well", {"enthusiast", "joke"}), ("With all categories", set())]:
        entries = [entry for entry in others if entry.get("category") not in hidden] + [ours]
        scores = {metric: {id(entry): combined(entries, entry) if metric == "combined" else relative(entries, entry, metric) for entry in entries if not excludes(entry, metric)} for metric in ["combined", "hot", "cold"]}
        place = lambda metric, entry: sorted(scores[metric].values()).index(scores[metric][id(entry)]) + 1
        print(f"{title}, {len(entries)} entries. We're {', '.join(f'{place(metric, ours)}. in {metric} of {len(scores[metric])}' for metric in scores)}.\n")
        print("| | Entry | Combined | Hot | Cold | From |\n| --- | --- | --- | --- | --- | --- |")
        shown = lambda metric, entry: f"{scores[metric][id(entry)]:.2f} ({place(metric, entry)}.)" if id(entry) in scores[metric] else "-"
        for entry in sorted((entry for entry in entries if id(entry) in scores["combined"]), key=lambda entry: scores["combined"][id(entry)]):
            name = f"**{entry['system']}**" if entry is ours else entry["system"]
            print(f"| {place('combined', entry)} | {name} | {' | '.join(shown(metric, entry) for metric in scores)} | {entry['date']} |")
        print()


if __name__ == "__main__":
    main()
