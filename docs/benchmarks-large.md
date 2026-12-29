# Benchmarks at a larger size, with ClickHouse

How fast we are on a machine with 32 cores, compared with DuckDB, DataFusion and ClickHouse, over Parquet files of up to 34 GB. The results at smaller sizes are in [benchmarks.md](benchmarks.md) and, for the MacBook Air, in [benchmarks-m4.md](benchmarks-m4.md).

| | |
|---|---|
| **Measured on** | 2026-12-28 |
| **Our version** | [`9329babc`](https://github.com/cube2222/sql-asm-compiler/commit/9329babc) |
| **DuckDB** | 2.0.1 (`8d78114e90`), compiled for this CPU |
| **DataFusion** | 56.0.0, compiled for this CPU |
| **ClickHouse** | 27.1.1.2591, as `clickhouse-local`. It's the official program for ARM64, so it isn't compiled for this CPU |
| **Machine** | `m9g.8xlarge` on AWS: Graviton5 with 32 cores, 128 GB of memory, Ubuntu 26.04 |

**The data:**

| | Queries | Size | Parquet files |
|---|---|---|---|
| ClickBench | all 43 | complete, 100M rows | 14 GB in 100 files |
| TPC-H | all 22 | scale factor 100, 600M rows in the largest table | 33 GB |
| TPC-DS | all 99 | scale factor 100 | 34 GB |
| Join Order Benchmark | all 113 | complete, there's only one size | 1.7 GB |

These aren't official results of TPC.

## Results

**We're faster than all three others in 266 of 277 queries,** and 2.1x as fast as the fastest of them on average. But there are gaps:

- **Two queries of TPC-H have no result in our engine at this size,** while DuckDB and DataFusion can run them. Averages and totals leave them out, so they look better than they should.
  - **Q1** is an error, because one of its sums needs about 1.1 * 10^19, which doesn't fit in 64 bits. The others calculate it with 128.
  - **Q21** takes longer than 120 s, and 1.8 s in DuckDB, because joins copied a list for each batch of rows.
- **Q95 of TPC-DS** takes 11 times as long as in DuckDB, and over a quarter of our whole time for TPC-DS. Q87 takes 3 times as long.
- **ClickHouse beats us in four queries of ClickBench.** Three of them make very many groups, such as one for each user. It doesn't answer them from a cache: without its caches, Q5 and Q18 are as fast. But in Q18, which wants any 10 groups, it stops after 41M of the 100M rows, and we read all of them.

**Two of these are fixed in newer versions,** measured on the same machine right after. The tables below don't include that:

| | DuckDB | DataFusion | ClickHouse | Ours, `9329babc` | Ours, `0e798e64` | Ours, `1e6e5cde` |
|---|---|---|---|---|---|---|
| TPC-H, Q21 | 1,836 | 4,583 | 4,532 | timeout | 669 | - |
| TPC-DS, Q95 | 554 | 793 | 3,356 | 6,200 | 360 | 320 |

<!-- Everything from here is written by scripts/standard/report.py -->

Added up over the queries that all four engines can run:

|  | Queries | DuckDB | DataFusion | ClickHouse | Ours |
| --- | --- | --- | --- | --- | --- |
| ClickBench | 43 of 43 | 8.14 s | 9.86 s | 4.67 s | 2.62 s |
| TPC-H | 19 of 22 | 13.47 s | 25.53 s | 14.70 s | 4.63 s |
| TPC-DS | 98 of 99 | 45.84 s | 103.63 s | 156.26 s | 22.82 s |
| Join Order Benchmark | 113 of 113 | 4.64 s | 24.08 s | 7.77 s | 2.03 s |

How many times as fast we are, as a geometric average over each query that both can run, and in how many queries we're faster or slower than the fastest of the others:

|  | Against DuckDB | Against DataFusion | Against ClickHouse | Against the fastest one | Faster | Same | Slower | We have no result |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ClickBench | 3.3x | 3.1x | 2.1x | 1.7x | 38 | 1 | 4 | 0 |
| TPC-H | 2.8x | 4.4x | 3.0x | 2.5x | 20 | 0 | 0 | 2 |
| TPC-DS | 2.9x | 4.3x | 3.2x | 2.3x | 95 | 0 | 4 | 0 |
| Join Order Benchmark | 2.3x | 4.3x | 3.8x | 2.1x | 113 | 0 | 0 | 0 |
| **All** | 2.7x | 4.1x | 3.2x | 2.1x | 266 | 1 | 8 | 2 |

### Queries without a time

| Query | Engine | Why |
| --- | --- | --- |
| TPC-H, Q1 | Ours | error: error: the result of a sum doesn't fit in 64 bits |
| TPC-H, Q5 | ClickHouse | timeout: longer than 120 s |
| TPC-H, Q21 | Ours | timeout: longer than 120 s |
| TPC-DS, Q72 | DataFusion | timeout: longer than 120 s |

### Where we're slower than the fastest one

| Query | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| TPC-DS, Q95 | 554 | 793 | 3,356 | 6,200 | 0.09x |
| ClickBench, Q18 | 210 | 298 | 15 | 80.9 | 0.19x |
| TPC-DS, Q87 | 502 | 515 | 745 | 1,600 | 0.31x |
| TPC-DS, Q76 | 503 | 431 | 303 | 554 | 0.55x |
| ClickBench, Q5 | 82 | 119 | 27 | 39.8 | 0.68x |
| TPC-DS, Q59 | 537 | 1,291 | 503 | 637 | 0.79x |
| ClickBench, Q40 | 96 | 106 | 31 | 38.8 | 0.80x |
| ClickBench, Q16 | 107 | 139 | 38 | 41.2 | 0.92x |

### With fewer cores

ClickBench on the same machine, with only some of its cores. In brackets is how many times as fast that is as with the number before it, as a geometric average:

|  | 8 cores | 16 cores | 32 cores |
| --- | --- | --- | --- |
| DuckDB | 24.45 s | 13.34 s (1.64x) | 8.14 s (1.45x) |
| DataFusion | 23.12 s | 13.62 s (1.52x) | 9.86 s (1.28x) |
| ClickHouse | 9.77 s | 6.11 s (1.47x) | 4.67 s (1.27x) |
| Ours | 6.02 s | 3.53 s (1.52x) | 2.62 s (1.28x) |

### ClickBench, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 10 | 1 | 8 | 0.4 | 2.6x |
| Q2 | 11 | 6 | 7 | 2 | 3.0x |
| Q3 | 20 | 15 | 12 | 4.4 | 2.7x |
| Q4 | 22 | 15 | 19 | 4.4 | 3.4x |
| Q5 | 82 | 119 | 27 | 39.8 | 0.7x |
| Q6 | 121 | 128 | 65 | 54.1 | 1.2x |
| Q7 | 15 | 1 | 6 | 1 | 1.0x |
| Q8 | 12 | 7 | 7 | 2.4 | 2.9x |
| Q9 | 108 | 148 | 98 | 45.8 | 2.1x |
| Q10 | 143 | 205 | 117 | 81.9 | 1.4x |
| Q11 | 33 | 34 | 24 | 12.7 | 1.9x |
| Q12 | 36 | 38 | 26 | 13.7 | 1.9x |
| Q13 | 124 | 142 | 95 | 47.7 | 2.0x |
| Q14 | 201 | 221 | 115 | 85 | 1.4x |
| Q15 | 132 | 150 | 97 | 54.6 | 1.8x |
| Q16 | 107 | 139 | 38 | 41.2 | 0.9x |
| Q17 | 266 | 305 | 143 | 128 | 1.1x |
| Q18 | 210 | 298 | 15 | 80.9 | 0.2x |
| Q19 | 466 | 642 | 218 | 201 | 1.1x |
| Q20 | 14 | 14 | 10 | 4 | 2.5x |
| Q21 | 273 | 257 | 160 | 93.2 | 1.7x |
| Q22 | 227 | 257 | 180 | 98.4 | 1.8x |
| Q23 | 395 | 541 | 261 | 137 | 1.9x |
| Q24 | 159 | 1,908 | 59 | 51.9 | 1.1x |
| Q25 | 38 | 29 | 16 | 9.8 | 1.6x |
| Q26 | 66 | 49 | 79 | 19.8 | 2.5x |
| Q27 | 38 | 30 | 16 | 10.2 | 1.6x |
| Q28 | 292 | 312 | 249 | 111 | 2.2x |
| Q29 | 2,132 | 1,021 | 529 | 204 | 2.6x |
| Q30 | 22 | 19 | 463 | 5.2 | 3.7x |
| Q31 | 131 | 141 | 93 | 37.4 | 2.5x |
| Q32 | 173 | 167 | 122 | 43.3 | 2.8x |
| Q33 | 529 | 591 | 246 | 137 | 1.8x |
| Q34 | 598 | 770 | 421 | 320 | 1.3x |
| Q35 | 600 | 765 | 433 | 313 | 1.4x |
| Q36 | 87 | 121 | 77 | 28.8 | 2.7x |
| Q37 | 48 | 53 | 25 | 19.6 | 1.3x |
| Q38 | 44 | 29 | 20 | 12.2 | 1.6x |
| Q39 | 22 | 34 | 19 | 11.1 | 1.7x |
| Q40 | 96 | 106 | 31 | 38.8 | 0.8x |
| Q41 | 12 | 11 | 11 | 4 | 2.8x |
| Q42 | 12 | 11 | 10 | 3.5 | 2.9x |
| Q43 | 14 | 11 | 8 | 3.5 | 2.3x |

### TPC-H, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 628 | 1,083 | 1,248 | error | - |
| Q2 | 172 | 392 | 173 | 100 | 1.7x |
| Q3 | 809 | 967 | 1,096 | 237 | 3.4x |
| Q4 | 494 | 385 | 354 | 192 | 1.8x |
| Q5 | 869 | 1,760 | timeout | 374 | 2.3x |
| Q6 | 350 | 289 | 266 | 88.2 | 3.0x |
| Q7 | 822 | 3,139 | 1,560 | 345 | 2.4x |
| Q8 | 1,035 | 1,111 | 701 | 431 | 1.6x |
| Q9 | 1,855 | 3,004 | 1,701 | 631 | 2.7x |
| Q10 | 877 | 1,354 | 953 | 358 | 2.4x |
| Q11 | 149 | 388 | 589 | 64.6 | 2.3x |
| Q12 | 458 | 446 | 633 | 202 | 2.2x |
| Q13 | 1,259 | 1,430 | 1,624 | 436 | 2.9x |
| Q14 | 595 | 629 | 409 | 170 | 2.4x |
| Q15 | 555 | 1,165 | 731 | 144 | 3.9x |
| Q16 | 191 | 227 | 189 | 77.6 | 2.4x |
| Q17 | 882 | 3,532 | 533 | 302 | 1.8x |
| Q18 | 1,512 | 4,810 | 1,714 | 363 | 4.2x |
| Q19 | 566 | 871 | 646 | 157 | 3.6x |
| Q20 | 675 | 1,210 | 642 | 229 | 2.8x |
| Q21 | 1,836 | 4,583 | 4,532 | timeout | - |
| Q22 | 217 | 183 | 182 | 98.5 | 1.8x |

### TPC-DS, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 74 | 129 | 96 | 34.4 | 2.2x |
| Q2 | 244 | 383 | 191 | 94.7 | 2.0x |
| Q3 | 213 | 214 | 148 | 66.6 | 2.2x |
| Q4 | 909 | 6,124 | 1,785 | 466 | 1.9x |
| Q5 | 490 | 449 | 466 | 199 | 2.3x |
| Q6 | 306 | 537 | 164 | 80.1 | 2.0x |
| Q7 | 379 | 419 | 239 | 119 | 2.0x |
| Q8 | 203 | 184 | 126 | 52.2 | 2.4x |
| Q9 | 2,054 | 976 | 1,091 | 268 | 3.6x |
| Q10 | 304 | 208 | 193 | 68.7 | 2.8x |
| Q11 | 564 | 4,358 | 821 | 298 | 1.9x |
| Q12 | 88 | 186 | 56 | 38.3 | 1.5x |
| Q13 | 402 | 553 | 323 | 101 | 3.2x |
| Q14 | 2,008 | 3,148 | 3,575 | 526 | 3.8x |
| Q15 | 87 | 85 | 270 | 34.3 | 2.5x |
| Q16 | 154 | 208 | 97 | 18.9 | 5.1x |
| Q17 | 482 | 1,090 | 634 | 160 | 3.0x |
| Q18 | 163 | 224 | 495 | 54 | 3.0x |
| Q19 | 286 | 269 | 204 | 90.9 | 2.2x |
| Q20 | 93 | 91 | 65 | 21.4 | 3.0x |
| Q21 | 43 | 203 | 133 | 14.6 | 2.9x |
| Q22 | 328 | 550 | 900 | 267 | 1.2x |
| Q23 | 2,903 | 6,629 | 5,162 | 1,100 | 2.6x |
| Q24 | 430 | 1,711 | 986 | 152 | 2.8x |
| Q25 | 435 | 1,196 | 551 | 144 | 3.0x |
| Q26 | 123 | 153 | 125 | 33.5 | 3.7x |
| Q27 | 321 | 1,234 | 652 | 124 | 2.6x |
| Q28 | 1,385 | 998 | 982 | 312 | 3.2x |
| Q29 | 527 | 1,332 | 639 | 165 | 3.2x |
| Q30 | 60 | 102 | 103 | 35.9 | 1.7x |
| Q31 | 368 | 764 | 472 | 108 | 3.4x |
| Q32 | 130 | 100 | 115 | 8.5 | 11.8x |
| Q33 | 449 | 301 | 256 | 117 | 2.2x |
| Q34 | 222 | 235 | 142 | 74.9 | 1.9x |
| Q35 | 402 | 401 | 349 | 117 | 3.0x |
| Q36 | 414 | 1,230 | 624 | 104 | 4.0x |
| Q37 | 139 | 251 | 175 | 39.8 | 3.5x |
| Q38 | 446 | 435 | 700 | 225 | 1.9x |
| Q39 | 126 | 584 | 260 | 40.6 | 3.1x |
| Q40 | 89 | 95 | 118 | 18.1 | 4.9x |
| Q41 | 13 | 20 | 25 | 7.7 | 1.7x |
| Q42 | 212 | 176 | 144 | 63.9 | 2.3x |
| Q43 | 245 | 228 | 170 | 68.6 | 2.5x |
| Q44 | 744 | 489 | 323 | 152 | 2.1x |
| Q45 | 121 | 315 | 76 | 53.7 | 1.4x |
| Q46 | 371 | 441 | 224 | 141 | 1.6x |
| Q47 | 640 | 3,992 | 2,227 | 190 | 3.4x |
| Q48 | 353 | 525 | 313 | 91.4 | 3.4x |
| Q49 | 512 | 680 | 422 | 145 | 2.9x |
| Q50 | 400 | 818 | 73,041 | 138 | 2.9x |
| Q51 | 1,890 | 1,651 | 1,100 | 312 | 3.5x |
| Q52 | 214 | 175 | 144 | 64.5 | 2.2x |
| Q53 | 258 | 284 | 180 | 82.2 | 2.2x |
| Q54 | 269 | 355 | 181 | 76.3 | 2.4x |
| Q55 | 214 | 176 | 143 | 63.8 | 2.2x |
| Q56 | 453 | 310 | 251 | 118 | 2.1x |
| Q57 | 259 | 1,158 | 1,116 | 91.2 | 2.8x |
| Q58 | 376 | 863 | 234 | 132 | 1.8x |
| Q59 | 537 | 1,291 | 503 | 637 | 0.8x |
| Q60 | 508 | 322 | 286 | 138 | 2.1x |
| Q61 | 596 | 663 | 395 | 185 | 2.1x |
| Q62 | 81 | 132 | 90 | 26.3 | 3.1x |
| Q63 | 259 | 284 | 178 | 81.1 | 2.2x |
| Q64 | 849 | 5,128 | 946 | 239 | 3.5x |
| Q65 | 968 | 1,189 | 783 | 280 | 2.8x |
| Q66 | 196 | 545 | 209 | 50.4 | 3.9x |
| Q67 | 3,544 | 24,795 | 32,568 | 1,200 | 3.0x |
| Q68 | 382 | 478 | 232 | 128 | 1.8x |
| Q69 | 293 | 208 | 214 | 70.5 | 3.0x |
| Q70 | 414 | 498 | 324 | 114 | 2.8x |
| Q71 | 368 | 281 | 260 | 115 | 2.3x |
| Q72 | 716 | timeout | 10,510 | 372 | 1.9x |
| Q73 | 206 | 248 | 131 | 65.7 | 2.0x |
| Q74 | 493 | 2,389 | 569 | 232 | 2.1x |
| Q75 | 773 | 1,642 | 1,434 | 304 | 2.5x |
| Q76 | 503 | 431 | 303 | 554 | 0.5x |
| Q77 | 382 | 338 | 213 | 79.5 | 2.7x |
| Q78 | 1,900 | 2,891 | 2,220 | 870 | 2.2x |
| Q79 | 400 | 447 | 242 | 126 | 1.9x |
| Q80 | 535 | 1,774 | 511 | 166 | 3.1x |
| Q81 | 132 | 124 | 108 | 54.4 | 2.0x |
| Q82 | 197 | 263 | 230 | 61.1 | 3.2x |
| Q83 | 52 | 107 | 71 | 45.2 | 1.2x |
| Q84 | 33 | 37 | 189 | 20.8 | 1.6x |
| Q85 | 136 | 185 | 132 | 60 | 2.2x |
| Q86 | 90 | 90 | 81 | 43.7 | 1.9x |
| Q87 | 502 | 515 | 745 | 1,600 | 0.3x |
| Q88 | 1,392 | 1,145 | 694 | 333 | 2.1x |
| Q89 | 275 | 331 | 203 | 90.5 | 2.2x |
| Q90 | 96 | 67 | 58 | 22.5 | 2.6x |
| Q91 | 24 | 35 | 32 | 13.3 | 1.8x |
| Q92 | 121 | 109 | 80 | 31.5 | 2.5x |
| Q93 | 387 | 914 | 1,674 | 108 | 3.6x |
| Q94 | 119 | 109 | 82 | 37.6 | 2.2x |
| Q95 | 554 | 793 | 3,356 | 6,200 | 0.1x |
| Q96 | 167 | 167 | 83 | 39.8 | 2.1x |
| Q97 | 616 | 613 | 675 | 290 | 2.1x |
| Q98 | 256 | 685 | 156 | 84 | 1.9x |
| Q99 | 120 | 374 | 203 | 36.5 | 3.3x |

### Join Order Benchmark, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| 1a | 10 | 15 | 18 | 4.7 | 2.1x |
| 1b | 20 | 19 | 21 | 3.9 | 4.9x |
| 1c | 15 | 11 | 17 | 4.2 | 2.6x |
| 1d | 17 | 15 | 21 | 4 | 3.8x |
| 2a | 15 | 17 | 20 | 8.3 | 1.8x |
| 2b | 14 | 16 | 19 | 8.1 | 1.7x |
| 2c | 10 | 7 | 16 | 4.4 | 1.6x |
| 2d | 18 | 24 | 29 | 9.5 | 1.9x |
| 3a | 103 | 83 | 73 | 48.1 | 1.5x |
| 3b | 92 | 82 | 71 | 49 | 1.4x |
| 3c | 98 | 83 | 73 | 51.9 | 1.4x |
| 4a | 19 | 20 | 23 | 9 | 2.1x |
| 4b | 12 | 17 | 18 | 7.9 | 1.5x |
| 4c | 24 | 21 | 24 | 9.9 | 2.1x |
| 5a | 91 | 5 | 72 | 2.6 | 1.9x |
| 5b | 73 | 6 | 13 | 4.3 | 1.4x |
| 5c | 88 | 83 | 73 | 48.7 | 1.5x |
| 6a | 25 | 34 | 23 | 10.7 | 2.1x |
| 6b | 21 | 33 | 25 | 11.7 | 1.8x |
| 6c | 19 | 31 | 23 | 10.6 | 1.8x |
| 6d | 29 | 37 | 27 | 12.3 | 2.2x |
| 6e | 26 | 35 | 23 | 10.8 | 2.1x |
| 6f | 53 | 176 | 51 | 19.6 | 2.6x |
| 7a | 35 | 46 | 39 | 14.7 | 2.4x |
| 7b | 36 | 36 | 36 | 11 | 3.3x |
| 7c | 117 | 74 | 68 | 29.5 | 2.3x |
| 8a | 28 | 35 | 50 | 15.2 | 1.8x |
| 8b | 28 | 38 | 35 | 12.7 | 2.2x |
| 8c | 72 | 160 | 116 | 20.2 | 3.6x |
| 8d | 48 | 43 | 68 | 16.9 | 2.5x |
| 9a | 46 | 61 | 73 | 20.5 | 2.2x |
| 9b | 40 | 219 | 67 | 18.9 | 2.1x |
| 9c | 38 | 67 | 58 | 21.9 | 1.7x |
| 9d | 90 | 70 | 69 | 25.4 | 2.7x |
| 10a | 25 | 46 | 53 | 12.5 | 2.0x |
| 10b | 23 | 29 | 51 | 8.9 | 2.6x |
| 10c | 46 | 53 | 59 | 16.3 | 2.8x |
| 11a | 18 | 27 | 35 | 8.6 | 2.1x |
| 11b | 16 | 22 | 35 | 8.3 | 1.9x |
| 11c | 22 | 27 | 34 | 8 | 2.8x |
| 11d | 29 | 49 | 35 | 8.8 | 3.3x |
| 12a | 21 | 39 | 88 | 12.1 | 1.7x |
| 12b | 12 | 62 | 34 | 8.4 | 1.4x |
| 12c | 28 | 36 | 91 | 13.6 | 2.1x |
| 13a | 32 | 38 | 76 | 12.5 | 2.6x |
| 13b | 23 | 41 | 41 | 11.7 | 2.0x |
| 13c | 19 | 39 | 61 | 10.6 | 1.8x |
| 13d | 32 | 40 | 46 | 14.1 | 2.3x |
| 14a | 22 | 40 | 80 | 10.6 | 2.1x |
| 14b | 20 | 43 | 86 | 10.6 | 1.9x |
| 14c | 27 | 43 | 88 | 12.8 | 2.1x |
| 15a | 34 | 73 | 88 | 15.3 | 2.2x |
| 15b | 31 | 71 | 87 | 13.4 | 2.3x |
| 15c | 40 | 98 | 87 | 15.3 | 2.6x |
| 15d | 41 | 48 | 40 | 15.2 | 2.6x |
| 16a | 31 | 2,780 | 61 | 16.4 | 1.9x |
| 16b | 60 | 2,875 | 75 | 24.7 | 2.4x |
| 16c | 51 | 2,814 | 132 | 20.5 | 2.5x |
| 16d | 47 | 2,822 | 64 | 20.2 | 2.3x |
| 17a | 28 | 967 | 46 | 17.3 | 1.6x |
| 17b | 27 | 819 | 36 | 15.7 | 1.7x |
| 17c | 27 | 817 | 30 | 15.8 | 1.7x |
| 17d | 32 | 1,220 | 34 | 18.5 | 1.7x |
| 17e | 45 | 1,455 | 59 | 17.7 | 2.5x |
| 17f | 36 | 1,193 | 46 | 18.6 | 1.9x |
| 18a | 31 | 70 | 33 | 16.1 | 1.9x |
| 18b | 27 | 58 | 89 | 14 | 1.9x |
| 18c | 36 | 59 | 91 | 17.7 | 2.0x |
| 19a | 56 | 110 | 90 | 23.1 | 2.4x |
| 19b | 36 | 113 | 99 | 16.2 | 2.2x |
| 19c | 50 | 121 | 101 | 22.8 | 2.2x |
| 19d | 86 | 115 | 100 | 25.9 | 3.3x |
| 20a | 44 | 45 | 61 | 18.7 | 2.4x |
| 20b | 44 | 37 | 43 | 17.5 | 2.1x |
| 20c | 44 | 51 | 74 | 22.3 | 2.0x |
| 21a | 88 | 97 | 89 | 34.5 | 2.6x |
| 21b | 86 | 97 | 84 | 33.4 | 2.5x |
| 21c | 76 | 101 | 91 | 34.7 | 2.2x |
| 22a | 48 | 54 | 105 | 18.3 | 2.6x |
| 22b | 39 | 53 | 107 | 18.2 | 2.1x |
| 22c | 72 | 62 | 108 | 20 | 3.1x |
| 22d | 60 | 64 | 123 | 17.7 | 3.4x |
| 23a | 32 | 88 | 85 | 13.6 | 2.4x |
| 23b | 30 | 63 | 90 | 14.3 | 2.1x |
| 23c | 34 | 88 | 91 | 14.1 | 2.4x |
| 24a | 48 | 170 | 90 | 25 | 1.9x |
| 24b | 36 | 124 | 104 | 21.5 | 1.7x |
| 25a | 40 | 72 | 98 | 23.6 | 1.7x |
| 25b | 33 | 69 | 106 | 17.4 | 1.9x |
| 25c | 45 | 77 | 103 | 23.4 | 1.9x |
| 26a | 52 | 75 | 86 | 24.3 | 2.1x |
| 26b | 43 | 68 | 74 | 21.2 | 2.0x |
| 26c | 56 | 75 | 81 | 22.4 | 2.5x |
| 27a | 82 | 101 | 98 | 34.2 | 2.4x |
| 27b | 89 | 100 | 103 | 33.4 | 2.7x |
| 27c | 88 | 100 | 100 | 34.4 | 2.6x |
| 28a | 56 | 58 | 115 | 18.8 | 3.0x |
| 28b | 35 | 43 | 112 | 17.6 | 2.0x |
| 28c | 49 | 55 | 110 | 19.8 | 2.5x |
| 29a | 37 | 111 | 107 | 28.5 | 1.3x |
| 29b | 39 | 93 | 136 | 32.4 | 1.2x |
| 29c | 49 | 138 | 111 | 25.6 | 1.9x |
| 30a | 36 | 56 | 110 | 21.9 | 1.6x |
| 30b | 29 | 55 | 116 | 20.1 | 1.4x |
| 30c | 38 | 66 | 111 | 24.8 | 1.5x |
| 31a | 44 | 82 | 113 | 24.9 | 1.8x |
| 31b | 39 | 57 | 116 | 24.8 | 1.6x |
| 31c | 46 | 87 | 123 | 23.3 | 2.0x |
| 32a | 12 | 6 | 30 | 1.7 | 3.5x |
| 32b | 16 | 17 | 34 | 8.5 | 1.9x |
| 33a | 23 | 41 | 56 | 16.3 | 1.4x |
| 33b | 27 | 39 | 51 | 15.6 | 1.7x |
| 33c | 24 | 52 | 90 | 18 | 1.3x |

<!-- Until here -->

## Are the results right?

`run.py --check` runs every query once more at the same size, and compares all results with DuckDB's. **All that our engine returned were right:**

- **265 of our 275 results are the same,** up to a difference of one in a million for floats.
- **Nine of ClickBench only differ in which rows they return,** because several tie at the `LIMIT`, or because there's no order. All of these rows are in DuckDB's complete result, too.
- **In Q49 of TPC-DS, our ranks are exact, and 30 of DuckDB's 100 rows have one that's slightly off.** Its ratios are rounded floats, so equal ones can get different ranks. We calculated them with fractions to be sure.
- **DataFusion** differs in ten queries, and **ClickHouse** in 23. We only looked at some of these. In ClickBench, most are ties as well. ClickHouse also cuts off digits when it divides decimals, counts the length of texts in bytes, and its average in Q4 of ClickBench overflows.

## How it's measured

- **All engines run through their own command-line tool,** with the same SQL over the same files. The tables are views of these files, so nothing is imported first. ClickHouse and DuckDB are often used with their own formats, where they can be faster.
- **Each query runs once in a new process, and then again in a second one,** where the first runs don't count: at least one, and at least 0.1 s of them. Then the best of 9 runs counts, or of 3 if the first run took longer than a second. The raw file also has the median.
- **The files are in memory,** so this doesn't measure the disk. Results are calculated completely, but not printed.
- **The limits** are 120 s for one run of a query, and 105 GB of memory for each engine. Everything else is left at its default. For us, that means that groups, sorts and joins may take half of the machine's memory.
- **ClickHouse gets settings for standard SQL,** for example so that a `LEFT JOIN` fills in nulls and not zeros. They're in `run.py`. Six queries are also written differently for it, without changing what they mean: Q19 and Q43 of ClickBench, and Q47, Q49, Q57 and Q75 of TPC-DS.
- **Exactness:** DuckDB, DataFusion and ClickHouse print whole milliseconds, so times below about 10 ms are less certain.

## Running it again

On Ubuntu for ARM64, with 128 GB of memory and 300 GB of disk:

```sh
scripts/linux_setup.sh                                  # compiles DuckDB and DataFusion, and downloads ClickHouse. Skip its data with DATA_FOR=none
cargo build --release -p cli
SCALE=100 HITS=100 scripts/standard/data.sh             # makes the data, about 10 minutes
scripts/standard/run.py --scale 100 --hits 100 --memory 105
scripts/standard/run.py --scale 100 --hits 100 --memory 105 --only clickbench --cores 16
scripts/standard/run.py --scale 100 --hits 100 --memory 105 --check      # compares the results of all engines with DuckDB's
cp local/standard.tsv docs/benchmarks-large.tsv
scripts/standard/report.py docs/benchmarks-large.tsv docs/benchmarks-large.md
```

If it's stopped, it goes on where it was. For a quick try, leave out `--scale` and `--hits`, and make the data without `SCALE` and `HITS`. For new versions, delete `local/standard.tsv` first, or only the lines of one engine.

From Kuba's laptop, `local/aws/large.sh start` starts the machine, which still has the data and the engines. `push` copies the code, `ssh` runs a command, and `stop` stops it again.

The raw times are in [benchmarks-large.tsv](benchmarks-large.tsv): the benchmark, the number of cores, the query, the engine, the best and the median time in ms, how many runs count, and an error if there was one.
