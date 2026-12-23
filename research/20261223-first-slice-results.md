# The first slice: results

The first slice of the compiler takes a SQL query and runs it as generated ARM64 code. What it covers is in [current_status.md](../current_status.md#the-first-slice). Everything here was measured on 2026-12-23 on Kuba's MacBook Air (M4, 10 cores), before the [faster Snappy](20261223-snappy-experiments.md#1-a-faster-loop).

## Against the hand-written prototype

The goal was to be within 10% of the [prototype](20261223-prototype-results.md). Both ran in the same process, taking turns, 25 runs each, 3 times. The query is `SELECT sum(v), count(*) FROM ints WHERE a < 500000` over 20M rows, and files are opened again for every run. Best run in ms, with the medians in parentheses:

| Source | Engine | Prototype |
|---|---|---|
| Memory | 2.3 (2.6-2.7) | 2.2 (2.4) |
| Parquet, plain | 13.6-13.7 (14.1-14.2) | 13.0-13.1 (13.6) |
| Parquet, delta-packed | 5.3-5.4 (6.4-7.3) | 5.4-5.5 (6.2-6.3) |

By the best run, the engine is at most 7% behind, and level on delta-packed data. By the median it's usually 3-13% behind, and was 16% behind once. It does more than the prototype: it parses SQL, compiles, reads asynchronously, and its sums can't overflow.

The script for this wasn't kept.

## Against DuckDB and DataFusion

DuckDB 2.0.1 and DataFusion 56.0.0 with default settings. Best (median) of 9 runs in ms. The timers of the other two only have 1 ms resolution. "Speedup" compares with the better of the two. "Kernels" is how many a new process has to generate, and how long that takes, added up over all threads.

| Query | DuckDB | DataFusion | Ours | Speedup | Kernels |
|---|---|---|---|---|---|
| ints, memory, 2 aggregates | 7.0 (7.0) | 4.0 (4.0) | 2.3 (2.3) | 1.8x | - |
| ints, plain, 2 aggregates | 23.0 (23.0) | 24.0 (25.0) | 12.9 (13.2) | 1.8x | 1 in 195.1µs |
| ints, delta, 2 aggregates | 15.0 (16.0) | 12.0 (12.0) | 5.4 (6.1) | 2.2x | 4 in 249.8µs |
| ints, memory, 5 aggregates | 13.0 (13.0) | 9.0 (9.0) | 3.7 (3.7) | 2.4x | - |
| ints, plain, 5 aggregates | 35.0 (35.0) | 40.0 (41.0) | 17.9 (18.3) | 2.0x | 1 in 74.2µs |
| ints, delta, 5 aggregates | 28.0 (28.0) | 26.0 (27.0) | 9.7 (10.4) | 2.7x | 5 in 210.5µs |
| ints, delta, 1% pass | 15.0 (15.0) | 11.0 (11.0) | 5.3 (5.9) | 2.1x | 4 in 240.1µs |
| random, duckdb_v1 | 23.0 (23.0) | 25.0 (25.0) | 13.2 (13.6) | 1.7x | 1 in 56.1µs |
| sorted, duckdb_v1 | 22.0 (23.0) | 23.0 (23.0) | 13.1 (13.3) | 1.7x | 1 in 57.4µs |
| repeated, duckdb_v1 | 11.0 (11.0) | 9.0 (9.0) | 3.8 (4.5) | 2.3x | 1 in 72.6µs |
| skewed, duckdb_v1 | 18.0 (18.0) | 21.0 (22.0) | 10.5 (11.0) | 1.7x | 1 in 60.5µs |
| wide, duckdb_v1 | 20.0 (21.0) | 19.0 (20.0) | 9.4 (9.6) | 2.0x | 1 in 55.2µs |
| some_nulls, duckdb_v1 | 27.0 (28.0) | 25.0 (26.0) | 13.1 (13.3) | 1.9x | 3 in 244.8µs |
| mostly_nulls, duckdb_v1 | 15.0 (15.0) | 11.0 (12.0) | 5.2 (6.3) | 2.1x | 4 in 198.6µs |
| random, duckdb_v2 | 15.0 (16.0) | 12.0 (13.0) | 5.6 (6.3) | 2.1x | 4 in 177.2µs |
| sorted, duckdb_v2 | 13.0 (13.0) | 10.0 (10.0) | 4.5 (5.1) | 2.2x | 3 in 175.8µs |
| repeated, duckdb_v2 | 13.0 (13.0) | 8.0 (9.0) | 3.3 (3.5) | 2.4x | 2 in 136.3µs |
| skewed, duckdb_v2 | 15.0 (15.0) | 11.0 (12.0) | 4.7 (5.3) | 2.3x | 3 in 130.9µs |
| wide, duckdb_v2 | 19.0 (20.0) | 16.0 (17.0) | 7.0 (8.2) | 2.3x | 3 in 134.0µs |
| some_nulls, duckdb_v2 | 23.0 (24.0) | 15.0 (15.0) | 6.2 (7.2) | 2.4x | 7 in 292.7µs |
| mostly_nulls, duckdb_v2 | 17.0 (17.0) | 11.0 (12.0) | 5.4 (6.9) | 2.0x | 5 in 229.6µs |
| random, pyarrow | 30.0 (31.0) | 27.0 (31.0) | 16.5 (16.8) | 1.6x | 10 in 217.4µs |
| sorted, pyarrow | 30.0 (31.0) | 26.0 (27.0) | 16.6 (16.8) | 1.6x | 10 in 243.6µs |
| repeated, pyarrow | 17.0 (18.0) | 9.0 (10.0) | 3.6 (4.5) | 2.5x | 6 in 192.3µs |
| skewed, pyarrow | 27.0 (28.0) | 18.0 (19.0) | 9.2 (10.3) | 2.0x | 10 in 226.5µs |
| wide, pyarrow | 23.0 (23.0) | 19.0 (19.0) | 7.7 (8.2) | 2.5x | 10 in 209.4µs |
| some_nulls, pyarrow | 38.0 (38.0) | 31.0 (33.0) | 18.1 (18.4) | 1.7x | 12 in 304.9µs |
| mostly_nulls, pyarrow | 24.0 (26.0) | 15.0 (17.0) | 7.1 (8.4) | 2.1x | 15 in 367.9µs |
| tpch lineitem, duckdb | 12.0 (12.0) | 9.0 (10.0) | 6.0 (7.1) | 1.5x | 3 in 125.8µs |
| tpch lineitem, pyarrow | 18.0 (19.0) | 13.0 (14.0) | 8.5 (8.8) | 1.5x | 7 in 186.7µs |
| clickbench, count ads | 3.0 (4.0) | 2.0 (3.0) | 1.8 (2.3) | 1.1x | 5 in 522.5µs |
| clickbench, sums | 6.0 (7.0) | 5.0 (6.0) | 3.7 (5.0) | 1.3x | 9 in 529.9µs |
| clickbench, one counter | 3.0 (4.0) | 3.0 (4.0) | 3.9 (5.2) | 0.8x | 12 in 499.7µs |
| ints, memory, 2 aggregates, again | 7.0 (7.0) | 4.0 (4.0) | 2.6 (3.8) | 1.6x | - |

- **1.5 to 2.7x faster on 30 of 33 queries,** across all kinds of data, encodings and both writers.
- **ClickBench is the exception,** for two reasons. A query that reads no columns at all, `SELECT count(*)`, already takes 1.3 ms on these 10 files with 105 columns each. That's three quarters of the time for counting ads, but only a third for the other two.
- **We're slower on `CounterID = 62`,** and it takes as long as the query without a filter, because we read everything. According to the min/max statistics, only 1 of the 28 row groups can contain that value.
- The first query was 13% slower when repeated at the end (median: 65%), so the machine had probably warmed up.

The synthetic columns are described in the benchmark's source: `random` to `mostly_nulls`, each with 20M rows, summed after a filter that half of the rows pass.

Source: `cargo bench -p cli -- all`. Since then, the benchmark runs each query for longer before measuring it, which mostly makes short queries faster.

## Where the time goes

CPU time added up over all threads, for the filter query with two aggregates. We measured this while files were still copied into buffers, so reading is left out:

| | Plain | Delta-packed |
|---|---|---|
| Decompression | 93 ms | 13 ms |
| Decoding | 2.5 ms | 16 ms |
| Filter and sums | 12 ms | 4 ms |

So for plain files, Snappy still matters far more than the code we generate. The script wasn't kept.

What happens once per query, on the delta-packed file: 0.04 ms for parsing the SQL, 0.2 ms for finding, opening and mapping the file, 0.06 ms for compiling, and 0.1 ms until all threads have started. Parsing the 53 KB footer took 0.4 ms, before we made that faster.

## Compile time

- **A kernel takes about 15-75 µs,** from building the IR to executable memory, and up to about 300 µs if it's the first one in a new process. The filter kernel takes 15 µs once the process is warm: about 2 for the IR, 9 for register allocation, and the rest for encoding and memory.
- **A query needs 1-15 kernels:** one for the pipeline (a second one if there are nulls), and one for each new combination of type, encoding and bit width. Decode kernels are kept for later queries.
- **In a new process, that adds up to 0.05-0.5 ms,** spread over several threads.
- **It grows evenly with the size of a query.** A pipeline with a filter took 21 µs with one sum, 143 with 20, and 418 with 60 (best of 300, after the second slice).

## What we learned

- **Exact sums are free.** The kernel adds up the low and high halves of 64-bit values separately, so nothing can overflow until the final total. It's as fast as the prototype's plain additions (11.4 ns per 100 cached rows), because the masks from a 32-bit filter can be used directly, without widening them first.
- **Mapping cached files beats copying them,** but only inside a real query. See [execution and IO](20261223-execution-and-io.md#mapping-files-or-reading-them).
- **Small things around the query add up.** Reading the footer through a generic tree took 0.4 ms, and unmapping the file 0.6 ms, out of 7 ms in total. The footer is now read in one pass, and files are unmapped in the background.
- **Short runs of dictionary codes are expensive.** We only found out [later](20261223-snappy-experiments.md#results) that Rust took almost half of the CPU time for ClickBench's columns, just to go from run to run.
- **Threads finish up to 0.6 ms apart,** because a morsel is a lot of work for an efficiency core. We first fixed this by making the last morsels small, but a later measurement showed that this costs more than it gains. A morsel is now always [one row group](20261223-snappy-experiments.md#what-didnt-help).
- **Testing found what reading the code didn't.** Real files had 32-bit columns with differences wider than 32 bits, and empty row groups with meaningless offsets.
- **Two bugs gave wrong results without an error, and no test had caught them.** A panic in an IO task dropped rows, which we noticed by accident. And a table of several files took its columns from the first file, so it went wrong if another one had a different column order or type, or was the only one with nulls. Both have tests now. All earlier tests with several files used files that looked the same.
- **A third one was only found after the second slice.** Values got lost in columns that are almost entirely null, if a batch had fewer than 8 of them. Our test data had about 20 per batch. A test with hand-made pages, written for something else, ran into it.

## Open questions

- Why are we further behind the prototype by the median than by the best run?
