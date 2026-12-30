# Benchmarks on the M4

How fast we are on a MacBook Air, compared with DuckDB and DataFusion. The ones on Graviton5 are in [benchmarks.md](benchmarks.md), and those with much more data in [benchmarks-large.md](benchmarks-large.md). Don't compare times between these pages, because the machines are different.

| | |
|---|---|
| **Measured on** | 2026-12-30, all engines in the same run |
| **Our version** | [`41163dcf`](https://github.com/cube2222/asmsql/commit/41163dcf). That's the same version as in the [large benchmark](benchmarks-large.md) |
| **DuckDB** | 2.0.1 (`8d78114e90`), compiled for the M4 with `scripts/duckdb.sh` |
| **DataFusion** | 56.0.0, compiled for the M4 with `target-cpu=native` |
| **Compilers** | Rust 1.101.0 for DataFusion and ours, Apple clang 21.0.0 for DuckDB |
| **Machine** | MacBook Air (`Mac16,12`), M4 with 4 fast and 6 efficient cores, 16 GB of memory, macOS 27.0.1, on AC power |

Times are the best of 9 runs in ms, or of 3 if a query takes longer than a second in DuckDB or DataFusion. "Speedup" always compares with the faster of the other two, and averages are geometric. DuckDB and DataFusion only print whole milliseconds, so very short queries are less certain.

The results for TPC-H and TPC-DS are derived from these two benchmarks, and aren't comparable to published TPC-H and TPC-DS results: we only run their queries, and not the complete benchmarks as the TPC specifies them.

## In short

**We're faster in 402 of 418 queries,** about the same in 5, and [slower in 11](#where-were-slower). On average, it's 2.4x.

| | Queries | Speedup | On average | Slower |
|---|---|---|---|---|
| ClickBench | 43 | 0.8 to 15.8x | 2.0x | 2 |
| TPC-H | 22 | 1.2 to 2.3x | 1.6x | - |
| TPC-DS | 99 | 0.6 to 3.2x | 1.5x | 7 |
| Join Order Benchmark | 113 | 1.1 to 6.4x | 2.0x | - |
| `GROUP BY` | 21 | 2.0 to 5.4x | 3.2x | - |
| Sorting | 33 | 2.3 to 12.0x | 6.0x | - |
| Joins, without the benchmarks above | 35 | 0.6 to 64.8x | 2.6x | 2 |
| Window functions | 23 | 2.8 to 54.6x | 7.2x | - |
| JSON files | 8 | 2.9 to 4.0x | 3.5x | - |
| Values within JSON | 14 | 3.6 to 8.3x | 5.6x | - |
| CSV files | 7 | 3.4 to 5.0x | 4.3x | - |
| **All** | 418 | 0.6 to 64.8x | 2.4x | 11 |

The first four are standard benchmarks. Added up over all of their queries, and with the average speedup against each of the others:

| | DuckDB | DataFusion | Ours | Against DuckDB | Against DataFusion |
|---|---|---|---|---|---|
| ClickBench | 2.87 s | 2.77 s | 0.89 s | 2.3x | 2.2x |
| TPC-H | 0.45 s | 0.67 s | 0.27 s | 1.7x | 2.4x |
| TPC-DS | 1.81 s | 3.53 s | 1.23 s | 1.5x | 2.2x |
| Join Order Benchmark | 5.33 s | 56.12 s | 2.64 s | 2.1x | 5.8x |

- **DataFusion's time for the Join Order Benchmark** mostly comes from the variants of Q16 and Q17, which take several seconds each.
- **Window functions** are 6.1x without the two with frames of about 1,000 rows.
- **Compared with 2026-12-28,** when `7009a9d0` was measured, hardly anything changed: on average, our queries take 2.6% longer, and those of the other two 1%. Q18 of ClickBench now takes 3.8 instead of 22 ms, because it stops as soon as it has enough groups.
- **Two sorting queries over data that's already in order got slower:** `sorted` takes 22.5 instead of 13.3 ms, and `reversed` 29.6 instead of 16.2. If they run again, some runs are as fast as before, but most aren't. On 2026-12-28, all were fast. We don't know why yet, and haven't compared both versions in turns.
- **DataFusion can't read values within JSON,** so those are only compared with DuckDB.

## What was measured

- **ClickBench:** all 43 queries, over 10 of its 100 files, which have 10M of the 100M rows.
- **TPC-H and TPC-DS:** all 22 and 99 queries, at scale factor 1. That's the smallest size of TPC-H, and these aren't official TPC results.
- **Join Order Benchmark:** all 113 queries, over the whole IMDb dataset.
- **The other groups** are our own queries, mostly over 5M to 20M synthetic rows.
- **Not measured this time:** filters, expressions, floats, functions, distinct counts, the best rows, subqueries, sets, `ROLLUP`, `string_agg`, lists, recursion and zstd.

All files are in the page cache, so this doesn't measure the disk. Results of queries aren't printed.

**Heat:** the MacBook has no fan. Before each measurement, the benchmark waits until macOS doesn't slow down the CPU anymore. In 21 queries, it got too hot meanwhile, so all three engines were measured again, and the second times count. In 6 of them, it was too hot again at the end of one measurement: job, 16a (DataFusion), job, 16c (DataFusion), job, 17b (DataFusion), job, 17d (DataFusion), job, 17f (DataFusion), sort, large rows (DataFusion). These times may be a bit too long.

## Where we're slower

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| joins, either of two | 14 | 5 | 8.5 | 0.59x |
| tpcds, q87 | 17 | 23 | 27.9 | 0.61x |
| tpcds, q38 | 16 | 21 | 23.6 | 0.68x |
| clickbench, q07 | 4 | 1 | 1.3 | 0.77x |
| joins, two large tables | 89 | 115 | 110.7 | 0.80x |
| tpcds, q24 | 15 | 50 | 17.8 | 0.84x |
| tpcds, q83 | 8 | 11 | 9.2 | 0.87x |
| tpcds, q57 | 16 | 44 | 18.2 | 0.88x |
| tpcds, q5 | 17 | 21 | 18.8 | 0.90x |
| tpcds, q58 | 13 | 25 | 14.3 | 0.91x |
| clickbench, q41 | 6 | 7 | 6.4 | 0.94x |

## ClickBench

| | DuckDB | DataFusion | Ours | Speedup | | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|---|
| Q1 | 1 | 1 | 0.7 | 1.4x | | Q23 | 142 | 156 | 48.7 | 2.9x |
| Q2 | 2 | 2 | 1.4 | 1.4x | | Q24 | 163 | 490 | 48.7 | 3.3x |
| Q3 | 6 | 5 | 2.2 | 2.3x | | Q25 | 22 | 18 | 11.6 | 1.6x |
| Q4 | 7 | 5 | 2.3 | 2.2x | | Q26 | 26 | 18 | 13.6 | 1.3x |
| Q5 | 20 | 22 | 11.8 | 1.7x | | Q27 | 21 | 18 | 12.4 | 1.5x |
| Q6 | 40 | 36 | 17.2 | 2.1x | | Q28 | 108 | 109 | 41.7 | 2.6x |
| Q7 | 4 | 1 | 1.3 | 0.8x | | Q29 | 829 | 388 | 78.6 | 4.9x |
| Q8 | 3 | 2 | 1.6 | 1.2x | | Q30 | 8 | 9 | 6.4 | 1.2x |
| Q9 | 28 | 32 | 14.9 | 1.9x | | Q31 | 47 | 36 | 20.4 | 1.8x |
| Q10 | 43 | 46 | 21.7 | 2.0x | | Q32 | 51 | 41 | 21 | 2.0x |
| Q11 | 10 | 10 | 5.5 | 1.8x | | Q33 | 140 | 119 | 39.5 | 3.0x |
| Q12 | 12 | 11 | 6.5 | 1.7x | | Q34 | 164 | 186 | 77 | 2.1x |
| Q13 | 40 | 37 | 14.6 | 2.5x | | Q35 | 168 | 185 | 78.8 | 2.1x |
| Q14 | 62 | 57 | 23.2 | 2.5x | | Q36 | 25 | 28 | 17 | 1.5x |
| Q15 | 45 | 38 | 15.2 | 2.5x | | Q37 | 36 | 42 | 13.3 | 2.7x |
| Q16 | 25 | 27 | 13.4 | 1.9x | | Q38 | 34 | 22 | 9.1 | 2.4x |
| Q17 | 72 | 62 | 31 | 2.0x | | Q39 | 15 | 27 | 8.3 | 1.8x |
| Q18 | 60 | 61 | 3.8 | 15.8x | | Q40 | 75 | 83 | 19.7 | 3.8x |
| Q19 | 115 | 125 | 46.8 | 2.5x | | Q41 | 6 | 7 | 6.4 | 0.9x |
| Q20 | 3 | 5 | 1.9 | 1.6x | | Q42 | 6 | 7 | 5.2 | 1.2x |
| Q21 | 106 | 93 | 31.5 | 3.0x | | Q43 | 7 | 6 | 4.9 | 1.2x |
| Q22 | 76 | 95 | 34.2 | 2.2x | |  | | | |  |

## TPC-H

| | DuckDB | DataFusion | Ours | Speedup | | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|---|
| Q1 | 22 | 46 | 11 | 2.0x | | Q12 | 12 | 16 | 9.7 | 1.2x |
| Q2 | 8 | 12 | 5.9 | 1.4x | | Q13 | 44 | 31 | 14.9 | 2.1x |
| Q3 | 19 | 23 | 11.9 | 1.6x | | Q14 | 18 | 17 | 8.8 | 1.9x |
| Q4 | 11 | 14 | 9.3 | 1.2x | | Q15 | 12 | 25 | 6.1 | 2.0x |
| Q5 | 20 | 29 | 16.4 | 1.2x | | Q16 | 10 | 10 | 6.8 | 1.5x |
| Q6 | 10 | 11 | 4.3 | 2.3x | | Q17 | 21 | 74 | 12.3 | 1.7x |
| Q7 | 20 | 42 | 14.7 | 1.4x | | Q18 | 28 | 69 | 20.3 | 1.4x |
| Q8 | 24 | 30 | 17.6 | 1.4x | | Q19 | 20 | 26 | 9 | 2.2x |
| Q9 | 42 | 46 | 22.3 | 1.9x | | Q20 | 18 | 28 | 12.1 | 1.5x |
| Q10 | 37 | 42 | 20 | 1.9x | | Q21 | 36 | 54 | 22.1 | 1.6x |
| Q11 | 5 | 8 | 3.9 | 1.3x | | Q22 | 16 | 14 | 6.2 | 2.3x |

## TPC-DS

| | DuckDB | DataFusion | Ours | Speedup | | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|---|
| Q1 | 9 | 10 | 5.7 | 1.6x | | Q51 | 63 | 70 | 19.6 | 3.2x |
| Q2 | 11 | 21 | 9.2 | 1.2x | | Q52 | 6 | 8 | 3.5 | 1.7x |
| Q3 | 6 | 9 | 3.6 | 1.7x | | Q53 | 9 | 12 | 5.2 | 1.7x |
| Q4 | 71 | 159 | 56.4 | 1.3x | | Q54 | 10 | 18 | 7.5 | 1.3x |
| Q5 | 17 | 21 | 18.8 | 0.9x | | Q55 | 6 | 7 | 3.4 | 1.8x |
| Q6 | 13 | 13 | 7 | 1.9x | | Q56 | 14 | 15 | 9.3 | 1.5x |
| Q7 | 24 | 20 | 10.6 | 1.9x | | Q57 | 16 | 44 | 18.2 | 0.9x |
| Q8 | 12 | 14 | 6.8 | 1.8x | | Q58 | 13 | 25 | 14.3 | 0.9x |
| Q9 | 47 | 39 | 14.2 | 2.7x | | Q59 | 21 | 43 | 13.2 | 1.6x |
| Q10 | 17 | 18 | 9.7 | 1.8x | | Q60 | 15 | 16 | 10.8 | 1.4x |
| Q11 | 40 | 102 | 35.7 | 1.1x | | Q61 | 21 | 31 | 10.1 | 2.1x |
| Q12 | 6 | 8 | 4.4 | 1.4x | | Q62 | 6 | 9 | 4.9 | 1.2x |
| Q13 | 25 | 31 | 11.6 | 2.2x | | Q63 | 9 | 12 | 5.1 | 1.8x |
| Q14 | 51 | 96 | 40.3 | 1.3x | | Q64 | 41 | 150 | 31 | 1.3x |
| Q15 | 6 | 6 | 4.6 | 1.3x | | Q65 | 22 | 29 | 15.4 | 1.4x |
| Q16 | 10 | 8 | 4.4 | 1.8x | | Q66 | 15 | 24 | 15.4 | 1.0x |
| Q17 | 15 | 33 | 11.6 | 1.3x | | Q67 | 77 | 132 | 39 | 2.0x |
| Q18 | 23 | 24 | 17 | 1.4x | | Q68 | 20 | 23 | 10.4 | 1.9x |
| Q19 | 11 | 14 | 6.4 | 1.7x | | Q69 | 16 | 18 | 11 | 1.5x |
| Q20 | 5 | 6 | 3.6 | 1.4x | | Q70 | 16 | 25 | 9.9 | 1.6x |
| Q21 | 4 | 7 | 2.6 | 1.5x | | Q71 | 11 | 13 | 9.6 | 1.1x |
| Q22 | 18 | 131 | 17.4 | 1.0x | | Q72 | 26 | 573 | 23.3 | 1.1x |
| Q23 | 55 | 133 | 37.2 | 1.5x | | Q73 | 10 | 14 | 5.5 | 1.8x |
| Q24 | 15 | 50 | 17.8 | 0.8x | | Q74 | 49 | 51 | 25.2 | 1.9x |
| Q25 | 13 | 35 | 9.1 | 1.4x | | Q75 | 27 | 57 | 22.6 | 1.2x |
| Q26 | 14 | 12 | 7 | 1.7x | | Q76 | 14 | 14 | 10.7 | 1.3x |
| Q27 | 24 | 54 | 13.9 | 1.7x | | Q77 | 15 | 20 | 13.7 | 1.1x |
| Q28 | 40 | 39 | 17.5 | 2.2x | | Q78 | 48 | 68 | 46.2 | 1.0x |
| Q29 | 19 | 38 | 11.5 | 1.7x | | Q79 | 17 | 19 | 9 | 1.9x |
| Q30 | 13 | 16 | 9.2 | 1.4x | | Q80 | 21 | 48 | 16.4 | 1.3x |
| Q31 | 21 | 37 | 12.3 | 1.7x | | Q81 | 14 | 13 | 9.8 | 1.3x |
| Q32 | 5 | 5 | 2.7 | 1.9x | | Q82 | 7 | 11 | 4.6 | 1.5x |
| Q33 | 13 | 15 | 9.3 | 1.4x | | Q83 | 8 | 11 | 9.2 | 0.9x |
| Q34 | 11 | 14 | 6.2 | 1.8x | | Q84 | 10 | 10 | 5.3 | 1.9x |
| Q35 | 20 | 23 | 15 | 1.3x | | Q85 | 16 | 29 | 13.8 | 1.2x |
| Q36 | 24 | 41 | 8.3 | 2.9x | | Q86 | 5 | 6 | 3.7 | 1.4x |
| Q37 | 5 | 7 | 3.5 | 1.4x | | Q87 | 17 | 23 | 27.9 | 0.6x |
| Q38 | 16 | 21 | 23.6 | 0.7x | | Q88 | 47 | 50 | 23.1 | 2.0x |
| Q39 | 10 | 22 | 5.8 | 1.7x | | Q89 | 10 | 15 | 6.9 | 1.4x |
| Q40 | 5 | 9 | 3.9 | 1.3x | | Q90 | 4 | 5 | 3.3 | 1.2x |
| Q41 | 4 | 5 | 2.8 | 1.4x | | Q91 | 10 | 13 | 6 | 1.7x |
| Q42 | 6 | 7 | 3.7 | 1.6x | | Q92 | 6 | 7 | 3.3 | 1.8x |
| Q43 | 10 | 12 | 6.1 | 1.6x | | Q93 | 11 | 24 | 5.9 | 1.9x |
| Q44 | 24 | 22 | 13.4 | 1.6x | | Q94 | 9 | 8 | 3.9 | 2.1x |
| Q45 | 8 | 8 | 5.8 | 1.4x | | Q95 | 16 | 32 | 16.8 | 1.0x |
| Q46 | 23 | 23 | 11.7 | 2.0x | | Q96 | 6 | 8 | 2.8 | 2.1x |
| Q47 | 31 | 112 | 28.7 | 1.1x | | Q97 | 15 | 19 | 15 | 1.0x |
| Q48 | 23 | 28 | 11.5 | 2.0x | | Q98 | 9 | 15 | 5.6 | 1.6x |
| Q49 | 18 | 25 | 14 | 1.3x | | Q99 | 9 | 16 | 5.9 | 1.5x |
| Q50 | 14 | 25 | 8.2 | 1.7x | |  | | | |  |

## Join Order Benchmark

| | DuckDB | DataFusion | Ours | Speedup | | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|---|
| 1a | 10 | 20 | 5.5 | 1.8x | | 16c | 66 | 5,636 | 34.7 | 1.9x |
| 1b | 24 | 24 | 3.9 | 6.2x | | 16d | 61 | 6,225 | 36.1 | 1.7x |
| 1c | 18 | 18 | 4.1 | 4.4x | | 17a | 42 | 1,840 | 31.7 | 1.3x |
| 1d | 30 | 25 | 3.9 | 6.4x | | 17b | 38 | 3,352 | 25 | 1.5x |
| 2a | 17 | 26 | 11.1 | 1.5x | | 17c | 38 | 3,201 | 29.6 | 1.3x |
| 2b | 16 | 24 | 11 | 1.5x | | 17d | 51 | 4,997 | 35.7 | 1.4x |
| 2c | 9 | 5 | 4.1 | 1.2x | | 17e | 77 | 2,720 | 30.2 | 2.5x |
| 2d | 23 | 34 | 12.9 | 1.8x | | 17f | 62 | 5,174 | 37.5 | 1.7x |
| 3a | 120 | 127 | 62.8 | 1.9x | | 18a | 38 | 108 | 21.5 | 1.8x |
| 3b | 102 | 118 | 67.4 | 1.5x | | 18b | 33 | 88 | 21.9 | 1.5x |
| 3c | 124 | 126 | 62.3 | 2.0x | | 18c | 46 | 97 | 25.8 | 1.8x |
| 4a | 23 | 36 | 12.7 | 1.8x | | 19a | 71 | 224 | 32.7 | 2.2x |
| 4b | 15 | 26 | 9.6 | 1.6x | | 19b | 39 | 234 | 21.1 | 1.8x |
| 4c | 27 | 40 | 13.6 | 2.0x | | 19c | 70 | 239 | 32.3 | 2.2x |
| 5a | 15 | 5 | 3.1 | 1.6x | | 19d | 99 | 204 | 31.5 | 3.1x |
| 5b | 89 | 6 | 3.9 | 1.5x | | 20a | 68 | 108 | 30.7 | 2.2x |
| 5c | 106 | 127 | 55.7 | 1.9x | | 20b | 66 | 81 | 23 | 2.9x |
| 6a | 41 | 69 | 14.6 | 2.8x | | 20c | 71 | 122 | 37.5 | 1.9x |
| 6b | 37 | 63 | 16.7 | 2.2x | | 21a | 64 | 132 | 30.4 | 2.1x |
| 6c | 33 | 61 | 14.3 | 2.3x | | 21b | 66 | 130 | 29 | 2.3x |
| 6d | 52 | 75 | 17.5 | 3.0x | | 21c | 66 | 136 | 30.6 | 2.2x |
| 6e | 51 | 69 | 14.6 | 3.5x | | 22a | 50 | 78 | 21.2 | 2.4x |
| 6f | 86 | 556 | 38.9 | 2.2x | | 22b | 41 | 79 | 20.8 | 2.0x |
| 7a | 33 | 87 | 15.7 | 2.1x | | 22c | 81 | 96 | 23.6 | 3.4x |
| 7b | 48 | 76 | 11.5 | 4.2x | | 22d | 65 | 115 | 21.9 | 3.0x |
| 7c | 77 | 147 | 58 | 1.3x | | 23a | 38 | 171 | 13.7 | 2.8x |
| 8a | 30 | 74 | 21.4 | 1.4x | | 23b | 32 | 121 | 14.1 | 2.3x |
| 8b | 30 | 77 | 16.9 | 1.8x | | 23c | 40 | 172 | 13.9 | 2.9x |
| 8c | 106 | 185 | 28.4 | 3.7x | | 24a | 69 | 252 | 33.9 | 2.0x |
| 8d | 51 | 57 | 21.5 | 2.4x | | 24b | 40 | 243 | 26 | 1.5x |
| 9a | 58 | 126 | 27.6 | 2.1x | | 25a | 47 | 123 | 31.4 | 1.5x |
| 9b | 46 | 132 | 25 | 1.8x | | 25b | 38 | 120 | 21.2 | 1.8x |
| 9c | 48 | 136 | 29.9 | 1.6x | | 25c | 54 | 135 | 31.7 | 1.7x |
| 9d | 102 | 149 | 33.8 | 3.0x | | 26a | 72 | 155 | 40 | 1.8x |
| 10a | 34 | 106 | 21.1 | 1.6x | | 26b | 55 | 152 | 34.7 | 1.6x |
| 10b | 30 | 56 | 13 | 2.3x | | 26c | 79 | 164 | 40.6 | 1.9x |
| 10c | 76 | 110 | 24 | 3.2x | | 27a | 67 | 134 | 30.1 | 2.2x |
| 11a | 12 | 33 | 7.9 | 1.5x | | 27b | 72 | 130 | 28.9 | 2.5x |
| 11b | 18 | 30 | 7.7 | 2.3x | | 27c | 67 | 132 | 30.2 | 2.2x |
| 11c | 17 | 30 | 7.4 | 2.3x | | 28a | 51 | 70 | 23.5 | 2.2x |
| 11d | 21 | 96 | 8.1 | 2.6x | | 28b | 34 | 60 | 20.6 | 1.7x |
| 12a | 21 | 49 | 15 | 1.4x | | 28c | 48 | 73 | 24.2 | 2.0x |
| 12b | 11 | 56 | 8.3 | 1.3x | | 29a | 42 | 204 | 32.6 | 1.3x |
| 12c | 28 | 45 | 16.3 | 1.7x | | 29b | 43 | 172 | 34.6 | 1.2x |
| 13a | 31 | 77 | 14.5 | 2.1x | | 29c | 58 | 255 | 31.8 | 1.8x |
| 13b | 22 | 77 | 13.2 | 1.7x | | 30a | 44 | 105 | 30.9 | 1.4x |
| 13c | 17 | 71 | 11.2 | 1.5x | | 30b | 35 | 109 | 24.7 | 1.4x |
| 13d | 31 | 79 | 15.7 | 2.0x | | 30c | 45 | 111 | 33.9 | 1.3x |
| 14a | 25 | 51 | 12.7 | 2.0x | | 31a | 50 | 139 | 29.6 | 1.7x |
| 14b | 19 | 45 | 11.4 | 1.7x | | 31b | 41 | 112 | 27.1 | 1.5x |
| 14c | 35 | 59 | 16.2 | 2.2x | | 31c | 53 | 146 | 33.2 | 1.6x |
| 15a | 40 | 149 | 18.2 | 2.2x | | 32a | 11 | 4 | 1.7 | 2.4x |
| 15b | 32 | 145 | 14.3 | 2.2x | | 32b | 16 | 23 | 10.1 | 1.6x |
| 15c | 49 | 196 | 20.6 | 2.4x | | 33a | 18 | 55 | 16.4 | 1.1x |
| 15d | 42 | 74 | 20 | 2.1x | | 33b | 25 | 46 | 15.8 | 1.6x |
| 16a | 42 | 5,592 | 31.1 | 1.4x | | 33c | 20 | 78 | 18.6 | 1.1x |
| 16b | 105 | 6,581 | 42.7 | 2.5x | |  | | | |  |

## Our own queries

What each one does is in [engines.rs](../crates/cli/benches/engines.rs), under the same name.

### GROUP BY

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| few, plain | 27 | 29 | 13.6 | 2.0x |
| many, plain | 150 | 165 | 30.8 | 4.9x |
| one hot, plain | 120 | 174 | 42.7 | 2.8x |
| distinct, plain | 197 | 181 | 43.6 | 4.2x |
| many, delta | 134 | 151 | 24.8 | 5.4x |
| many, delta, 10% pass | 35 | 35 | 11.6 | 3.0x |
| nulls in keys and values | 187 | 173 | 48.3 | 3.6x |
| sums that need 128 bits | 78 | 77 | 30.7 | 2.5x |
| two keys | 83 | 163 | 35 | 2.4x |
| sorted | 128 | 144 | 29.3 | 4.4x |
| l_orderkey, duckdb | 27 | 29 | 11.1 | 2.4x |
| two keys, duckdb | 23 | 24 | 7.4 | 3.1x |
| l_orderkey, pyarrow | 35 | 34 | 11.2 | 3.0x |
| two keys, pyarrow | 25 | 21 | 7.3 | 2.9x |
| clickbench, RegionID | 16 | 20 | 6 | 2.7x |
| clickbench, UserID | 25 | 25 | 12.2 | 2.0x |
| clickbench, WatchID, ClientIP | 109 | 92 | 28.3 | 3.3x |
| few, memory | 11 | 12 | 4.5 | 2.4x |
| many, memory | 116 | 133 | 24.2 | 4.8x |
| one hot, memory | 87 | 141 | 27.6 | 3.2x |
| distinct, memory | 164 | 152 | 34.8 | 4.4x |

### Sorting

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| random | 245 | 565 | 26.7 | 9.2x |
| sorted | 58 | 267 | 22.5 | 2.6x |
| reversed | 68 | 273 | 29.6 | 2.3x |
| few keys | 81 | 278 | 20.7 | 3.9x |
| skewed | 147 | 336 | 25 | 5.9x |
| wide keys | 283 | 550 | 41.8 | 6.8x |
| nulls | 250 | 548 | 28.3 | 8.8x |
| three keys | 373 | 1,129 | 36 | 10.4x |
| large rows | 730 | 794 | 108 | 6.8x |
| 1% pass | 27 | 25 | 9.1 | 2.7x |
| exponential | 331 | 550 | 27.6 | 12.0x |
| heavy_tail | 295 | 331 | 40.5 | 7.3x |
| clusters | 334 | 545 | 54.6 | 6.1x |
| nearly_sorted | 142 | 320 | 28.6 | 5.0x |
| sorted_runs | 109 | 246 | 33.6 | 3.2x |
| duplicates | 198 | 281 | 29.5 | 6.7x |
| two_scales | 334 | 443 | 54.1 | 6.2x |
| full_range | 289 | 574 | 42.3 | 6.8x |
| tpch lineitem, duckdb | 134 | 202 | 14.1 | 9.5x |
| tpch lineitem, pyarrow | 119 | 184 | 17.8 | 6.7x |
| text, hex | 293 | 366 | 35.9 | 8.2x |
| text, short | 153 | 188 | 30.2 | 5.1x |
| text, few | 258 | 94 | 17.2 | 5.5x |
| text, urls | 832 | 482 | 69.4 | 6.9x |
| text, repeated_urls | 747 | 417 | 62.9 | 6.6x |
| text, sorted | 88 | 156 | 16 | 5.5x |
| text, nearly_sorted | 269 | 396 | 49.4 | 5.4x |
| text, sentences | 323 | 207 | 51.8 | 4.0x |
| text, descending | 839 | 481 | 68.6 | 7.0x |
| text, two keys | 251 | 303 | 26.8 | 9.4x |
| text, by a number | 230 | 157 | 28.8 | 5.5x |
| one column, memory | 149 | 526 | 22.1 | 6.7x |
| four columns, memory | 382 | 571 | 45.4 | 8.4x |

### Joins, without the benchmarks above

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| small table | 8 | 7 | 3.3 | 2.1x |
| small table, 5% match | 5 | 6 | 3.2 | 1.6x |
| large table | 16 | 37 | 6.4 | 2.5x |
| large table, 1% match | 13 | 24 | 4.9 | 2.7x |
| large table, wide keys | 61 | 49 | 20.2 | 2.4x |
| large table, text keys | 116 | 133 | 62.8 | 1.8x |
| 16 matches | 34 | 19 | 9 | 2.1x |
| three tables, group | 20 | 53 | 11.6 | 1.7x |
| rows | 20 | 12 | 6 | 2.0x |
| two keys | 65 | 63 | 20.6 | 3.1x |
| skewed keys | 49 | 57 | 15.5 | 3.2x |
| null keys | 18 | 34 | 7 | 2.6x |
| short text keys | 105 | 135 | 44.2 | 2.4x |
| two large tables | 89 | 115 | 111 | 0.8x |
| semi, small right side | 6 | 6 | 3.3 | 1.8x |
| semi, small left side | 9 | 7 | 4.4 | 1.6x |
| semi, more conditions | 59 | 38 | 14.2 | 2.7x |
| anti, small right side | 36 | 24 | 4.8 | 5.0x |
| anti, small left side | 9 | 7 | 4.4 | 1.6x |
| left, few match | 40 | 26 | 7.4 | 3.5x |
| left, small left side | 12 | 17 | 7.6 | 1.6x |
| left, more conditions | 64 | 44 | 17.7 | 2.5x |
| full | 39 | 26 | 8.6 | 3.0x |
| less than | 14 | 42 | 4.1 | 3.4x |
| between | 1,926 | 1,335 | 20.6 | 64.8x |
| equal and between | 140 | 120 | 6.6 | 18.2x |
| semi, less than | 10 | 15 | 3.8 | 2.6x |
| either of two | 14 | 5 | 8.5 | 0.6x |
| grouped pairs | 23 | 83 | 1.3 | 17.7x |
| numbers from text as keys | 102 | 121 | 20.5 | 5.0x |
| by hand, q4 | 11 | 14 | 9.1 | 1.2x |
| by hand, q13 | 44 | 31 | 14.5 | 2.1x |
| by hand, q16 | 10 | 10 | 6.7 | 1.5x |
| by hand, q21 | 35 | 52 | 21.7 | 1.6x |
| by hand, q22 | 9 | 9 | 4.5 | 2.0x |

### Window functions

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| whole, few partitions | 42 | 139 | 13.9 | 3.0x |
| whole, many partitions | 224 | 374 | 35.6 | 6.3x |
| whole, one partition | 105 | 24 | 8.2 | 2.9x |
| whole, different values | 77 | 134 | 23.5 | 3.3x |
| rank, few partitions | 323 | 724 | 44.7 | 7.2x |
| rank, skewed | 441 | 2,470 | 44.9 | 9.8x |
| rank, many partitions | 252 | 669 | 38.6 | 6.5x |
| rank, one partition | 397 | 1,303 | 37.4 | 10.6x |
| rank, many ties | 273 | 1,263 | 34.8 | 7.8x |
| running sum, skewed | 540 | 2,601 | 66.1 | 8.2x |
| running sum, one partition | 778 | 3,174 | 56.8 | 13.7x |
| previous row, many partitions | 239 | 589 | 31.8 | 7.5x |
| average of 7 rows | 352 | 781 | 49.6 | 7.1x |
| largest of 1,000 rows | 2,862 | 2,251 | 41.2 | 54.6x |
| largest within 1,000 | 2,504 | 2,181 | 87.9 | 24.8x |
| five functions | 1,123 | 5,862 | 90 | 12.5x |
| large rows | 679 | 2,679 | 116 | 5.9x |
| latest, few partitions | 21 | 379 | 7.3 | 2.9x |
| latest, many partitions | 133 | 551 | 31.2 | 4.3x |
| best 10, skewed | 391 | 2,416 | 36.4 | 10.7x |
| text as the partition | 253 | 265 | 82.1 | 3.1x |
| text as the order | 333 | 392 | 117 | 2.8x |
| running sum of floats | 337 | 648 | 33.9 | 9.9x |

### JSON files

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| count | 98 | 114 | 27.5 | 3.6x |
| the first field | 114 | 122 | 29.1 | 3.9x |
| a field after a long text | 112 | 122 | 34.2 | 3.3x |
| a long text | 131 | 136 | 41.9 | 3.1x |
| 8 of 9 fields | 149 | 175 | 51.5 | 2.9x |
| few rows left | 118 | 127 | 29.7 | 4.0x |
| group by text | 122 | 131 | 36.4 | 3.4x |
| first rows | 28 | 12 | 3.2 | 3.8x |

### Values within JSON

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| json, first field | 49 | - | 6.6 | 7.4x |
| json, last field | 50 | - | 8.2 | 6.1x |
| json, four fields | 101 | - | 12.4 | 8.1x |
| json, nested | 70 | - | 8.4 | 8.3x |
| json, in a list | 57 | - | 8.2 | 7.0x |
| json, mostly missing | 62 | - | 9.2 | 6.7x |
| json, comparison | 51 | - | 8.4 | 6.1x |
| parquet, first field | 57 | - | 12.8 | 4.5x |
| parquet, last field | 60 | - | 15.9 | 3.8x |
| parquet, four fields | 145 | - | 21.6 | 6.7x |
| parquet, nested | 73 | - | 15 | 4.9x |
| parquet, in a list | 60 | - | 15.2 | 3.9x |
| parquet, mostly missing | 72 | - | 17.1 | 4.2x |
| parquet, comparison | 59 | - | 16.6 | 3.6x |

### CSV files

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| count | 201 | 125 | 25 | 5.0x |
| 1st of 16 columns | 205 | 140 | 29.4 | 4.8x |
| 6th of 16 columns | 190 | 135 | 30.5 | 4.4x |
| last column | 197 | 132 | 34.1 | 3.9x |
| all 16 columns | 343 | 310 | 90.1 | 3.4x |
| tpch q6 | 239 | 179 | 39.2 | 4.6x |
| group by | 235 | 164 | 41 | 4.0x |

All times are also in [benchmarks-m4.tsv](benchmarks-m4.tsv), with the median ones.
