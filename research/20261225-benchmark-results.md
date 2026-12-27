# All benchmarks, most recently on 2026-12-26

Everything that the engine can do, against DuckDB 2.0.1, DataFusion 56.0.0, and OctoSQL 0.13.0 for JSON and CSV files. It was measured in the morning on a Graviton5 with 4 cores and 16 GB of memory (`m9g.xlarge`), with nothing else running. The M4 and the Graviton5 with 8 cores weren't measured. The first version of this note was from the evening before, and [little has changed](#did-older-queries-get-slower) since then for queries that ran already.

Times are the best of 9 runs in ms (3 for OctoSQL). "Speedup" always compares with the best of the others, and averages are geometric. DuckDB and DataFusion only print whole milliseconds, so very short queries are less certain.

## In short

**We're faster in 698 of 714 queries,** about the same in 4, and [slower in 12](#where-were-slower). On average, it's 2.6x.

| | Queries | Speedup | On average | Slower |
|---|---|---|---|---|
| Filters and sums on numbers | 38 | 1.4 to 4.1x | 2.5x | - |
| `GROUP BY` | 21 | 1.8 to 5.8x | 3.3x | - |
| Distinct counts | 22 | 1.6 to 4.6x | 2.6x | - |
| Sorting | 33 | 2.2 to 8.8x | 5.0x | - |
| The best rows, and plain rows | 27 | 1.1 to 10.3x | 2.6x | - |
| Expressions | 31 | 1.9 to 8.2x | 3.5x | - |
| Floats | 34 | 2.0 to 5.3x | 2.9x | - |
| Functions | 66 | 1.0 to 14.6x | 2.6x | - |
| Joins, without the benchmarks below | 35 | 1.0 to 32.6x | 2.6x | - |
| Subqueries, likewise | 24 | 0.7 to 21.3x | 2.9x | 1 |
| `UNION`, `INTERSECT`, `EXCEPT` | 13 | 1.3 to 3.4x | 2.2x | - |
| Window functions | 23 | 2.0 to 70.7x | 8.3x | - |
| `ROLLUP`, `CUBE`, `GROUPING SETS` | 20 | 1.9 to 6.3x | 3.5x | - |
| `string_agg` | 12 | 1.3 to 3.3x | 1.7x | - |
| JSON files | 8 | 2.0 to 7.0x | 3.9x | - |
| Values within JSON | 14 | 3.6 to 8.2x | 5.4x | - |
| CSV files | 7 | 2.7 to 8.7x | 5.0x | - |
| zstd | 7 | 1.5 to 2.5x | 1.9x | - |
| ClickBench | 43 | 0.8 to 5.3x | 2.5x | 1 |
| TPC-H | 22 | 1.3 to 2.6x | 1.8x | - |
| TPC-DS | 99 | 0.4 to 3.7x | 1.6x | 9 |
| Join Order Benchmark | 113 | 0.8 to 8.0x | 2.0x | 1 |
| **All** | 714 | 0.4 to 70.7x | 2.6x | 12 |

The last four are standard benchmarks. Added up over all of their queries:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| ClickBench | 5.04 s | 4.98 s | 1.35 s |
| TPC-H | 0.80 s | 1.08 s | 0.44 s |
| TPC-DS | 3.15 s | 6.29 s | 2.06 s |
| Join Order Benchmark | 9.39 s | 96.13 s | 4.74 s |

- **Most of DataFusion's time for the Join Order Benchmark** goes into the ten variants of Q16 and Q17, which take 2.6 to 10 s each. In DuckDB, none of them takes longer than 0.2 s.
- **TPC-DS is where we lead the least.** Its queries have many small tables and many parts, and all of its files together have only 371 MB, so little time goes into reading them. (Claude's guess)
- **Window functions are where we lead the most.** Without the two with frames of about 1,000 rows, which take both others 4 to 6 s, it's 7.0x.
- **The `ROLLUP` over eight keys** is only compared with DuckDB, because DataFusion needs more than 9 GB of memory for it.

Source: `cargo bench -p cli -- all`. It ran in 15 parts, each in a process of its own, because everything together needs too much memory. 57 queries were in two of these parts.

### After the first half of the optimizer

Everything else in this note was measured before the [optimizer](20261225-optimizer-plan.md). Its first three steps were measured in the evening of 2026-12-26, with the same machine and the same times of the others:

| | Before | Now | DuckDB | DataFusion |
|---|---|---|---|---|
| ClickBench | 1.35 s | 1.36 s | 5.04 s | 4.98 s |
| TPC-H | 0.44 s | 0.45 s | 0.80 s | 1.08 s |
| TPC-DS | 2.06 s | 1.82 s | 3.15 s | 6.29 s |
| Join Order Benchmark | 4.74 s | 4.61 s | 9.39 s | 96.13 s |

- **Slower in 8 queries instead of 12:** Q87, Q72, Q38, Q22 and Q95 of TPC-DS, Q2c of the Join Order Benchmark, ClickBench's Q7, and "the latest one before".
- **The largest gains in ms:** Q14 153 to 59, Q95 59 to 29, Q27 49 to 21, Q31 32 to 17, Q4 102 to 80, and Q11 63 to 51.
- **Three short queries take 0.7 to 1.5 ms longer,** such as TPC-H's Q12 with 16.2 instead of 14.7. Nobody has looked for the reason yet.
- **On 861 random queries of SQLStorm,** we're 3.29 times as fast as DuckDB. The version before took part on the same evening as well, and reached 2.95. All queries together take 90 instead of 105 s, and 5 instead of 6% are slower than in DuckDB.

**Totals of SQLStorm from different times can't be compared.** The same old version took 80 s in the morning and 105 in the evening. Queries over 0.3 s only run once there, and with fresh memory, so it matters [how fragmented the memory of the machine is](20261223-graviton-results.md#large-results-and-memory-in-small-pieces). That's Claude's explanation, and it wasn't checked. The averages changed less, from 3.10 to 2.95 times.

### With all of the optimizer's rules

Steps 4 and 5 plan again with what earlier parts have shown, and group rows before a join if that's measured to be faster. For SQLStorm, both versions ran on the night to 2026-12-27, and long queries ran twice in both engines:

| 1,000 random queries | Compared with DuckDB | Slower | Over 1.5x slower | Ours | DuckDB |
|---|---|---|---|---|---|
| Steps 1 to 3 | 3.09x faster | 4% | 2% | 73.8 s | 198.4 s |
| **Steps 1 to 5** | 3.43x faster | 2% | 1% | 62.1 s | 198.6 s |

- **On the data of the Join Order Benchmark,** the average went from 5.27 to 6.92x.
- **On those that nobody has read,** it went from 3.06 to 3.37x, and 2 instead of 4% are slower than in DuckDB.
- **36 queries only finish in our engine** within 5 s and 4 GB, and none only in DuckDB.
- **In our own benchmark,** Q22 of TPC-DS takes 17 instead of 35 ms. All 99 queries together take 1.84 instead of 1.82 s, because many short ones take 0.7 to 1 ms longer. That was measured in turns, and it's probably the time for planning more.

## On queries that we've never seen

**We're about as far ahead there.** These are 1,000 random queries of [SQLStorm](https://github.com/SQL-Storm/SQLStorm), which a language model wrote for the data of TPC-H, TPC-DS and the Join Order Benchmark. We've never read 877 of them, and were careful [not to](20261225-optimizer-plan.md#how-we-dont-overfit). Both engines had up to 5 s and 4 GB of memory for each query:

| Data | Tried | Run | Compared with DuckDB | On average | Slower | Over 1.5x slower | Ours | DuckDB |
|---|---|---|---|---|---|---|---|---|
| TPC-H | 386 | 342 | 337 | 2.9x faster | 4% | 3% | 29.2 s | 98.6 s |
| TPC-DS | 347 | 328 | 324 | 2.2x | 4% | 1% | 9.7 s | 39.8 s |
| Join Order Benchmark | 267 | 222 | 198 | 6.3x | 8% | 6% | 41.4 s | 181.8 s |
| **Those that nobody has read** | 877 | 778 | 747 | 3.1x | 5% | 3% | 73.4 s | 287.1 s |
| **All** | 1,000 | 892 | 859 | 3.1x | 5% | 3% | 80.3 s | 320.1 s |

- **None of the results is wrong,** as far as we can tell. 809 are the same. For 46, nobody can tell, because of a `LIMIT`, or because DuckDB itself returns something else from time to time. The last 4 only differ in which of several equal rows gets a number from `row_number()`.
- **33 only finish in our engine,** and 2 only in DuckDB.
- **108 don't run:** 67 need `WITH RECURSIVE`, 7 `array_agg`, and 10 more than the 4 GB of memory. The others need rare functions.
- **On the evening before, it looked much worse:** 127 of 304 queries ran, and we were slower than DuckDB in 27 of the 108 that were compared. Window functions and `string_agg` were still missing then, and the machine was busy, so the two can't really be compared.
- **The largest gap in the open part** is job/28498, with 1.1 s against 14 ms. It's one of the [examples](20261225-optimizer-plan.md#on-queries-that-weve-never-seen) for the optimizer.

Source: `scripts/sqlstorm.py run 1000`. Up to three runs for each query, and the best one counts.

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
| tpcds, q95 | 25 | 53 | 59 | 0.42x |
| tpcds, q14 | 97 | 185 | 152 | 0.64x |
| subqueries, the latest one before | 12 | - | 17 | 0.71x |
| tpcds, q72 | 41 | 1,192 | 52 | 0.79x |
| tpcds, q87 | 31 | 37 | 38.8 | 0.80x |
| tpcds, q38 | 28 | 36 | 34.3 | 0.82x |
| tpcds, q22 | 29 | 231 | 35.5 | 0.82x |
| job, 2c | 11 | 6 | 7.2 | 0.83x |
| clickbench, q07 | 7 | 1 | 1.2 | 0.83x |
| tpcds, q27 | 45 | 103 | 48.6 | 0.93x |
| tpcds, q83 | 12 | 16 | 12.8 | 0.94x |
| tpcds, q57 | 23 | 100 | 24.5 | 0.94x |

What's known about them:

- **TPC-DS's Q95 makes all pairs of a table with itself,** although the query only asks whether there are any. The pairs alone take us 11 ms, and DuckDB 33. But DuckDB runs the whole query in 25 ms, so it doesn't seem to make all of them.
- **Q14, Q22 and Q57 are new here,** because they need `ROLLUP` or window functions, which only work since 2026-12-26.
- **Q14 calculates a `WITH` three times,** once for each use. With only once, it takes us 80 instead of 154 ms. A part of it is an `INTERSECT` of three joins with many duplicates, and we store all of these rows before comparing them. If each side drops its duplicates first, that part takes 22 instead of 38 ms.
- **Q57 is nearly the same as in DuckDB,** and wasn't looked at.
- **Q22 groups 2.3M rows by four texts of a small table, with `ROLLUP`.** We [group by the row](20261224-joins-plan.md#grouping-by-the-row-of-a-table) of such a table, but not with `ROLLUP` yet. If the query is written so that it groups by item first, it takes us 16.5 instead of 42.7 ms.
- **Q87 and Q38 are `EXCEPT` and `INTERSECT` over three text and date columns.** The first of the three parts of Q87 alone takes 14 ms, and 17 in DuckDB, so the time is lost after that.
- **"The latest one before"** copies all earlier rows of each group, although only the last one is needed.
- **ClickBench's Q7** is `min` and `max` of a column. DataFusion takes them from the footers of the files.
- **All others** are in the next table.

### What became of them

On the evening of 2026-12-25, 14 queries were slower, and an agent worked on them until the next morning. Best of at least 10 runs in ms, on a quiet Graviton5 with 4 cores. Ours include starting a new process, which adds 1 to 2 ms, and DuckDB's don't:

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

No. 608 queries ran on both days, and we're 3% faster than on the evening before on average. DuckDB and DataFusion are the same programs as before, and took 1 and 2% less time, so the two measurements can be compared. Six queries got more than 10% slower:

| Query | Before | Now |
|---|---|---|
| TPC-DS's Q38 | 29.9 | 34.3 |
| TPC-DS's Q24 | 22.4 | 25.2 |
| TPC-DS's Q21 | 3.8 | 4.3 |
| Join Order Benchmark, 23a | 21.0 | 23.3 |
| Join Order Benchmark, 3a | 95.4 | 105.2 |
| ClickBench's Q24 | 44.7 | 49.5 |

Only [Q38](#what-became-of-them) was looked at so far.

## ClickBench

All 43 queries over 10 of its 100 files, which have 10M rows:

| | DuckDB | DataFusion | Ours | Speedup | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|
| Q1 | 3 | 1 | 0.6 | 1.7x | Q23 | 247 | 334 | 92.7 | 2.7x |
| Q2 | 4 | 4 | 1.4 | 2.9x | Q24 | 204 | 866 | 49.5 | 4.1x |
| Q3 | 12 | 10 | 3.3 | 3.0x | Q25 | 29 | 22 | 8.6 | 2.6x |
| Q4 | 13 | 10 | 3.3 | 3.0x | Q26 | 48 | 31 | 14.7 | 2.1x |
| Q5 | 39 | 46 | 17.7 | 2.2x | Q27 | 29 | 22 | 9.1 | 2.4x |
| Q6 | 72 | 62 | 28 | 2.2x | Q28 | 210 | 222 | 83.7 | 2.5x |
| Q7 | 7 | 1 | 1.2 | 0.8x | Q29 | 1,624 | 718 | 135 | 5.3x |
| Q8 | 4 | 4 | 1.7 | 2.4x | Q30 | 15 | 16 | 4.6 | 3.3x |
| Q9 | 55 | 67 | 22.9 | 2.4x | Q31 | 83 | 71 | 23.4 | 3.0x |
| Q10 | 82 | 90 | 30.4 | 2.7x | Q32 | 89 | 69 | 24.6 | 2.8x |
| Q11 | 18 | 19 | 7.5 | 2.4x | Q33 | 213 | 188 | 45.8 | 4.1x |
| Q12 | 21 | 22 | 8.9 | 2.4x | Q34 | 276 | 352 | 118 | 2.3x |
| Q13 | 72 | 55 | 20.6 | 2.7x | Q35 | 288 | 341 | 118 | 2.4x |
| Q14 | 103 | 90 | 32 | 2.8x | Q36 | 46 | 50 | 17 | 2.7x |
| Q15 | 78 | 62 | 22.6 | 2.7x | Q37 | 47 | 52 | 19.5 | 2.4x |
| Q16 | 46 | 50 | 18.5 | 2.5x | Q38 | 41 | 27 | 12.5 | 2.2x |
| Q17 | 121 | 126 | 45.7 | 2.6x | Q39 | 18 | 30 | 11.3 | 1.6x |
| Q18 | 100 | 124 | 33 | 3.0x | Q40 | 95 | 105 | 37.2 | 2.6x |
| Q19 | 213 | 228 | 69.5 | 3.1x | Q41 | 8 | 9 | 4.4 | 1.8x |
| Q20 | 4 | 10 | 3.4 | 1.2x | Q42 | 8 | 9 | 3.7 | 2.2x |
| Q21 | 199 | 183 | 69.6 | 2.6x | Q43 | 12 | 10 | 3.8 | 2.6x |
| Q22 | 143 | 175 | 69.6 | 2.1x |  |  |  |  |  |

DataFusion took 2.2 s for Q24 on the evening before, and 0.9 s in two other runs, so that was probably an outlier.

## TPC-H

All 22 queries at scale factor 1, over Parquet files from DuckDB:

| | DuckDB | DataFusion | Ours | Speedup | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|
| Q1 | 43 | 72 | 20.3 | 2.1x | Q12 | 24 | 26 | 14.7 | 1.6x |
| Q2 | 13 | 19 | 8.7 | 1.5x | Q13 | 70 | 62 | 23.5 | 2.6x |
| Q3 | 35 | 40 | 20.7 | 1.7x | Q14 | 30 | 30 | 14.3 | 2.1x |
| Q4 | 21 | 26 | 16.1 | 1.3x | Q15 | 20 | 42 | 8.9 | 2.2x |
| Q5 | 37 | 50 | 27.3 | 1.4x | Q16 | 14 | 14 | 8.9 | 1.6x |
| Q6 | 18 | 20 | 7.7 | 2.3x | Q17 | 41 | 103 | 22.3 | 1.8x |
| Q7 | 37 | 64 | 23.4 | 1.6x | Q18 | 56 | 103 | 33.1 | 1.7x |
| Q8 | 44 | 56 | 29.6 | 1.5x | Q19 | 36 | 48 | 14.2 | 2.5x |
| Q9 | 76 | 74 | 36.1 | 2.0x | Q20 | 31 | 42 | 16 | 1.9x |
| Q10 | 57 | 64 | 31.5 | 1.8x | Q21 | 66 | 90 | 45.7 | 1.4x |
| Q11 | 9 | 13 | 5.1 | 1.8x | Q22 | 22 | 19 | 9 | 2.1x |
