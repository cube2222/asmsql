# All benchmarks on 2026-12-25

Everything that the engine can do, against DuckDB 2.0.1, DataFusion 56.0.0, and OctoSQL 0.13.0 for JSON and CSV files. It was measured in the evening on a Graviton5 with 4 cores and 16 GB of memory (`m9g.xlarge`), with nothing else running. The M4 and the Graviton5 with 8 cores weren't measured.

Times are the best of 9 runs in ms (3 for OctoSQL). "Speedup" always compares with the best of the others, and averages are geometric. DuckDB and DataFusion only print whole milliseconds, so very short queries are less certain.

## In short

**We're faster in 591 of 608 queries,** about the same in 3, and [slower in 14](#where-were-slower). On average, it's 2.5x.

| | Queries | Speedup | On average | Slower |
|---|---|---|---|---|
| Filters and sums on numbers | 38 | 1.4 to 4.0x | 2.4x | - |
| `GROUP BY` | 21 | 1.9 to 6.2x | 3.3x | - |
| Distinct counts | 22 | 1.7 to 4.9x | 2.5x | - |
| Sorting | 33 | 2.3 to 8.8x | 4.9x | - |
| The best rows, and plain rows | 27 | 1.1 to 10.5x | 2.6x | - |
| Expressions | 31 | 2.1 to 8.2x | 3.5x | - |
| Floats | 34 | 1.9 to 5.2x | 2.9x | - |
| Functions | 36 | 1.4 to 12.0x | 2.9x | - |
| Joins, without the benchmarks below | 35 | 1.0 to 32.6x | 2.6x | - |
| Subqueries, likewise | 24 | 0.7 to 21.6x | 2.8x | 1 |
| `UNION`, `INTERSECT`, `EXCEPT` | 13 | 1.2 to 3.7x | 2.3x | - |
| JSON files | 8 | 1.9 to 8.8x | 3.7x | - |
| Values within JSON | 14 | 3.5 to 8.5x | 5.2x | - |
| CSV files | 7 | 2.6 to 7.9x | 4.5x | - |
| zstd | 7 | 1.5 to 2.4x | 1.9x | - |
| ClickBench | 43 | 0.9 to 5.3x | 2.5x | 1 |
| TPC-H | 22 | 1.3 to 2.9x | 1.8x | - |
| TPC-DS, 78 of its 99 queries | 78 | 0.5 to 3.0x | 1.5x | 11 |
| Join Order Benchmark | 113 | 0.9 to 7.8x | 2.0x | 1 |
| **All** | 608 | 0.5 to 32.6x | 2.5x | 14 |

The last four are standard benchmarks. Added up over all of their queries:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| ClickBench | 5.05 s | 6.26 s | 1.36 s |
| TPC-H | 0.81 s | 1.12 s | 0.46 s |
| TPC-DS, 78 of its 99 queries | 2.30 s | 4.52 s | 1.67 s |
| Join Order Benchmark | 9.37 s | 94.98 s | 4.67 s |

- **Most of DataFusion's time for the Join Order Benchmark** goes into the ten variants of Q16 and Q17, which take 2.6 to 10 s each. In DuckDB, none of them takes longer than 0.2 s.
- **TPC-DS is where we lead the least.** Its queries have many small tables and many parts, and all of its files together have only 371 MB, so little time goes into reading them. (Claude's guess)

Source: `cargo bench -p cli -- all`, in two parts, because the machine ran out of memory after 518 queries: tables in memory took 3.9 GB until the end, and DataFusion up to 7.4 GB for some joins. These tables are made last now.

## On queries that we've never seen

**We're not as far ahead there.** We tried 304 random queries of [SQLStorm](https://github.com/SQL-Storm/SQLStorm), which a language model wrote for the data of TPC-H, TPC-DS and the Join Order Benchmark. 127 run, and we compared 108 with DuckDB: we're slower in 27 of them. The largest gaps are 5x. That was on a busy machine, so it's rough.

The numbers, and what's missing, are in the [plan for an optimizer](20261225-optimizer-plan.md#on-queries-that-weve-never-seen). So the tables above are right, but they're about queries that we looked at while building.

## DuckDB, compiled for the CPU

Kuba suggested this. The official DuckDB is built for [`armv8-a`](https://github.com/duckdb/duckdb/blob/v2.0.1/.github/workflows/Main.yml), so that it runs on every 64-bit ARM CPU, while DataFusion and our engine were always compiled for the local one. So [scripts/duckdb.sh](../scripts/duckdb.sh) builds it from source now, with everything else as in the official build: clang 21, `-O3`, link-time optimization and jemalloc.

**It hardly matters:** over 492 queries, DuckDB gets 2% faster on average. Some differ more, in both directions. These were repeated with both versions taking turns, over Parquet files, in ms:

| | Official | For this CPU | |
|---|---|---|---|
| `sum(x % 7)` | 28 | 18 | 1.56x faster |
| `median(x)` | 134.5 | 104 | 1.29x faster |
| Many groups | 28 | 27 | 1.04x faster |
| TPC-H's Q1 | 33 | 32 | 1.03x faster |
| `LIKE '%special%requests%'` | 115 | 113.5 | 1.01x faster |
| `sum(round(x, 2)), sum(abs(y - x))` | 67 | 85 | 1.27x slower |

- **Both return the same** for all of TPC-DS and 109 queries of the Join Order Benchmark, apart from the last digit of some standard deviations.
- **All numbers in this note** are with the one for this CPU. In older notes, it's the official one.

## Where we're slower

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| tpcds, q95 | 27 | 52 | 60 | 0.45x |
| tpcds, q11 | 61 | 162 | 120 | 0.51x |
| tpcds, q4 | 109 | 277 | 182 | 0.60x |
| tpcds, q54 | 15 | 30 | 23.5 | 0.64x |
| subqueries, the latest one before | 12 | - | 18.3 | 0.66x |
| tpcds, q72 | 39 | 1,117 | 51.9 | 0.75x |
| tpcds, q87 | 31 | 36 | 39.7 | 0.78x |
| tpcds, q83 | 11 | 15 | 12.5 | 0.88x |
| tpcds, q31 | 32 | 62 | 35.8 | 0.89x |
| job, 2c | 10 | 6 | 6.7 | 0.90x |
| clickbench, q07 | 7 | 1 | 1.1 | 0.91x |
| tpcds, q27 | 44 | 99 | 47.7 | 0.92x |
| tpcds, q41 | 6 | 7 | 6.5 | 0.92x |
| tpcds, q38 | 28 | 35 | 29.9 | 0.94x |

What's known about them:

- **TPC-DS's Q95 makes all pairs of a table with itself,** although the query only asks whether there are any. The pairs alone take us 11 ms, and DuckDB 33. But DuckDB runs the whole query in 25 ms, so it doesn't seem to make all of them.
- **Q4, Q11 and Q54 join the rows of a `UNION ALL`,** or of a `WITH` that has one. We [store these rows first](20261225-union-plan.md#as-built).
- **Q87 and Q38 are `EXCEPT` and `INTERSECT` over three text and date columns.** The first of the three parts of Q87 alone takes 14 ms, and 17 in DuckDB, so the time is lost after that.
- **"The latest one before"** copies all earlier rows of each group, although only the last one is needed.
- **ClickBench's Q7** is `min` and `max` of a column. DataFusion takes them from the footers of the files.
- **Q2c of the Join Order Benchmark, and TPC-DS's Q27, Q31, Q41, Q72 and Q83** weren't looked at.

### What became of them

An agent worked on these until 2026-12-26. Best of at least 10 runs in ms, on a quiet Graviton5 with 4 cores. Ours include starting a new process, which adds 1 to 2 ms, and DuckDB's don't:

| Query | Before | Now | DuckDB | What was done, or what's missing |
|---|---|---|---|---|
| Q11 | 127.1 | 66.2 | 60 to 68 | [Groups by the row](20261224-joins-plan.md#grouping-by-the-row-of-a-table) of a table instead of 7 texts |
| Q4 | 188.9 | 104.0 | 110 | The same |
| Q54 | 27.3 | 12.6 | 14 | Joins a `UNION ALL` [without storing it](20261225-union-plan.md#as-built) |
| Q31 | 39.5 | 33.8 | 32 | Filters should reach a `WITH` that's used several times |
| Q95 | 63.0 | 61.5 | 26 | Only existence matters, and the outer rows should filter the subquery |
| Q72 | 53.7 | 52.9 | 40 | A [chain of filters](20261225-optimizer-plan.md#what-follows-from-them) |
| Q87 | 43.5 | 41.8 | 31 | Rows are stored before `EXCEPT` compares them |
| Q38 | 34.8 | 37.3 | 28 | The same for `INTERSECT`. It got a bit slower |
| Q83 | 15.2 | 15.0 | 12 | Unknown. Mostly a single thread works |
| Q27 | 51.7 | 50.9 | 44 | A `WITH` with joins is calculated for each use |
| The latest one before | 19.9 | 18.6 | 13 | It makes 750,000 pairs to keep 93,000, so it needs an as-of join |
| Q41 | 8.4 | 8.4 | 6 | It compiles 142 kernels |
| 2c of the Join Order Benchmark | 8.5 | 8.9 | 11 | Samples take a good part of it |
| ClickBench's Q7 | 1.7 | 1.7 | 7 | Its files [don't say that their bounds are exact](20261223-file-formats.md#smallest-and-largest-values-are-only-bounds) |

Together, they take 514 instead of 683 ms, and 1,302 instead of 1,903 ms of CPU time. DataFusion wasn't measured again.

**Loose ideas,** from the same agent, and not measured:

- **Compare the sides of `INTERSECT` and `EXCEPT` without storing them first.** In Q87 and Q38, we use less CPU time than DuckDB, but take 10 ms longer.
- **Find out what Q83 waits for.** It takes 15 ms with 20 ms of CPU time, and DuckDB 12 with 25.
- **Joins as sides of a `UNION ALL`,** without storing their results.

## Did older queries get slower?

Not that we can tell. We compared 47 queries with the version from 3:00 in the morning, with both versions taking turns. 45 of them take 0.96 to 1.05 times as long as before. The other two were 8 and 10% slower at first, so they were repeated twice: one of them was noise, and `SELECT random, wide ... WHERE a < 100000 ORDER BY wide DESC LIMIT 100` is 3 to 4% slower, which is about as much as this comparison can show.

Source: `scripts/compare/compare.py f61c342dc125`

## ClickBench

All 43 queries over 10 of its 100 files, which have 10M rows:

| | DuckDB | DataFusion | Ours | Speedup | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|
| Q1 | 3 | 1 | 0.9 | 1.1x | Q23 | 255 | 330 | 89.1 | 2.9x |
| Q2 | 4 | 4 | 1.4 | 2.9x | Q24 | 204 | 2,152 | 44.7 | 4.6x |
| Q3 | 12 | 10 | 3.3 | 3.0x | Q25 | 30 | 22 | 8.6 | 2.6x |
| Q4 | 13 | 10 | 3.3 | 3.0x | Q26 | 48 | 33 | 14.6 | 2.3x |
| Q5 | 39 | 46 | 16.8 | 2.3x | Q27 | 29 | 22 | 9.6 | 2.3x |
| Q6 | 72 | 63 | 28.4 | 2.2x | Q28 | 212 | 229 | 86.1 | 2.5x |
| Q7 | 7 | 1 | 1.1 | 0.9x | Q29 | 1,617 | 719 | 135 | 5.3x |
| Q8 | 4 | 4 | 1.7 | 2.4x | Q30 | 15 | 16 | 4.5 | 3.3x |
| Q9 | 56 | 69 | 23.2 | 2.4x | Q31 | 83 | 73 | 24.1 | 3.0x |
| Q10 | 82 | 90 | 30.6 | 2.7x | Q32 | 89 | 68 | 25.1 | 2.7x |
| Q11 | 18 | 19 | 7.6 | 2.4x | Q33 | 214 | 195 | 47.9 | 4.1x |
| Q12 | 21 | 23 | 8.6 | 2.4x | Q34 | 279 | 322 | 123 | 2.3x |
| Q13 | 72 | 56 | 21.9 | 2.6x | Q35 | 291 | 339 | 122 | 2.4x |
| Q14 | 102 | 90 | 32.8 | 2.7x | Q36 | 47 | 50 | 17.2 | 2.7x |
| Q15 | 78 | 62 | 23.3 | 2.7x | Q37 | 49 | 53 | 20.2 | 2.4x |
| Q16 | 45 | 52 | 18.6 | 2.4x | Q38 | 42 | 27 | 12.6 | 2.1x |
| Q17 | 121 | 126 | 46.7 | 2.6x | Q39 | 19 | 31 | 11.8 | 1.6x |
| Q18 | 100 | 123 | 33.9 | 2.9x | Q40 | 97 | 106 | 38.1 | 2.5x |
| Q19 | 211 | 226 | 72.1 | 2.9x | Q41 | 9 | 9 | 4.5 | 2.0x |
| Q20 | 5 | 9 | 3.3 | 1.5x | Q42 | 9 | 9 | 3.9 | 2.3x |
| Q21 | 198 | 187 | 67.1 | 2.8x | Q43 | 12 | 10 | 3.9 | 2.6x |
| Q22 | 142 | 173 | 70.6 | 2.0x |  |  |  |  |  |

DataFusion took 0.9 s for Q24 in an earlier run on the same day, so the 2.2 s are probably an outlier.

## TPC-H

All 22 queries at scale factor 1, over Parquet files from DuckDB:

| | DuckDB | DataFusion | Ours | Speedup | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|
| Q1 | 43 | 74 | 20.2 | 2.1x | Q12 | 24 | 27 | 16.5 | 1.5x |
| Q2 | 13 | 20 | 8.6 | 1.5x | Q13 | 70 | 63 | 21.8 | 2.9x |
| Q3 | 36 | 42 | 20.5 | 1.8x | Q14 | 31 | 33 | 15.7 | 2.0x |
| Q4 | 21 | 27 | 16.7 | 1.3x | Q15 | 21 | 44 | 9.8 | 2.1x |
| Q5 | 38 | 53 | 28.7 | 1.3x | Q16 | 13 | 14 | 9.4 | 1.4x |
| Q6 | 18 | 21 | 7.7 | 2.3x | Q17 | 41 | 105 | 23.1 | 1.8x |
| Q7 | 38 | 67 | 25.9 | 1.5x | Q18 | 56 | 110 | 33.6 | 1.7x |
| Q8 | 45 | 56 | 31.5 | 1.4x | Q19 | 37 | 51 | 15.5 | 2.4x |
| Q9 | 81 | 79 | 40.2 | 2.0x | Q20 | 32 | 44 | 16.9 | 1.9x |
| Q10 | 57 | 64 | 41 | 1.4x | Q21 | 68 | 94 | 46.7 | 1.5x |
| Q11 | 9 | 13 | 5.2 | 1.7x | Q22 | 22 | 20 | 9 | 2.2x |
