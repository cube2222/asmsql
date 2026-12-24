#!/usr/bin/env python3
"""Compares our kernels for regular expressions with RE2, each on one core: compare.py [part of a pattern or of a file's name]

Needs `build_re2.sh` once before, and DuckDB for the strings. Prints ns per string, GB/s, and how many times faster we are.
"""
import subprocess, sys
from pathlib import Path

repo = Path(__file__).resolve().parents[2]
strings, data = repo / "target/re2/data", repo / "local/data"
HITS, TPCH = f"'{data}/hits/hits_0.parquet'", f"'{data}/tpch/lineitem_duckdb.parquet'"
WORDS = "['error', 'user', 'login', 'timeout', 'at', 'from', 'request', 'done', 'retry', 'GET', 'POST', '/index.html', 'cache']"
WORD = f"{WORDS}[1 + (hash(range * 31 + {{}}) % 13)::INT]"
LOG = (
    "strftime(TIMESTAMP '2024-01-01' + INTERVAL (range * 7919 % 31536000) SECOND, '%Y-%m-%d %H:%M:%S') || ' ' || "
    f"{WORD.format(1)} || ' ' || {WORD.format(2)} || CASE WHEN range % 3 = 0 THEN ' user' || range % 977 || '@example' || range % 7 || '.com ' ELSE ' ' END || {WORD.format(3)} || ' ' || range % 100000"
)
FILES = {
    "referers": f"SELECT Referer FROM read_parquet({HITS}, binary_as_string = true) WHERE Referer <> '' LIMIT 200000",
    "titles": f"SELECT Title FROM read_parquet({HITS}, binary_as_string = true) WHERE Title <> '' LIMIT 100000",
    "comments": f"SELECT l_comment FROM {TPCH} LIMIT 200000",
    "logs": f"SELECT {LOG} FROM range(200000)",
    "reviews": f"SELECT reviewText FROM read_ndjson('{data}/reviews/books.json', columns = {{reviewText: 'VARCHAR'}}, maximum_object_size = 100000000) WHERE length(reviewText) > 1000 LIMIT 5000",
}
CASES = [
    ("referers", "replace", r"^https?://(?:www\.)?([^/]+)/.*$", r"\1"),
    ("referers", "matches", r"google|yandex", ""),
    ("referers", "extract", r"[?&]text=([^&]*)", ""),
    ("referers", "matches", r"^https?://[^/]*\.ru/", ""),
    ("referers", "replace_all", r"[0-9]+", "N"),
    ("titles", "matches", r"[0-9]{4}", ""),
    ("titles", "extract", r"^([^ ]+) ", ""),
    ("titles", "replace_all", r"\s+", " "),
    ("comments", "matches", r"special|pending|final", ""),
    ("comments", "matches", r"[a-z]+ [a-z]+", ""),
    ("comments", "matches", r"zebra[0-9]+", ""),
    ("comments", "matches", r"(?i)FURIOUSLY", ""),
    ("comments", "replace_all", r"[aeiou]", "*"),
    ("logs", "matches", r"[0-9]{4}-[0-9]{2}", ""),
    ("logs", "matches", r"error|timeout|retry", ""),
    ("logs", "extract", r"(\w+)@\w+\.com", ""),
    ("logs", "extract", r"^[0-9-]+ ([0-9:]+) ", ""),
    ("logs", "matches", r"login.*timeout", ""),
    ("logs", "matches", r"(\w+ )+GET$", ""),
    ("logs", "replace", r"(.*) (\w+) (\d+)$", r"\2=\3"),
    ("reviews", "matches", r"(great|good|best) (book|read|story)", ""),
    ("reviews", "matches", r"xylophone|zeppelin", ""),
    ("reviews", "matches", r"\b[A-Z]{4,}\b", ""),
    ("reviews", "extract", r"([A-Z]\w+ [A-Z]\w+)", ""),
    ("reviews", "matches", r"(a+)+$", ""),
    ("reviews", "matches", r"character.*plot.*ending", ""),
    ("reviews", "replace_all", r"\s+", " "),
    ("reviews", "matches", r"[^.]*unput[^.]*\.$", ""),
    # A plain word. Queries use the kernel for `LIKE` instead.
    ("comments", "matches", r"furiously", ""),
    ("reviews", "matches", r"character", ""),
    # Hard for something that tries one way after the other.
    ("reviews", "matches", r"[a-q][^u-z]{13}x", ""),
    ("reviews", "matches", r"\w+\s+zebra", ""),
    ("reviews", "matches", r"^(\w+\W+)+zebra", ""),
    ("reviews", "matches", r"^(.*?,){11}P", ""),
    ("reviews", "matches", r"(.*)(.*)(.*)zebra", ""),
    ("reviews", "matches", r"([a-z]+ )+([a-z]+ )+zebra", ""),
    ("reviews", "extract", r"(\w+) (\w+) (\w+)\W*$", ""),
    ("comments", "matches", r"(a|e|i|o|u)+[a-z]*x", ""),
]


def main():
    wanted = sys.argv[1] if len(sys.argv) > 1 else ""
    cases = [case for case in CASES if wanted in case[0] or wanted in case[2]]
    subprocess.run(["cargo", "bench", "-p", "compiler", "--bench", "regex", "--no-run"], cwd=repo, check=True, capture_output=True)
    built = subprocess.run(["cargo", "bench", "-p", "compiler", "--bench", "regex", "--no-run", "--message-format=json"], cwd=repo, check=True, capture_output=True, text=True)
    ours = next(line.split('"executable":"')[1].split('"')[0] for line in built.stdout.splitlines() if '"executable":"' in line)
    strings.mkdir(parents=True, exist_ok=True)
    sizes = {}
    for name in {case[0] for case in cases}:
        file = strings / name
        if not file.exists():
            query = f"COPY (SELECT replace(replace(s, chr(10), ' '), chr(13), ' ') FROM ({FILES[name]}) t(s)) TO '{file}' (FORMAT csv, HEADER false, QUOTE '', ESCAPE '', DELIMITER '\x01');"
            subprocess.run(["duckdb", "-no-agent", "-c", query], check=True)
        content = file.read_bytes()
        sizes[name] = len(content) / content.count(b"\n") - 1
    print(f"{'strings':10}{'bytes':>7}  {'function':12}{'pattern':42}{'RE2':>9}{'ours':>9}{'GB/s':>7}{'ours':>7}{'ratio':>8}")
    for name, function, pattern, replacement in cases:
        arguments = [function, pattern, replacement, str(strings / name)]
        best = {}
        # They take turns.
        for _ in range(2):
            for engine, program in [("re2", str(repo / "target/re2/bench")), ("ours", ours)]:
                output = subprocess.run([program, *arguments], check=True, capture_output=True, text=True).stdout.split()
                time, result, more = float(output[0]), output[1], " ".join(output[2:])
                best[engine] = (min(time, best.get(engine, (time,))[0]), result, more)
        (re2, a, _), (own, b, bitmap) = best["re2"], best["ours"]
        note = bitmap if a == b else f"DIFFERENT RESULTS: {a} and {b}"
        speed = lambda time: f"{sizes[name] / time:7.2f}"
        print(f"{name:10}{sizes[name]:7.0f}  {function:12}{pattern:42}{re2:9.1f}{own:9.1f}{speed(re2)}{speed(own)}{re2 / own:7.1f}x {note}", flush=True)


main()
