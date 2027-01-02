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

## EXPLAIN and EXPLAIN ANALYZE

`EXPLAIN` stays a tree, but with lines that show what belongs to what, and without the two sentences around it:

```
sort by sum(l_extendedprice * (1.00 - l_discount)) DESC
└─ group by n_name: count(*), sum(l_extendedprice * (1.00 - l_discount))
   └─ join (order picked at runtime) on l_orderkey = o_orderkey AND o_custkey = c_custkey AND c_nationkey = n_nationkey
      ├─ scan lineitem   6,001,215 rows, 3/16 columns
      ├─ scan orders     1,500,000 rows, 3/9 columns
      │    where o_orderdate >= '1995-01-01'
      ├─ scan customer   150,000 rows, 3/8 columns
      │    where c_mktsegment = 'BUILDING'
      └─ scan nation     25 rows, 2/4 columns
           where n_name IN ('BRAZIL', 'FRANCE', 'GERMANY')
```

`EXPLAIN ANALYZE` prints this tree, then the steps as in `.record`, and then `total 34.1 ms, compile 3.0 ms (46 kernels)`.

## Wording

It should read like the output of `psql`, DuckDB or `git`. Read Kuba's [guide to text that looks like AI](https://gist.github.com/birep/bb865b2799d3f86d55fde62d7911afbb) first. It's about interfaces, but sections 2 and 7 are about text, and its summary is the test for each string: does the person who uses the tool need it? If not, it goes.

- **Labels and numbers, no sentences.** `skipped 3/13 row groups`, not "3 of the 13 row groups were left out, because ...".
- **The usual terms:** scan, build, probe, group, sort, spill.
- **Nothing about how asmsql works inside,** unless somebody asked for exactly that, as with `.record`.
- **No text that repeats the label next to it,** and none that explains how to read something.
- **No "which", "so that", "as in", no asides, no lists of three for the sound of it.**

Some of today's texts:

| Now | New |
|---|---|
| `asmsql 0.1.0, .help shows what there is besides SQL` | `asmsql 0.1.0. Type .help for help.` |
| `.help  shows this` | `.help  Show this help` |
| `.quit  ends the session, and so do exit, quit and Ctrl-D` | `.quit  Exit (also Ctrl-D)` |
| `.read <file>  runs the statements in a file` | `.read FILE  Run SQL from a file` |
| `.record on/off  shows what was decided while each statement ran` | `.record on/off  Show how each query ran` |
| `.timing on/off  shows how much code was generated for each result, and how long that took` | `.timing on/off  Show compile time` |
| `12.3ms in total. Generated 9 kernels in 1.2ms, added up over all threads.` | In a terminal, a part of the line that's there anyway: `3 rows, 49.5 ms, compile 1.2 ms CPU (9 kernels)`. Elsewhere, on stderr: `total 49.5 ms, compile 1.2 ms CPU (9 kernels)` |

`scripts/clickbench/asmsql-partitioned/query` reads that last line. It says CPU because it's the sum over all threads, so it can be longer than the query.

The same goes for `--help`, `EXPLAIN` and all errors. An error says what's wrong and, if there's one, the option or the cast that helps.

## Steps

1. Notes get a structure: the step that they belong to, and what kind they are. Today each one is only a text with a time.
2. The layout, in the terminal and for files.
3. All kinds of notes in the new wording. Tests and scripts that look for the old texts change as well.
4. `.help`, `--help` and `EXPLAIN` in the same style.
