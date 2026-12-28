# Benchmarks on the M4

How fast we are on a MacBook Air, compared with DuckDB and DataFusion. The ones on Graviton5 are in [benchmarks.md](benchmarks.md). Don't compare times between the two pages: the machines and the versions of our engine are different.

| | |
|---|---|
| **Measured on** | 2026-12-28 |
| **Our version** | [`4404e9b7`](https://github.com/cube2222/sql-asm-compiler/commit/4404e9b7d1a8b0a93880ff205e46066a4f27ae6d). Only the benchmark was changed, so that it waits while the Mac is too hot |
| **DuckDB** | 2.0.1 (`8d78114e90`), compiled for the M4 with `scripts/duckdb.sh` |
| **DataFusion** | 56.0.0, compiled for the M4 with `target-cpu=native` |
| **Compilers** | Rust 1.101.0 for DataFusion and ours, Apple clang 21.0.0 for DuckDB |
| **Machine** | MacBook Air (`Mac16,12`), M4 with 4 fast and 6 efficient cores, 16 GB of memory, macOS 27.0.1, on AC power |

Times are the best of 9 runs in ms, or of 3 if a query takes longer than a second in DuckDB or DataFusion. "Speedup" always compares with the faster of the other two, and averages are geometric. DuckDB and DataFusion only print whole milliseconds, so very short queries are less certain.

## In short

**We're faster in 403 of 418 queries,** about the same in 6, and [slower in 9](#where-were-slower). On average, it's 2.4x.

| | Queries | Speedup | On average | Slower |
|---|---|---|---|---|
| ClickBench | 43 | 1.0 to 5.2x | 2.0x | - |
| TPC-H | 22 | 1.1 to 2.5x | 1.7x | - |
| TPC-DS | 99 | 0.6 to 3.2x | 1.5x | 7 |
| Join Order Benchmark | 113 | 1.1 to 6.4x | 2.0x | - |
| `GROUP BY` | 21 | 1.9 to 5.7x | 3.2x | - |
| Sorting | 33 | 2.8 to 13.1x | 6.4x | - |
| Joins, without the benchmarks above | 35 | 0.6 to 45.1x | 2.7x | 2 |
| Window functions | 23 | 2.8 to 54.2x | 7.4x | - |
| JSON files | 8 | 2.8 to 4.0x | 3.4x | - |
| Values within JSON | 14 | 3.5 to 8.3x | 5.6x | - |
| CSV files | 7 | 3.5 to 5.2x | 4.3x | - |
| **All** | 418 | 0.6 to 54.2x | 2.4x | 9 |

The first four are standard benchmarks. Added up over all of their queries, and with the average speedup against each of the others:

| | DuckDB | DataFusion | Ours | Against DuckDB | Against DataFusion |
|---|---|---|---|---|---|
| ClickBench | 2.77 s | 2.75 s | 0.91 s | 2.2x | 2.2x |
| TPC-H | 0.45 s | 0.66 s | 0.26 s | 1.7x | 2.4x |
| TPC-DS | 1.79 s | 3.48 s | 1.19 s | 1.5x | 2.3x |
| Join Order Benchmark | 5.27 s | 53.77 s | 2.61 s | 2.1x | 5.8x |

- **DataFusion's time for the Join Order Benchmark** mostly comes from the variants of Q16 and Q17, which take several seconds each.
- **Window functions** are 6.3x without the two with frames of about 1,000 rows.
- **DataFusion can't read values within JSON,** so those are only compared with DuckDB.

## What was measured

- **ClickBench:** all 43 queries, over 10 of its 100 files, which have 10M of the 100M rows.
- **TPC-H and TPC-DS:** all 22 and 99 queries, at scale factor 1. That's the smallest size of TPC-H, and these aren't official TPC results.
- **Join Order Benchmark:** all 113 queries, over the whole IMDb dataset.
- **The other groups** are our own queries, mostly over 5M to 20M synthetic rows.
- **Not measured this time:** filters, expressions, floats, functions, distinct counts, the best rows, subqueries, sets, `ROLLUP`, `string_agg`, lists, recursion and zstd.

All files are in the page cache, so this doesn't measure the disk. Results of queries aren't printed.

**Heat:** the MacBook has no fan. Before each measurement, the benchmark waits until macOS doesn't slow down the CPU anymore. In 20 queries, it got too hot meanwhile, so all three engines were measured again, and the second times count. In 4 of them, it was too hot again at the end of one measurement: job, 16a (DataFusion), job, 16c (DataFusion), windows, rank, skewed (ours), csv, last column (DuckDB). These times may be a bit too long.

## Where we're slower

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| joins, either of two | 14 | 5 | 9.0 | 0.56x |
| tpcds, q87 | 18 | 21 | 28.1 | 0.64x |
| tpcds, q38 | 16 | 21 | 23.9 | 0.67x |
| joins, two large tables | 89 | 115 | 109.8 | 0.81x |
| tpcds, q83 | 7 | 11 | 8.6 | 0.81x |
| tpcds, q95 | 16 | 31 | 18.9 | 0.85x |
| tpcds, q24 | 15 | 50 | 17.1 | 0.88x |
| tpcds, q72 | 26 | 567 | 28.8 | 0.90x |
| tpcds, q57 | 16 | 43 | 17.2 | 0.93x |

## ClickBench

| | DuckDB | DataFusion | Ours | Speedup | | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|---|
| Q1 | 1 | 1 | 0.7 | 1.4x | | Q23 | 135 | 162 | 47.7 | 2.8x |
| Q2 | 2 | 2 | 1.2 | 1.7x | | Q24 | 170 | 499 | 44.3 | 3.8x |
| Q3 | 6 | 5 | 2.1 | 2.4x | | Q25 | 21 | 18 | 9.1 | 2.0x |
| Q4 | 7 | 5 | 2.3 | 2.2x | | Q26 | 27 | 17 | 12.5 | 1.4x |
| Q5 | 20 | 21 | 11.5 | 1.7x | | Q27 | 21 | 18 | 10.5 | 1.7x |
| Q6 | 39 | 36 | 17.5 | 2.1x | | Q28 | 111 | 113 | 47.8 | 2.3x |
| Q7 | 4 | 1 | 1 | 1.0x | | Q29 | 744 | 363 | 69.5 | 5.2x |
| Q8 | 2 | 2 | 1.5 | 1.3x | | Q30 | 7 | 9 | 4.4 | 1.6x |
| Q9 | 28 | 33 | 14.4 | 1.9x | | Q31 | 46 | 37 | 18.2 | 2.0x |
| Q10 | 43 | 46 | 20.3 | 2.1x | | Q32 | 50 | 40 | 18.7 | 2.1x |
| Q11 | 10 | 9 | 5.3 | 1.7x | | Q33 | 135 | 114 | 35 | 3.3x |
| Q12 | 11 | 11 | 6.3 | 1.7x | | Q34 | 157 | 184 | 82.3 | 1.9x |
| Q13 | 40 | 35 | 14 | 2.5x | | Q35 | 164 | 185 | 83 | 2.0x |
| Q14 | 62 | 57 | 21.3 | 2.7x | | Q36 | 25 | 27 | 15.1 | 1.7x |
| Q15 | 43 | 36 | 15 | 2.4x | | Q37 | 36 | 42 | 18.4 | 2.0x |
| Q16 | 24 | 25 | 12.5 | 1.9x | | Q38 | 34 | 22 | 11.8 | 1.9x |
| Q17 | 70 | 63 | 29.6 | 2.1x | | Q39 | 14 | 26 | 10.2 | 1.4x |
| Q18 | 58 | 62 | 22.1 | 2.6x | | Q40 | 74 | 82 | 31.7 | 2.3x |
| Q19 | 124 | 126 | 44.5 | 2.8x | | Q41 | 6 | 7 | 5.4 | 1.1x |
| Q20 | 3 | 5 | 2.2 | 1.4x | | Q42 | 5 | 7 | 4.3 | 1.2x |
| Q21 | 103 | 95 | 38.6 | 2.5x | | Q43 | 7 | 6 | 4.2 | 1.4x |
| Q22 | 78 | 92 | 40.2 | 1.9x | |  | | | |  |

## TPC-H

| | DuckDB | DataFusion | Ours | Speedup | | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|---|
| Q1 | 22 | 45 | 10.7 | 2.1x | | Q12 | 12 | 15 | 8.6 | 1.4x |
| Q2 | 8 | 12 | 5.7 | 1.4x | | Q13 | 43 | 30 | 14.7 | 2.0x |
| Q3 | 19 | 22 | 11.2 | 1.7x | | Q14 | 18 | 17 | 8.1 | 2.1x |
| Q4 | 11 | 13 | 8.4 | 1.3x | | Q15 | 12 | 25 | 5.7 | 2.1x |
| Q5 | 20 | 29 | 14.9 | 1.3x | | Q16 | 10 | 10 | 6.7 | 1.5x |
| Q6 | 10 | 11 | 4 | 2.5x | | Q17 | 21 | 73 | 11.9 | 1.8x |
| Q7 | 20 | 42 | 13.2 | 1.5x | | Q18 | 28 | 68 | 19.2 | 1.5x |
| Q8 | 23 | 34 | 16.3 | 1.4x | | Q19 | 19 | 25 | 8 | 2.4x |
| Q9 | 43 | 46 | 21.2 | 2.0x | | Q20 | 18 | 27 | 11.2 | 1.6x |
| Q10 | 36 | 42 | 19 | 1.9x | | Q21 | 36 | 51 | 31.4 | 1.1x |
| Q11 | 5 | 8 | 3.6 | 1.4x | | Q22 | 15 | 13 | 6.1 | 2.1x |

## TPC-DS

| | DuckDB | DataFusion | Ours | Speedup | | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|---|
| Q1 | 9 | 10 | 5.6 | 1.6x | | Q51 | 64 | 68 | 19.9 | 3.2x |
| Q2 | 11 | 21 | 9.2 | 1.2x | | Q52 | 6 | 7 | 3.2 | 1.9x |
| Q3 | 6 | 9 | 3.6 | 1.7x | | Q53 | 9 | 12 | 4.8 | 1.9x |
| Q4 | 71 | 158 | 54.3 | 1.3x | | Q54 | 9 | 19 | 7.5 | 1.2x |
| Q5 | 17 | 20 | 17.6 | 1.0x | | Q55 | 6 | 7 | 3.1 | 1.9x |
| Q6 | 13 | 13 | 6.5 | 2.0x | | Q56 | 14 | 15 | 8.6 | 1.6x |
| Q7 | 24 | 20 | 9.9 | 2.0x | | Q57 | 16 | 43 | 17.2 | 0.9x |
| Q8 | 12 | 15 | 6.2 | 1.9x | | Q58 | 12 | 24 | 12.1 | 1.0x |
| Q9 | 47 | 39 | 12.6 | 3.1x | | Q59 | 20 | 43 | 13 | 1.5x |
| Q10 | 17 | 18 | 9 | 1.9x | | Q60 | 15 | 16 | 9.5 | 1.6x |
| Q11 | 38 | 101 | 34.7 | 1.1x | | Q61 | 20 | 31 | 9.4 | 2.1x |
| Q12 | 6 | 8 | 4.2 | 1.4x | | Q62 | 6 | 9 | 4.7 | 1.3x |
| Q13 | 25 | 31 | 11 | 2.3x | | Q63 | 9 | 12 | 4.8 | 1.9x |
| Q14 | 51 | 94 | 37.5 | 1.4x | | Q64 | 40 | 151 | 28.8 | 1.4x |
| Q15 | 6 | 6 | 4.4 | 1.4x | | Q65 | 21 | 27 | 16.2 | 1.3x |
| Q16 | 10 | 8 | 4.2 | 1.9x | | Q66 | 15 | 23 | 14.1 | 1.1x |
| Q17 | 15 | 33 | 11.1 | 1.4x | | Q67 | 76 | 127 | 37.9 | 2.0x |
| Q18 | 23 | 23 | 16.7 | 1.4x | | Q68 | 19 | 23 | 9.9 | 1.9x |
| Q19 | 11 | 14 | 6 | 1.8x | | Q69 | 15 | 18 | 10.2 | 1.5x |
| Q20 | 5 | 7 | 3.5 | 1.4x | | Q70 | 15 | 24 | 9.4 | 1.6x |
| Q21 | 4 | 7 | 2.4 | 1.7x | | Q71 | 11 | 13 | 8.6 | 1.3x |
| Q22 | 18 | 130 | 17.1 | 1.1x | | Q72 | 26 | 567 | 28.8 | 0.9x |
| Q23 | 55 | 131 | 36.3 | 1.5x | | Q73 | 10 | 14 | 5.1 | 2.0x |
| Q24 | 15 | 50 | 17.1 | 0.9x | | Q74 | 48 | 50 | 24.3 | 2.0x |
| Q25 | 12 | 35 | 8.8 | 1.4x | | Q75 | 28 | 57 | 21.4 | 1.3x |
| Q26 | 14 | 12 | 6.4 | 1.9x | | Q76 | 14 | 14 | 10.6 | 1.3x |
| Q27 | 25 | 53 | 13.4 | 1.9x | | Q77 | 14 | 18 | 12.8 | 1.1x |
| Q28 | 40 | 38 | 16.8 | 2.3x | | Q78 | 48 | 69 | 46.1 | 1.0x |
| Q29 | 18 | 37 | 10.8 | 1.7x | | Q79 | 17 | 19 | 8.7 | 2.0x |
| Q30 | 13 | 15 | 8.8 | 1.5x | | Q80 | 21 | 46 | 15 | 1.4x |
| Q31 | 21 | 37 | 11.3 | 1.9x | | Q81 | 14 | 13 | 9.5 | 1.4x |
| Q32 | 5 | 5 | 2.6 | 1.9x | | Q82 | 6 | 11 | 4.1 | 1.5x |
| Q33 | 13 | 15 | 8.6 | 1.5x | | Q83 | 7 | 11 | 8.6 | 0.8x |
| Q34 | 11 | 14 | 5.8 | 1.9x | | Q84 | 10 | 10 | 5.2 | 1.9x |
| Q35 | 20 | 22 | 14.5 | 1.4x | | Q85 | 16 | 27 | 14.5 | 1.1x |
| Q36 | 24 | 39 | 7.7 | 3.1x | | Q86 | 5 | 5 | 3.5 | 1.4x |
| Q37 | 5 | 7 | 3.2 | 1.6x | | Q87 | 18 | 21 | 28.1 | 0.6x |
| Q38 | 16 | 21 | 23.9 | 0.7x | | Q88 | 46 | 49 | 21.4 | 2.1x |
| Q39 | 10 | 22 | 5.5 | 1.8x | | Q89 | 10 | 15 | 6.4 | 1.6x |
| Q40 | 5 | 8 | 3.6 | 1.4x | | Q90 | 4 | 6 | 3.2 | 1.2x |
| Q41 | 4 | 5 | 2.5 | 1.6x | | Q91 | 10 | 13 | 5.7 | 1.8x |
| Q42 | 6 | 7 | 3.2 | 1.9x | | Q92 | 6 | 7 | 3 | 2.0x |
| Q43 | 10 | 12 | 5.5 | 1.8x | | Q93 | 10 | 23 | 5.6 | 1.8x |
| Q44 | 23 | 21 | 14.5 | 1.4x | | Q94 | 9 | 8 | 3.5 | 2.3x |
| Q45 | 8 | 8 | 5.4 | 1.5x | | Q95 | 16 | 31 | 18.9 | 0.8x |
| Q46 | 23 | 22 | 11 | 2.0x | | Q96 | 6 | 8 | 2.7 | 2.2x |
| Q47 | 29 | 112 | 28.1 | 1.0x | | Q97 | 16 | 19 | 15.6 | 1.0x |
| Q48 | 22 | 27 | 11 | 2.0x | | Q98 | 9 | 15 | 5.1 | 1.8x |
| Q49 | 17 | 24 | 12.7 | 1.3x | | Q99 | 9 | 16 | 6.7 | 1.3x |
| Q50 | 14 | 25 | 7.6 | 1.8x | |  | | | |  |

## Join Order Benchmark

| | DuckDB | DataFusion | Ours | Speedup | | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|---|
| 1a | 10 | 20 | 5.1 | 2.0x | | 16c | 66 | 5,494 | 33.6 | 2.0x |
| 1b | 24 | 23 | 3.6 | 6.4x | | 16d | 61 | 5,761 | 33.3 | 1.8x |
| 1c | 18 | 17 | 3.7 | 4.6x | | 17a | 41 | 1,822 | 29.7 | 1.4x |
| 1d | 29 | 23 | 3.7 | 6.2x | | 17b | 38 | 3,238 | 23.8 | 1.6x |
| 2a | 17 | 25 | 10.4 | 1.6x | | 17c | 38 | 3,003 | 27.8 | 1.4x |
| 2b | 16 | 24 | 10.1 | 1.6x | | 17d | 50 | 4,732 | 32.8 | 1.5x |
| 2c | 9 | 5 | 4.5 | 1.1x | | 17e | 76 | 2,736 | 28.4 | 2.7x |
| 2d | 22 | 33 | 12 | 1.8x | | 17f | 59 | 4,884 | 32.6 | 1.8x |
| 3a | 117 | 127 | 60.3 | 1.9x | | 18a | 39 | 111 | 28.4 | 1.4x |
| 3b | 104 | 115 | 64.7 | 1.6x | | 18b | 35 | 85 | 22.6 | 1.5x |
| 3c | 121 | 132 | 63.8 | 1.9x | | 18c | 44 | 96 | 26 | 1.7x |
| 4a | 22 | 36 | 11.7 | 1.9x | | 19a | 70 | 222 | 41.2 | 1.7x |
| 4b | 15 | 27 | 8.6 | 1.7x | | 19b | 39 | 246 | 20.3 | 1.9x |
| 4c | 27 | 38 | 12.8 | 2.1x | | 19c | 69 | 237 | 42 | 1.6x |
| 5a | 15 | 5 | 2.5 | 2.0x | | 19d | 101 | 204 | 30.8 | 3.3x |
| 5b | 88 | 7 | 3.9 | 1.8x | | 20a | 68 | 107 | 29.3 | 2.3x |
| 5c | 102 | 123 | 58.5 | 1.7x | | 20b | 65 | 78 | 22.8 | 2.9x |
| 6a | 39 | 64 | 15.1 | 2.6x | | 20c | 69 | 120 | 35.7 | 1.9x |
| 6b | 35 | 62 | 15.9 | 2.2x | | 21a | 64 | 131 | 29.8 | 2.1x |
| 6c | 32 | 60 | 15.3 | 2.1x | | 21b | 65 | 130 | 28 | 2.3x |
| 6d | 52 | 73 | 17.2 | 3.0x | | 21c | 65 | 132 | 30.6 | 2.1x |
| 6e | 49 | 69 | 15.7 | 3.1x | | 22a | 49 | 78 | 21.3 | 2.3x |
| 6f | 85 | 525 | 36.9 | 2.3x | | 22b | 42 | 78 | 20.2 | 2.1x |
| 7a | 33 | 86 | 23.5 | 1.4x | | 22c | 81 | 94 | 23.1 | 3.5x |
| 7b | 48 | 80 | 13.2 | 3.6x | | 22d | 65 | 116 | 21.2 | 3.1x |
| 7c | 77 | 141 | 55.3 | 1.4x | | 23a | 37 | 171 | 13.6 | 2.7x |
| 8a | 30 | 71 | 20 | 1.5x | | 23b | 32 | 120 | 14 | 2.3x |
| 8b | 30 | 71 | 15.7 | 1.9x | | 23c | 40 | 171 | 13.3 | 3.0x |
| 8c | 103 | 183 | 27.3 | 3.8x | | 24a | 66 | 283 | 31 | 2.1x |
| 8d | 52 | 56 | 20.3 | 2.6x | | 24b | 41 | 241 | 24.8 | 1.7x |
| 9a | 58 | 125 | 25.9 | 2.2x | | 25a | 46 | 122 | 32.4 | 1.4x |
| 9b | 45 | 127 | 24.1 | 1.9x | | 25b | 38 | 121 | 25.8 | 1.5x |
| 9c | 47 | 135 | 28.5 | 1.6x | | 25c | 53 | 130 | 33.8 | 1.6x |
| 9d | 100 | 148 | 32.4 | 3.1x | | 26a | 71 | 150 | 38 | 1.9x |
| 10a | 33 | 105 | 19.8 | 1.7x | | 26b | 55 | 140 | 33 | 1.7x |
| 10b | 29 | 56 | 12.1 | 2.4x | | 26c | 75 | 156 | 36.1 | 2.1x |
| 10c | 73 | 110 | 24.7 | 3.0x | | 27a | 66 | 129 | 29.7 | 2.2x |
| 11a | 12 | 32 | 7.5 | 1.6x | | 27b | 70 | 128 | 28 | 2.5x |
| 11b | 18 | 30 | 7.1 | 2.5x | | 27c | 66 | 132 | 29 | 2.3x |
| 11c | 17 | 30 | 7 | 2.4x | | 28a | 50 | 70 | 22 | 2.3x |
| 11d | 21 | 94 | 7.9 | 2.7x | | 28b | 33 | 57 | 30.9 | 1.1x |
| 12a | 21 | 49 | 13.9 | 1.5x | | 28c | 48 | 71 | 22.9 | 2.1x |
| 12b | 11 | 56 | 7.8 | 1.4x | | 29a | 42 | 199 | 30.1 | 1.4x |
| 12c | 28 | 47 | 15.9 | 1.8x | | 29b | 42 | 168 | 30.3 | 1.4x |
| 13a | 31 | 76 | 13.9 | 2.2x | | 29c | 57 | 254 | 28.6 | 2.0x |
| 13b | 21 | 76 | 12.4 | 1.7x | | 30a | 44 | 104 | 31.5 | 1.4x |
| 13c | 17 | 71 | 10.8 | 1.6x | | 30b | 34 | 107 | 27 | 1.3x |
| 13d | 31 | 78 | 14.8 | 2.1x | | 30c | 45 | 112 | 33.4 | 1.3x |
| 14a | 24 | 50 | 12 | 2.0x | | 31a | 50 | 139 | 31.1 | 1.6x |
| 14b | 19 | 47 | 11.5 | 1.7x | | 31b | 41 | 110 | 30 | 1.4x |
| 14c | 36 | 58 | 15.4 | 2.3x | | 31c | 54 | 144 | 35.3 | 1.5x |
| 15a | 39 | 150 | 19 | 2.1x | | 32a | 11 | 4 | 1.6 | 2.5x |
| 15b | 33 | 144 | 14.5 | 2.3x | | 32b | 16 | 23 | 9.8 | 1.6x |
| 15c | 50 | 197 | 20.3 | 2.5x | | 33a | 18 | 55 | 14.8 | 1.2x |
| 15d | 42 | 74 | 19.1 | 2.2x | | 33b | 25 | 47 | 14.3 | 1.7x |
| 16a | 41 | 5,540 | 28.8 | 1.4x | | 33c | 20 | 77 | 17.4 | 1.1x |
| 16b | 105 | 5,874 | 41 | 2.6x | |  | | | |  |

## Our own queries

What each one does is in [engines.rs](../crates/cli/benches/engines.rs), under the same name.

### GROUP BY

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| few, plain | 27 | 29 | 13.3 | 2.0x |
| many, plain | 146 | 163 | 29.8 | 4.9x |
| one hot, plain | 114 | 168 | 39.3 | 2.9x |
| distinct, plain | 196 | 179 | 41.8 | 4.3x |
| many, delta | 149 | 147 | 25.6 | 5.7x |
| many, delta, 10% pass | 37 | 34 | 10.9 | 3.1x |
| nulls in keys and values | 201 | 174 | 49.9 | 3.5x |
| sums that need 128 bits | 80 | 75 | 30.9 | 2.4x |
| two keys | 88 | 163 | 33.6 | 2.6x |
| sorted | 131 | 144 | 30.5 | 4.3x |
| l_orderkey, duckdb | 27 | 29 | 11.1 | 2.4x |
| two keys, duckdb | 23 | 24 | 6.9 | 3.3x |
| l_orderkey, pyarrow | 34 | 33 | 13.4 | 2.5x |
| two keys, pyarrow | 24 | 21 | 7.4 | 2.8x |
| clickbench, RegionID | 16 | 19 | 5.9 | 2.7x |
| clickbench, UserID | 24 | 25 | 12.4 | 1.9x |
| clickbench, WatchID, ClientIP | 103 | 91 | 26.6 | 3.4x |
| few, memory | 11 | 12 | 4.5 | 2.4x |
| many, memory | 119 | 135 | 23.6 | 5.0x |
| one hot, memory | 87 | 137 | 27.2 | 3.2x |
| distinct, memory | 167 | 153 | 32.8 | 4.7x |

### Sorting

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| random | 250 | 575 | 26.1 | 9.6x |
| sorted | 57 | 269 | 13.3 | 4.3x |
| reversed | 68 | 276 | 16.2 | 4.2x |
| few keys | 78 | 276 | 20.3 | 3.8x |
| skewed | 148 | 338 | 24.2 | 6.1x |
| wide keys | 286 | 556 | 41.2 | 6.9x |
| nulls | 246 | 533 | 27.2 | 9.0x |
| three keys | 368 | 1,109 | 34.4 | 10.7x |
| large rows | 731 | 781 | 101 | 7.2x |
| 1% pass | 27 | 25 | 9 | 2.8x |
| exponential | 354 | 589 | 27.1 | 13.1x |
| heavy_tail | 284 | 306 | 39.3 | 7.2x |
| clusters | 323 | 527 | 53.6 | 6.0x |
| nearly_sorted | 137 | 312 | 27.8 | 4.9x |
| sorted_runs | 109 | 233 | 32.7 | 3.3x |
| duplicates | 204 | 315 | 28.6 | 7.1x |
| two_scales | 351 | 457 | 53.1 | 6.6x |
| full_range | 276 | 551 | 41.1 | 6.7x |
| tpch lineitem, duckdb | 131 | 187 | 13.8 | 9.5x |
| tpch lineitem, pyarrow | 118 | 176 | 17.4 | 6.8x |
| text, hex | 290 | 364 | 35.3 | 8.2x |
| text, short | 156 | 189 | 29.7 | 5.3x |
| text, few | 260 | 99 | 16.9 | 5.9x |
| text, urls | 835 | 485 | 68 | 7.1x |
| text, repeated_urls | 743 | 410 | 62.2 | 6.6x |
| text, sorted | 87 | 156 | 15.9 | 5.5x |
| text, nearly_sorted | 273 | 394 | 47.7 | 5.7x |
| text, sentences | 322 | 215 | 51 | 4.2x |
| text, descending | 834 | 492 | 67.8 | 7.3x |
| text, two keys | 256 | 306 | 26.1 | 9.8x |
| text, by a number | 228 | 157 | 28.4 | 5.5x |
| one column, memory | 147 | 530 | 22.1 | 6.7x |
| four columns, memory | 367 | 562 | 43.2 | 8.5x |

### Joins, without the benchmarks above

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| small table | 8 | 7 | 3 | 2.3x |
| small table, 5% match | 5 | 6 | 3 | 1.7x |
| large table | 16 | 36 | 6 | 2.7x |
| large table, 1% match | 13 | 24 | 4.6 | 2.8x |
| large table, wide keys | 61 | 48 | 19.8 | 2.4x |
| large table, text keys | 116 | 134 | 62.5 | 1.9x |
| 16 matches | 34 | 19 | 8.6 | 2.2x |
| three tables, group | 20 | 52 | 11.3 | 1.8x |
| rows | 21 | 12 | 5.7 | 2.1x |
| two keys | 65 | 62 | 20.5 | 3.0x |
| skewed keys | 49 | 57 | 15.2 | 3.2x |
| null keys | 19 | 34 | 6.5 | 2.9x |
| short text keys | 106 | 137 | 42.8 | 2.5x |
| two large tables | 89 | 115 | 110 | 0.8x |
| semi, small right side | 6 | 6 | 3 | 2.0x |
| semi, small left side | 9 | 7 | 4.1 | 1.7x |
| semi, more conditions | 59 | 38 | 14 | 2.7x |
| anti, small right side | 36 | 24 | 4.7 | 5.1x |
| anti, small left side | 9 | 7 | 4.1 | 1.7x |
| left, few match | 39 | 26 | 6.8 | 3.8x |
| left, small left side | 12 | 17 | 7.2 | 1.7x |
| left, more conditions | 64 | 44 | 17.4 | 2.5x |
| full | 39 | 26 | 8.8 | 3.0x |
| less than | 14 | 43 | 4.3 | 3.3x |
| between | 1,860 | 1,343 | 29.8 | 45.1x |
| equal and between | 135 | 118 | 5.6 | 21.1x |
| semi, less than | 10 | 14 | 3.3 | 3.0x |
| either of two | 14 | 5 | 9 | 0.6x |
| grouped pairs | 23 | 80 | 1.4 | 16.4x |
| numbers from text as keys | 101 | 116 | 20.1 | 5.0x |
| by hand, q4 | 11 | 14 | 8.5 | 1.3x |
| by hand, q13 | 43 | 30 | 14.6 | 2.1x |
| by hand, q16 | 10 | 10 | 6.6 | 1.5x |
| by hand, q21 | 35 | 52 | 31.3 | 1.1x |
| by hand, q22 | 9 | 9 | 4.2 | 2.1x |

### Window functions

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| whole, few partitions | 42 | 133 | 13.6 | 3.1x |
| whole, many partitions | 218 | 371 | 34.1 | 6.4x |
| whole, one partition | 105 | 24 | 8.6 | 2.8x |
| whole, different values | 82 | 147 | 21.8 | 3.8x |
| rank, few partitions | 337 | 760 | 43.7 | 7.7x |
| rank, skewed | 420 | 2,456 | 46.8 | 9.0x |
| rank, many partitions | 224 | 619 | 31.4 | 7.1x |
| rank, one partition | 413 | 1,333 | 36.4 | 11.3x |
| rank, many ties | 281 | 1,288 | 34.1 | 8.2x |
| running sum, skewed | 555 | 2,603 | 65 | 8.5x |
| running sum, one partition | 770 | 2,932 | 52.6 | 14.6x |
| previous row, many partitions | 244 | 583 | 31.1 | 7.8x |
| average of 7 rows | 362 | 788 | 48.5 | 7.5x |
| largest of 1,000 rows | 2,841 | 2,222 | 41 | 54.2x |
| largest within 1,000 | 2,533 | 2,145 | 88.5 | 24.2x |
| five functions | 1,042 | 5,903 | 88 | 11.8x |
| large rows | 724 | 2,701 | 113 | 6.4x |
| latest, few partitions | 20 | 392 | 7.2 | 2.8x |
| latest, many partitions | 136 | 557 | 30.5 | 4.5x |
| best 10, skewed | 383 | 2,404 | 33.9 | 11.3x |
| text as the partition | 249 | 265 | 81.3 | 3.1x |
| text as the order | 331 | 395 | 116 | 2.9x |
| running sum of floats | 338 | 673 | 33.7 | 10.0x |

### JSON files

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| count | 99 | 114 | 27.4 | 3.6x |
| the first field | 116 | 121 | 28.8 | 4.0x |
| a field after a long text | 116 | 122 | 33.8 | 3.4x |
| a long text | 135 | 136 | 41.9 | 3.2x |
| 8 of 9 fields | 145 | 175 | 51.9 | 2.8x |
| few rows left | 116 | 127 | 29.7 | 3.9x |
| group by text | 118 | 128 | 36.4 | 3.2x |
| first rows | 28 | 11 | 3.2 | 3.4x |

### Values within JSON

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| json, first field | 47 | - | 6.5 | 7.2x |
| json, last field | 46 | - | 8.2 | 5.6x |
| json, four fields | 100 | - | 12.1 | 8.3x |
| json, nested | 68 | - | 8.3 | 8.2x |
| json, in a list | 55 | - | 8.2 | 6.7x |
| json, mostly missing | 63 | - | 9 | 7.0x |
| json, comparison | 47 | - | 8.4 | 5.6x |
| parquet, first field | 55 | - | 12.7 | 4.3x |
| parquet, last field | 58 | - | 15.4 | 3.8x |
| parquet, four fields | 132 | - | 20.9 | 6.3x |
| parquet, nested | 80 | - | 15 | 5.3x |
| parquet, in a list | 68 | - | 15.1 | 4.5x |
| parquet, mostly missing | 76 | - | 17 | 4.5x |
| parquet, comparison | 58 | - | 16.6 | 3.5x |

### CSV files

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| count | 194 | 126 | 24.3 | 5.2x |
| 1st of 16 columns | 203 | 137 | 29.4 | 4.7x |
| 6th of 16 columns | 209 | 140 | 30.5 | 4.6x |
| last column | 220 | 132 | 35.5 | 3.7x |
| all 16 columns | 335 | 304 | 85.7 | 3.5x |
| tpch q6 | 234 | 177 | 37.4 | 4.7x |
| group by | 230 | 165 | 39.8 | 4.1x |

All times are also in [benchmarks-m4.tsv](benchmarks-m4.tsv), with the median ones.
