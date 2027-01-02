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

## What each old text has become

The structure is in `crates/runtime/src/record.rs`: a list of entries, each of them a part, a step or something between steps, with its rows, its time and its details. `extension::Detail` has what readers say, `compiler::Decision` what the planner decided, and `runtime::Detail` everything else. Their `Display` is the only place with texts.

| Before | Now |
|---|---|
| `part 0, the result: (a ⋈ b) → group by 1 → sort` | heading `main query`, if there are several parts. Its steps say the rest: `scan a → build`, `scan b → probe a → group by x`, `sort` |
| `part 1, query 0: ...` | heading `big`, as it's called in the statement, or `subquery 0` |
| `part 2, a constant: ...` | heading `scalar subquery`, and its value as a new detail: `value 4495.51` |
| `part 3, filters for what query 1 reads, if there are fewer than 1001 rows` | heading `filter for big, at most 1,000 rows` |
| `all keys of the periods that query 1 reads, if there are fewer than 1001` | heading `keys of ranges for big, at most 1,000 rows` |
| `how long the periods are that query 1 reads` | heading `length of ranges for big` |
| `all rounds of query 2` | heading `recursion of r` |
| `whether anything could need a recursion without an end` | heading `check for endless recursion` |
| `part 0 has 5 rows, after 12.3 ms` | the numbers next to the heading and to its last step |
| `wrote 5 rows` | `→ write` at the end of the last step, with its rows |
| `total` / `group by 2` / `group by 3 sets` | `aggregate` / `group by a, b`, or `group by 7 columns` if the names are too long / `group by 3 grouping sets` |
| `2 window functions`, `limit 3`, `filter` | `2 windows`, `limit 3` (now also with its offset), `filter` |
| `1 constant rows` | `scan values` |
| `a series with 100 rows` | `scan generate_series (100 rows)` |
| `a series for each row of t`, `values of lists in t` | `generate_series(t)`, `unnest(t)` |
| `the rows of t at the places in part 0` | `t at rows of step 1` |
| `the last round` | `last round` |
| `part 0`, as the name of a result | the name of the subquery, or `step 3` |
| `merging changed query 3: (a ⋈ b) → group by 1` | `merging: (a ⋈ b) → group by 1 column`, as a detail of `plan`. If it's about a subquery: `merging in big: ...` |
| `splitting joins changed query 3: ...` | `splitting joins: ...` |
| `query 3 lets the table find its first rows` | `sorting on a server: ...`, as the optimization is called for `--without` |
| `query 3 lets the table make its groups: ...` | `grouping on a server: ...` |
| `query 3 only reads the first rows, at the places that query 4 finds` | `reading columns late: t at rows of subquery 4 → sort` |
| `query 3 only reads the best rows, at the places that query 4 finds` | `grouping for the best rows: t at rows of subquery 4` |
| `query 4 groups some tables of query 3 before they are joined: ...` | `grouping before joins: (subquery 4 ⋈ t) → ...` |
| `query 3 calculates what can fail only for the rows that are left: ...`, and the same after another query | `calculating late: ...` |
| `query 3 has decimals with 128 bits: ...` | `128-bit decimals: ...` |
| `query 3 could need decimals with 128 bits, but that isn't possible yet` | `no 128-bit decimals for big` |
| `query 3 counts different values with a sketch, and finds quantiles in a sample, so that's approximate` | `approximate aggregates: ...` |
| `query 3 has halves of UUIDs as its keys: ...` | `UUIDs as two integers: ...` |
| `part 0 has everything for query 3` | `reuse big` |
| `query 3 only asks whether a recursion that never ends has any rows` | `endless recursion not needed in big: only existence counts` |
| `query 3 has a row without a recursion that never ends, but no values` | `endless recursion not needed in big: always one row` |
| `nothing in query 3 has a match, so it doesn't need a recursion without an end` | `endless recursion not needed in big: no matches` |
| `part 2 needs more rounds than those with 500 rows` | `500 recursive rows not enough, run again with more` |
| `part 2 would make far too many pairs of rows, so it stops` | `stopped: too many join pairs, plan again` |
| `part 2 is faster without its filter` | `stopped: filter too slow, run again without it` |
| `each round has to run on its own` | `rounds can't run together, run one by one` |
| `part 2 has too many groups, so its tables are joined with the others as they are` | `too many groups, join without grouping first` |
| `part 2 has too many rows to filter anything, so its tables are joined with the others` | `too many rows for a filter, join directly` |
| `part 2 has too many rows to filter anything` | `too many rows for a filter` |
| `the tables of query 3 were grouped too often before they are joined, so it runs without that` | `grouped before joins too often, run without it` |
| `part 2 failed: <error>. That could be about a long interval, so the statement starts again with more room for them` | `failed, run again with large intervals: <error>` |
| `part 2 failed: <error>. That may not happen without the groups before the joins, so it runs without them` | `failed, run again without grouping before joins: <error>` |
| `part 2 failed: <error>. That may not matter, so its tables are joined with the others` | `failed, join directly: <error>` |
| `part 2 failed: <error>. That doesn't matter if the rounds before are enough` | `failed, earlier rounds may be enough: <error>` |
| `part 2 failed: <error>. The subquery runs again for fewer rows` | `failed, run again for fewer rows: <error>` |
| `part 2 needs too much memory, so it runs without groups before the joins` | `out of memory, run again without grouping before joins` |
| `part 2 needs too much memory, so it sorts rows by their place in the table` | `out of memory, run again and sort by row number` |
| `reading a.parquet and 3 more files: 4 of 4 row groups, 2 of 9 columns, 0.8 MB` | `4 files, 4/4 row groups, 2/9 columns, 0.8 MB` |
| `reading a.csv and others: 3 of 4 files, 773.0 MB` | `3/4 files, 773.0 MB`, and only `773.0 MB` for a single file |
| `Bloom filters ruled out 2 of 3 row groups, dictionaries ruled out 0 of 1 row group` | `skipped 2/3 row groups by Bloom filter, 0/1 by dictionary` |
| `page indexes ruled out 5 of 9 rows` | `5/9 rows by page index`, in the same line |
| `the keys of 9 rows were read first, and ruled out 5 of them` | `5/9 rows by sort key`, in the same line |
| `3.2 MB weren't read, because it's known which pages have the rows` | `skipped 3.2 MB of pages` |
| `48 of 49 row groups were read, because the others have nothing that comes early enough` | `skipped 1/49 row groups by LIMIT` |
| `parts of row groups went to 6 other threads` | `row groups shared with 6 idle threads` |
| `only 5 of 8 threads read, because each one needs about 6 MB` | `5/8 threads, 6 MB each` |
| `only 4 of 8 files of many/*.parquet are needed, going by their names. The others aren't opened` | `skipped 4/8 files of many/* by name` |
| `read 40 files in 9 parts, while others were still being searched for and opened` | `read 40 files while listing, in 9 batches` |
| ``PostgreSQL is asked for `SELECT ...`, some pages at a time``, or `some keys at a time` | `query (by pages): SELECT ...`, or `by keys` |
| `a page takes 3.1 µs as groups and 2.2 µs as rows, so rows come from now on` | `3.1 µs per page as groups, 2.2 µs as rows, continue with rows` |
| `a is stored, 3 rows with at most 1 for a key` | `scan a → build` with its rows, and `max 1 row per key` |
| `a is stored for all rounds, 3 rows with at most 1 for a key` | the same, below the heading `recursion of r` |
| `a, looked up in b, filtered by c, is stored, ...` | `scan a → filter by c → probe b → build`. It also says if it isn't an inner join: `probe b (left)` |
| `..., sorted for two inequalities`, or `sorted for periods that never overlap` | `max 1 row per key, sorted by range`, or `sorted by range, no overlaps` |
| `a marks rows of b, 52,523 are left` | `scan a → mark b` with its rows |
| `a finds the best matches for rows of b, 10 are left` | `scan a → find matches for b` with its rows |
| `a, looked up in b, comes last` | `scan a → probe b → group by x`, the last of them |
| `..., grouped by the rows of c` | `→ group by c` |
| `..., without any pairs: each row counts for the rows of b from its first match to its last one`, or `from one match on` | `running totals per row of b, first to last match`, or `from first match` |
| `about how many rows are left: a 5,000, b 100` | `pick next table`, with its time and `a ~5,000 rows, b after c ~100 rows (picked)` |
| `500 rows wait for the rest of other tables, which are loaded: b in 3 parts and c in 2 parts` | `500 rows deferred, loaded b in 3 parts, c in 2 parts` |
| `5,919,295 rows were looked up (11.4 ns for each), and 81,920 were grouped first (not measured)` | `5,919,295 probes, 11.4 ns each`, and `81,920 rows pre-aggregated (not measured)` |
| `up to 5,000 rows are possible, so decimals have 128 bits` | `128-bit decimals, up to 5,000 rows` |
| `14 of 16 partitions went to disk, 259 MB so far, and 126 after compressing them, because more than 45 of 60 MB were in use` | `spilled 14/16 partitions, 258.3 MB (125.7 MB compressed), at 45/60 MB memory` |
| the same for `partitions of the next table`, `parts of the rows for window functions`, `parts of the rows that are sorted for groups`, `ranges of sorted rows`, `chunks of this result` | `spilled 3/16 partitions`, `window partitions`, `window ranges`, `partitions of sorted groups`, `sorted ranges`, `chunks of the result` |
| `a partition of 5,000 rows was too large, and got 4 smaller ones`, and the same for a range or a part | `split partition of 5,000 rows into 4` |

New are the time and the rows of each step, `sort` and `window` as steps of their own, `value ...`, `check filter` if a sample decides whether a filter stays, `needs all files open, run again`, and `failed in a filter, run again with filters after joins`. A statement that fails also prints how far it got.

`EXPLAIN ANALYZE` has one tree for the whole statement, as it was planned at the start, and no longer one for each part. What was only known later is in the steps: the values of scalar subqueries, and how many rows each result has.
