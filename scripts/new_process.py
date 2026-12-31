#!/usr/bin/env python3
"""Finds what a new process does before its query runs: `scripts/new_process.py [program]...`

Runs one function at a time over a single row, each time in a new process, and compares that with `SELECT 1`. Generating code for a function takes 0.1 to 0.5 ms. If one takes longer, or all of
them do, something is probably made for every process that few statements need, such as a list of all characters or names. With several programs, it's one column for each of them."""
import os, subprocess, sys, time

root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# What somebody has in `~/.config/asmsql/init.sql` shouldn't change anything here.
os.environ["XDG_CONFIG_HOME"] = "/nothing"
programs = sys.argv[1:] or [f"{root}/target/release/asmsql"]
row = "(VALUES ('Some Text 12', 7, 2.5::DOUBLE, DATE '2024-02-03', TIMESTAMP '2024-02-03 10:20:30', '{\"a\": 1}', [1, 2], 12.34, NULL::VARCHAR)) AS t (s, n, f, d, t, j, l, m, z)"
functions = """lower(s);upper(s);initcap(s);strip_accents(s);length(s);trim(s);substr(s, 2, 3);replace(s, 'T', 'x');concat(s, n);s || n;split_part(s, ' ', 1);strpos(s, 'T');reverse(s);md5(s);sha256(s);hash(s)
s LIKE '%Text%';s ILIKE '%text%';s ILIKE '%ü%';s ~ 'T.x';s ~* 't.x';s ~* 'ü+';regexp_replace(s, '[0-9]+', 'x');regexp_extract(s, '(\\w+)', 1);nvl(z, s);coalesce(z, s);format('{}', n);printf('%d', n)
f::VARCHAR;n::VARCHAR;m::VARCHAR;d::VARCHAR;t::VARCHAR;TRY_CAST(s AS INTERVAL);'2.5'::DOUBLE + f;round(f, 1);sqrt(f);ln(f);exp(f);power(f, 2);sin(f);atan(f);n / 2;m * m;greatest(n, 3);n IN (1, 2, 7);random();gen_random_uuid()
extract(year FROM d);date_trunc('month', t);strftime(d, '%Y-%m');to_char(t, 'YYYY-MM');strptime('2024-02-03', '%Y-%m-%d');d + INTERVAL '1 month';date_diff('day', d, t);t::TIMESTAMPTZ;t AT TIME ZONE 'Europe/Warsaw';age(t);dayname(d);now()
j::JSON -> 'a';j::JSON ->> 'a';to_json(l);l[1];list_sum(l);list_transform(l, lambda x: x + 1);len(l)
count(*);sum(n);avg(f);stddev(f);median(n);string_agg(s, ',');array_agg(n);count(DISTINCT s);min(s);arg_max(s, n);row_number() OVER (ORDER BY n)"""
queries = {"SELECT 1": "SELECT 1", **{function: f"SELECT {function} FROM {row}" for function in functions.replace("\n", ";").split(";")}}


def milliseconds(program, sql):
    start = time.perf_counter()
    subprocess.run([program, sql], check=True, stdout=subprocess.DEVNULL)
    return (time.perf_counter() - start) * 1000


best = {name: [float("inf")] * len(programs) for name in queries}
for _ in range(15):
    for name, sql in queries.items():
        for i, program in enumerate(programs):
            best[name][i] = min(best[name][i], milliseconds(program, sql))
for name, times in sorted(best.items(), key=lambda entry: -max(entry[1])):
    print("  ".join(f"{time:6.2f}" for time in times), f" {name}")
