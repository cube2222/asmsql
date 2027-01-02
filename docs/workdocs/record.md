# A record that's easy to read

`--record` and `.record` print how a query ran. Kuba found it hard to read: long paths repeat in each line, it's not clear in which order to read it, and what belongs to what. All of today's information has to stay.

## Layout

One numbered step per scan, in the order in which they ran. Details are indented below their step, and gray in a terminal. Example with the numbers of a join of four tables:

```
   step                                            rows       time      start
   plan                                                     7.2 ms     0.0 ms
1  scan nation → build                                3     3.9 ms     7.2 ms
     1/1 row groups, 2/4 columns, 0.0 MB
     max 1 row per key
2  scan customer → probe nation → build           3,615     4.3 ms    11.0 ms
     2/2 row groups, 3/8 columns, 0.8 MB
     skipped 0/2 row groups by Bloom filter, 0/4 by dictionary
     max 1 row per key
   pick next table                                          6.6 ms    15.3 ms
     orders ~19,995 rows (picked), lineitem ~6,001,215 rows
3  scan orders → probe customer → build          20,289     7.9 ms    21.9 ms
     13/13 row groups, 3/9 columns, 15.3 MB
     max 1 row per key
4  scan lineitem → probe orders → group by nation     3    18.1 ms    29.8 ms
     49/49 row groups, 3/16 columns, 43.3 MB
     6,001,215 probes, 3.3 ns each
     0 rows pre-aggregated (not measured)
5  sort                                               3     0.3 ms    47.9 ms
```

- **Names:** the file without folder and ending. If two are the same, as much of the path as it takes to tell them apart.
- **Statements with several parts,** such as subqueries: a heading for each part, and its steps below. Steps are numbered through, so that other lines can refer to them. No "part 0".
- **Rare lines** (writing to disk, questions to PostgreSQL, a part that runs again, rules of the optimizer) are details of the step that they belong to, or a line of their own between steps, such as `pick next table`.
- It fits into 100 columns. Longer details wrap with their indentation.

## Wording

It should read like the output of `psql`, DuckDB or `perf`, and not like something that an AI wrote:

- Labels and numbers, no sentences. `skipped 3/13 row groups`, not "3 of the 13 row groups were left out, because ...".
- The usual terms of databases: scan, build, probe, group, sort, spill.
- No explanations of how to read it, no "which", no "so that", no remarks.

The same goes for `.help`, `--help`, `EXPLAIN` and errors. They're short texts that somebody reads while working.

## Steps

1. Notes get a structure: the step that they belong to, and what kind they are. Today each one is only a text with a time.
2. The layout, in the terminal and for files.
3. All kinds of notes in the new wording. Tests and scripts that look for the old texts change as well.
4. `.help`, `--help` and `EXPLAIN` in the same style.
