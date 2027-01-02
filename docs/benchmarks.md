# Benchmarks

How fast we are, compared with DuckDB 2.0.1, DataFusion 56.0.0, and OctoSQL 0.13.0 for JSON and CSV files. This page only has the newest results. They change with each full benchmark, and [development.md](development.md#commands) says how to run one.

**Measured on** 2026-12-27, on a Graviton5 with 4 cores and 16 GB of memory (`m9g.xlarge`), with nothing else running. All programs are compiled for this CPU. Times are the best of 9 runs in ms (3 for OctoSQL). "Speedup" always compares with the best of the others, and averages are geometric. DuckDB and DataFusion only print whole milliseconds, so very short queries are less certain.

The results for TPC-H and TPC-DS are derived from these two benchmarks, and aren't comparable to published TPC-H and TPC-DS results: we only run their queries, and not the complete benchmarks as the TPC specifies them.

## In short

**We're faster in 702 of 714 queries,** about the same in 5, and [slower in 7](#where-were-slower). On average, it's 2.6x.

| | Queries | Speedup | On average | Slower |
|---|---|---|---|---|
| Filters and sums on numbers | 38 | 1.4 to 4.0x | 2.5x | - |
| `GROUP BY` | 21 | 1.8 to 5.7x | 3.3x | - |
| Distinct counts | 22 | 1.7 to 4.7x | 2.6x | - |
| Sorting | 33 | 2.5 to 8.8x | 5.0x | - |
| The best rows, and plain rows | 27 | 1.1 to 11.0x | 2.7x | - |
| Expressions | 31 | 1.9 to 8.2x | 3.5x | - |
| Floats | 34 | 1.9 to 5.3x | 2.9x | - |
| Functions | 66 | 1.0 to 15.2x | 2.6x | - |
| Joins, without the benchmarks below | 35 | 1.0 to 32.5x | 2.6x | - |
| Subqueries, likewise | 24 | 0.7 to 20.0x | 2.8x | 1 |
| `UNION`, `INTERSECT`, `EXCEPT` | 13 | 1.3 to 3.3x | 2.2x | - |
| Window functions | 23 | 2.0 to 70.8x | 8.2x | - |
| `ROLLUP`, `CUBE`, `GROUPING SETS` | 20 | 1.8 to 6.5x | 3.4x | - |
| `string_agg` | 12 | 1.2 to 3.4x | 1.6x | - |
| JSON files | 8 | 2.0 to 6.9x | 3.9x | - |
| Values within JSON | 14 | 3.6 to 8.3x | 5.4x | - |
| CSV files | 7 | 2.7 to 8.7x | 4.9x | - |
| zstd | 7 | 1.5 to 2.5x | 1.9x | - |
| ClickBench | 43 | 0.9 to 5.4x | 2.6x | 1 |
| TPC-H | 22 | 1.3 to 2.6x | 1.8x | - |
| TPC-DS | 99 | 0.8 to 4.4x | 1.7x | 4 |
| Join Order Benchmark | 113 | 0.8 to 8.0x | 2.0x | 1 |
| **All** | 714 | 0.7 to 70.8x | 2.6x | 7 |

The last four are standard benchmarks. Added up over all of their queries:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| ClickBench | 5.04 s | 4.98 s | 1.31 s |
| TPC-H | 0.80 s | 1.08 s | 0.44 s |
| TPC-DS | 3.15 s | 6.29 s | 1.83 s |
| Join Order Benchmark | 9.39 s | 96.13 s | 4.79 s |

- **DataFusion's time for the Join Order Benchmark** mostly comes from the ten variants of Q16 and Q17, which take 2.6 to 10 s each.
- **Window functions** are where we lead the most. Without the two with frames of about 1,000 rows, it's 7.0x.
- **TPC-DS** is where we lead the least. Its queries have many parts over small tables.

## On queries that we've never seen

On 1,000 random queries of [SQLStorm](https://github.com/SQL-Storm/SQLStorm), which a language model wrote, we're **3.4 times as fast as DuckDB** on average, and slower in 2% of them. On those that nobody has read, it's 3.4 times as well. Both engines had up to 5 s and 4 GB of memory for each query, on the night to 2026-12-27.

- **None of the results was wrong,** as far as we can tell. For some, nobody can, for example because of a `LIMIT` without an order.
- **For 36 or 37 queries, only we have a time.** That includes queries that DuckDB rejects. Of the two that we may read, one is a syntax error there, and the other one runs out of memory.
- **Totals from different times can't be compared.** The same version took 80 s in one run and 105 s in another one.

## Where we're slower

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| subqueries, the latest one before | 12 | - | 17.5 | 0.69x |
| tpcds, q72 | 41 | 1,192 | 52.4 | 0.78x |
| tpcds, q87 | 31 | 37 | 39.3 | 0.79x |
| tpcds, q38 | 28 | 36 | 33.8 | 0.83x |
| job, 2c | 11 | 6 | 7.2 | 0.83x |
| tpcds, q95 | 25 | 53 | 29.4 | 0.85x |
| clickbench, q07 | 7 | 1 | 1.1 | 0.91x |

- **"The latest one before"** makes all pairs of a row with earlier ones, although only the last one is needed. It needs an as-of join, which is planned.
- **Q87 and Q38 of TPC-DS** store all rows before `EXCEPT` and `INTERSECT` compare them.
- **Q95** makes all pairs of a table with itself, although only their existence matters.
- **ClickBench's Q7** is `min` and `max` of a column, which DataFusion takes from the footers. We have to read some of the column, because these files [don't say that the bounds are exact](research/20261228-file-formats.md#smallest-and-largest-values-are-only-bounds). Since 2026-12-28, that's only the best row groups, which took 0.8 instead of 1.0 ms.

## On other machines

- **On a MacBook Air with an M4,** we were 2.4x as fast on average on 2026-12-30, over 418 queries: [benchmarks-m4.md](benchmarks-m4.md).
- **ClickBench by its own rules,** also with cold files: [clickbench.md](clickbench.md).
- **With 32 cores and up to 100 times as much data,** and with ClickHouse as well: [benchmarks-large.md](benchmarks-large.md).

For these groups, the M4 was last measured on 2026-12-23 and 24, compared with the better of the other two:

| | MacBook Air, M4 | Graviton5, 8 cores |
|---|---|---|
| Simple filters and sums, 40 queries | 1.4 to 3.7x | 1.0 to 3.5x |
| Expressions, 31 queries | 1.5 to 24.0x | 1.8 to 7.0x |
| The best rows, limits, and plain `SELECT`s, 17 queries | 0.6 to 11.5x | 0.9 to 9.0x |

Files on S3 were [1.1 to 4.1x faster](research/20261228-s3.md#against-duckdb-datafusion-and-downloading-first) than with the best of DuckDB, DataFusion and downloading them first.

## ClickBench

All 43 queries over 10 of its 100 files, which have 10M rows:

| | DuckDB | DataFusion | Ours | Speedup | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|
| Q1 | 3 | 1 | 0.6 | 1.7x | Q23 | 247 | 334 | 84.2 | 2.9x |
| Q2 | 4 | 4 | 1.4 | 2.9x | Q24 | 204 | 866 | 43.3 | 4.7x |
| Q3 | 12 | 10 | 3.2 | 3.1x | Q25 | 29 | 22 | 8.4 | 2.6x |
| Q4 | 13 | 10 | 3 | 3.3x | Q26 | 48 | 32 | 14 | 2.3x |
| Q5 | 39 | 46 | 16.3 | 2.4x | Q27 | 29 | 22 | 9 | 2.4x |
| Q6 | 72 | 62 | 28.8 | 2.2x | Q28 | 210 | 222 | 81.7 | 2.6x |
| Q7 | 7 | 1 | 1.1 | 0.9x | Q29 | 1,624 | 718 | 132 | 5.4x |
| Q8 | 4 | 4 | 1.7 | 2.4x | Q30 | 15 | 16 | 4.4 | 3.4x |
| Q9 | 55 | 67 | 21.8 | 2.5x | Q31 | 83 | 71 | 23.1 | 3.1x |
| Q10 | 82 | 90 | 30.2 | 2.7x | Q32 | 89 | 69 | 22.8 | 3.0x |
| Q11 | 18 | 19 | 7.4 | 2.4x | Q33 | 213 | 188 | 44.5 | 4.2x |
| Q12 | 21 | 22 | 8.4 | 2.5x | Q34 | 276 | 352 | 114 | 2.4x |
| Q13 | 72 | 55 | 20.8 | 2.6x | Q35 | 288 | 341 | 115 | 2.5x |
| Q14 | 103 | 90 | 31.3 | 2.9x | Q36 | 46 | 50 | 16.8 | 2.7x |
| Q15 | 78 | 62 | 22.8 | 2.7x | Q37 | 47 | 52 | 19.6 | 2.4x |
| Q16 | 45 | 48 | 18.5 | 2.4x | Q38 | 41 | 27 | 12.4 | 2.2x |
| Q17 | 121 | 126 | 45.5 | 2.7x | Q39 | 18 | 30 | 11.2 | 1.6x |
| Q18 | 100 | 124 | 33.6 | 3.0x | Q40 | 95 | 105 | 36.7 | 2.6x |
| Q19 | 213 | 228 | 69.3 | 3.1x | Q41 | 8 | 9 | 4.4 | 1.8x |
| Q20 | 4 | 9 | 3 | 1.3x | Q42 | 8 | 9 | 3.7 | 2.2x |
| Q21 | 199 | 183 | 67 | 2.7x | Q43 | 12 | 10 | 3.7 | 2.7x |
| Q22 | 143 | 175 | 67.1 | 2.1x |  | | | | |

## TPC-H

All 22 queries at scale factor 1, over Parquet files from DuckDB:

| | DuckDB | DataFusion | Ours | Speedup | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|
| Q1 | 43 | 72 | 20.1 | 2.1x | Q12 | 24 | 26 | 15.9 | 1.5x |
| Q2 | 13 | 19 | 8.8 | 1.5x | Q13 | 70 | 62 | 23.8 | 2.6x |
| Q3 | 35 | 40 | 21 | 1.7x | Q14 | 30 | 30 | 14.2 | 2.1x |
| Q4 | 21 | 26 | 16.2 | 1.3x | Q15 | 20 | 42 | 9 | 2.2x |
| Q5 | 37 | 50 | 27.9 | 1.3x | Q16 | 14 | 14 | 9.1 | 1.5x |
| Q6 | 18 | 20 | 7.7 | 2.3x | Q17 | 41 | 103 | 22.6 | 1.8x |
| Q7 | 37 | 64 | 24.1 | 1.5x | Q18 | 56 | 103 | 33 | 1.7x |
| Q8 | 44 | 56 | 29.6 | 1.5x | Q19 | 36 | 48 | 14.4 | 2.5x |
| Q9 | 76 | 74 | 37 | 2.0x | Q20 | 31 | 42 | 16.7 | 1.9x |
| Q10 | 57 | 64 | 31.7 | 1.8x | Q21 | 66 | 90 | 45.8 | 1.4x |
| Q11 | 9 | 13 | 5.5 | 1.6x | Q22 | 22 | 19 | 9 | 2.1x |

## How DuckDB is compiled

The official DuckDB is built for [every 64-bit ARM CPU](https://github.com/duckdb/duckdb/blob/v2.0.1/.github/workflows/Main.yml), while DataFusion and our engine are compiled for the local one. So [scripts/duckdb.sh](../scripts/duckdb.sh) builds it for the local CPU as well, with everything else as in the official build. It hardly matters: over 492 queries, that made DuckDB 2% faster on average. Single queries differ more, from 1.56x faster to 1.27x slower.
