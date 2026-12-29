#!/usr/bin/env python3
"""Queries as people write them in tutorials, dashboards and forums, asked in all four engines.

    scripts/semantics/typical.py [part of a query, or a file such as cohorts] [--write] [--all]

They're in crates/runtime/tests/queries/typical/, with one file for each area, and `tables.sql` has small made-up tables. The test `typical::` compares our results with those in the files. This
script finds out what the others return, and with `--write`, it stores the results of new queries next to them.

To add queries, write them into one of the files, with a line that only has a `;` between two of them, and run this with `--write`. A result is only stored if PostgreSQL or DuckDB returns the same.
If we differ from both on purpose, a line before the query has to say why: `-- Differs: averages of decimals are floats`. `--all` also shows what's the same everywhere.

PostgreSQL has to run already, see local/tools/postgres/run.sh. The engine is target/debug/sqlasm, or whatever SQLASM says.
"""
import collections, functools, json, pathlib, re, sys
from concurrent.futures import ThreadPoolExecutor
import differences
from differences import COMMANDS, DIALECTS, Answer, ask_ours, in_dialect, in_one_process, in_other_dialect

FOLDER = pathlib.Path(__file__).resolve().parents[2] / "crates/runtime/tests/queries/typical"
SEPARATOR = "\n;\n"
DIFFERS = "-- Differs: "


def same_for_all(text, ty, plain=differences.canonical):
    """The same for the same value, also for intervals and JSON, where nothing says which type it is."""
    if ty is None and re.fullmatch(r"@?[-+\d\s:.]*(?:(?:years?|mons?|months?|days?|hours?|mins?|secs?|minutes?|seconds?|ago)[-+\d\s:.]*)+", text) or re.fullmatch(r"-?\d+:\d\d:\d\d(\.\d+)?", text):
        return differences.interval(text)
    if re.search(r'"\s*:', text):
        # The keys of an object can come in another order, and spaces make no difference.
        try:
            return json.dumps(json.loads(text), sort_keys=True)
        except ValueError:
            pass
    value = plain(text, ty)
    # A timestamp at midnight can also be a date elsewhere.
    if isinstance(value, tuple) and value[1:] == ("00:00:00", "", "+00"):
        return (value[0], "00:00:00", "", "")
    return value


differences.canonical = same_for_all


class Query:
    """What a file has about one: a reason if it differs, the query, and its result."""
    def __init__(self, text):
        lines = text.strip("\n").split("\n")
        first = next((number for number, line in enumerate(lines) if line and not line.startswith("--")), len(lines))
        last = max((number for number, line in enumerate(lines) if line and not line.startswith("--")), default=-1)
        self.before, self.sql, self.result = lines[:first], "\n".join(lines[first : last + 1]), lines[last + 1 :]
        self.reason = next((line[len(DIFFERS) :] for line in self.before if line.startswith(DIFFERS)), None)

    def text(self):
        before = [line for line in self.before if not line.startswith("-- As in ")]
        return "\n".join([*before, *([f"-- As in {self.same}"] if self.same else []), self.sql, *self.result])


def is_sorted(sql):
    """Whether the order of the rows is certain."""
    inner, depth = "", 0
    for char in sql:
        depth += (char == "(") - (char == ")")
        inner += char if depth == 0 else " "
    return bool(re.search(r"\bORDER\s+BY\b", inner, re.I))


def has_same_rows(answer, other, sql):
    rows = [answer.rows, other.rows] if is_sorted(sql) else [sorted(one.rows, key=repr) for one in (answer, other)]
    return rows[0] == rows[1]


def main():
    wanted = [argument for argument in sys.argv[1:] if not argument.startswith("--")]
    writes, shows_all = "--write" in sys.argv, "--all" in sys.argv
    tables = [table.strip() for table in (FOLDER / "tables.sql").read_text().split(SEPARATOR)]
    files = {path: [Query(text) for text in path.read_text().split(SEPARATOR)] for path in sorted(FOLDER.glob("*.sql")) if path.stem != "tables"}
    asked = [(path, query) for path, queries in files.items() for query in queries if all(part == path.stem or part in query.sql for part in wanted)]
    texts = [query.sql for _, query in asked]
    # What a view needs is a part of each process.
    of_postgres = [table.replace("CREATE VIEW", "CREATE TEMPORARY VIEW") for table in tables]
    size = 16
    with ThreadPoolExecutor(8) as pool:
        def of(engine):
            views = of_postgres if engine == "PostgreSQL" else tables
            return in_one_process(COMMANDS[engine], [*views, *(in_dialect(text, engine) for text in texts)])[len(views) :]
        waiting = {engine: pool.submit(of, engine) for engine in COMMANDS}
        own = [pool.submit(functools.partial(ask_ours, before=";\n".join(tables) + ";\n"), texts[start : start + size]) for start in range(0, len(texts), size)]
        answers = {engine: [Answer(engine, out, False) for out in result.result()] for engine, result in waiting.items()}
        ours = [out for part in own for out in part.result()]
    for dialect in DIALECTS:
        left = [number for number, answer in enumerate(answers["DataFusion"]) if answer.kind == "unknown"]
        outs = in_other_dialect(dialect, [*tables, *(in_dialect(texts[number], "DataFusion") for number in left)])[len(tables) :]
        for number, out in zip(left, outs):
            if (answer := Answer("DataFusion", out, False)).kind != "unknown":
                answers["DataFusion"][number] = answer
    counts = collections.Counter()
    for number, (path, query) in enumerate(asked):
        answer = Answer("Ours", ours[number], False)
        others = {engine: some[number] for engine, some in answers.items()}
        works = [engine for engine, other in others.items() if other.kind == "value"]
        same = [engine for engine in works if answer.kind == "value" and has_same_rows(others[engine], answer, query.sql)]
        query.same = " and ".join([", ".join(same[:-1]), same[-1]] if len(same) > 1 else same)
        is_certain = "PostgreSQL" in same or "DuckDB" in same or query.reason
        if answer.kind != "value":
            what = f"FAILS, and works in {', '.join(works)}" if works else "fails everywhere"
        elif not is_certain:
            what = f"DIFFERS from {', '.join(works)}" if works else "only works here"
        else:
            what = f"differs on purpose: {query.reason}" if query.reason else f"the same as in {query.same}"
        counts[what if not query.reason else "differs on purpose"] += 1
        # What's in the files already has to stay the same.
        lines = ["-- " + line.replace("\t", " | ") for line in ours[number].strip("\n").split("\n")]
        if answer.kind == "value" and is_certain:
            if query.result and query.result != lines and is_sorted(query.sql):
                what = f"ANOTHER RESULT than in the file, and {what}"
            query.result = lines
        if shows_all or answer.kind != "value" or not is_certain or what.startswith("ANOTHER"):
            print(f"\n{path.stem}: {what}\n{query.sql}")
            for engine, other in {**others, "Ours": answer}.items():
                print(f"    {engine:11}{' / '.join(other.text.split(chr(10)))[:400]}")
    if writes:
        for path, queries in files.items():
            for query in queries:
                if not hasattr(query, "same"):
                    query.same = next((line[len("-- As in ") :] for line in query.before if line.startswith("-- As in ")), None)
            path.write_text(SEPARATOR.join(query.text() for query in queries) + "\n")
    print("\n" + "\n".join(f"{count:4} {what}" for what, count in counts.most_common()))


if __name__ == "__main__":
    main()
