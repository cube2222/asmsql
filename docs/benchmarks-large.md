# Benchmarks at a larger size, with ClickHouse

How fast we are on a machine with 32 cores, compared with DuckDB, DataFusion and ClickHouse, over Parquet files of up to 34 GB. The results at smaller sizes are in [benchmarks.md](benchmarks.md) and, for the MacBook Air, in [benchmarks-m4.md](benchmarks-m4.md).

| | |
|---|---|
| **Measured on** | 2026-12-29. The other engines on 2026-12-28, on the same machine. A sample of 17 queries still took the same time in them, within 0.5% on average |
| **Our version** | [`41163dcf`](https://github.com/cube2222/asmsql/commit/41163dcf) |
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

The results for TPC-H and TPC-DS are derived from these two benchmarks, and aren't comparable to published TPC-H and TPC-DS results: we only run their queries, and not the complete benchmarks as the TPC specifies them.

## Results

**We're faster than all three others in 273 of 277 queries,** and 2.1x as fast as the fastest of them on average. In TPC-H, TPC-DS and the Join Order Benchmark, that's every query.

- **ClickHouse is faster in Q5 and Q16 of ClickBench,** which make a group for each user. It doesn't answer Q5 from a cache: without its caches, it's as fast.
- **DataFusion is faster in Q7 of ClickBench,** with 1 ms against 1.6.
- **Two queries take the others longer than 120 s,** and both are known for it:
  - **TPC-H Q5 in ClickHouse.** With Parquet files, it doesn't know enough about the columns to find a good order for the joins. In its own tables, it does: with statistics, [the same query took 2.7 s instead of 3,904](https://clickhouse.com/blog/clickhouse-fast-joins), as ClickHouse measured itself at the same scale factor.
  - **TPC-DS Q72 in DataFusion,** which is an [open issue](https://github.com/apache/datafusion/issues/17494). One of its joins makes billions of pairs, of which few are left.

**Compared with the run on 2026-12-28,** with `13832b0b`:

| | `13832b0b` | `41163dcf` |
|---|---|---|
| TPC-H, Q1 | error, decimals only had 64 bits | 242 |
| TPC-H, Q21 | longer than 120 s | 672 |
| TPC-DS, Q95 | 6,200 | 316 |
| TPC-DS, Q87 | 1,600 | 317 |
| TPC-DS, Q59 | 637 | 225 |
| TPC-DS, Q76 | 554 | 152 |

**But some queries got slower,** which we measured again with both versions in turns:

| | `13832b0b` | `41163dcf` | |
|---|---|---|---|
| ClickBench, Q32 | 43 | 71 | 65% longer |
| TPC-DS, Q72 | 376 | 483 | 29% |
| TPC-DS, Q11 | 299 | 346 | 16% |
| TPC-DS, Q39 | 41 | 46 | 14% |
| ClickBench, Q5 and Q16 | 40, 41 | 45, 47 | 11 and 14% |
| Join Order Benchmark | | | 7% on average |

We don't know why yet.

<!-- Everything from here is written by scripts/standard/report.py -->

Added up over all queries. If an engine doesn't finish some of them, it has no total, and there's a second row without these queries:

| Queries | DuckDB | DataFusion | ClickHouse | Ours |
| --- | --- | --- | --- | --- |
| ClickBench, all 43 | 8.14 s | 9.86 s | 4.67 s | 2.54 s |
| TPC-H, all 22 | 16.81 s | 32.96 s | - | 6.03 s |
| TPC-H, without Q5 | 15.94 s | 31.20 s | 20.48 s | 5.65 s |
| TPC-DS, all 99 | 46.56 s | - | 166.77 s | 15.80 s |
| TPC-DS, without Q72 | 45.84 s | 103.63 s | 156.26 s | 15.31 s |
| Join Order Benchmark, all 113 | 4.64 s | 24.08 s | 7.77 s | 2.16 s |

How many times as fast we are, as a geometric average over each query that both can run, and in how many queries we're faster or slower than the fastest of the others:

|  | Against DuckDB | Against DataFusion | Against ClickHouse | Against the fastest one | Faster | Same | Slower | We have no result |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ClickBench | 3.5x | 3.3x | 2.2x | 1.8x | 39 | 1 | 3 | 0 |
| TPC-H | 2.7x | 4.4x | 3.1x | 2.4x | 22 | 0 | 0 | 0 |
| TPC-DS | 3.0x | 4.5x | 3.4x | 2.4x | 99 | 0 | 0 | 0 |
| Join Order Benchmark | 2.1x | 4.0x | 3.6x | 2.0x | 113 | 0 | 0 | 0 |
| **All** | 2.7x | 4.1x | 3.2x | 2.1x | 273 | 1 | 3 | 0 |

### Queries without a time

| Query | Engine | Why |
| --- | --- | --- |
| TPC-H, Q5 | ClickHouse | timeout: longer than 120 s |
| TPC-DS, Q72 | DataFusion | timeout: longer than 120 s |

### Where we're slower than the fastest one

| Query | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| ClickBench, Q5 | 82 | 119 | 27 | 45.9 | 0.59x |
| ClickBench, Q7 | 15 | 1 | 6 | 1.6 | 0.62x |
| ClickBench, Q16 | 107 | 139 | 38 | 45.2 | 0.84x |

### What has changed since

**Why we were slower in some queries,** in ms on 32 cores, with `41163dcf`:

| | DuckDB | DataFusion | ClickHouse | Ours | Why |
|---|---|---|---|---|---|
| ClickBench Q18 | 210 | 298 | 15 | 81 | All groups were made, although only 10 are needed. Now rows of others are [skipped](architecture/grouping-and-sorting.md), also for `GROUP BY day ORDER BY day DESC LIMIT 7` |
| TPC-DS Q87 | 502 | 515 | 745 | 1,600 | The result of a grouping was grouped again, and both used the same hashes. Fixed |
| TPC-DS Q76 | 503 | 431 | 303 | 554 | All threads took a lock for each batch, to look up a kernel. Fixed |
| ClickBench Q5 and Q16 | 82, 107 | 119, 139 | 27, 38 | 40, 41 | From 16 cores on, more of them hardly help. No lock is in the way: writing rows to partitions just [takes longer](workdocs/many-cores-profile.md), probably because of the memory. Small pages aren't the reason: on this machine, 474 of 477 MB of a grouping are in pages of 2 MB already. Since `41163dcf`, groups take much less memory, which makes both 9% faster. What's left is in step 13 |
| TPC-DS Q59 | 537 | 1,291 | 503 | 637 | If joins formed a cycle, a key was left out and only compared at the end. Fixed |
| ClickBench Q40 | 96 | 106 | 31 | 39 | Only 4 row groups are read, and each of them by a single thread. That goes for all selective queries, so several threads share a row group now. On 8 cores, it takes half the time |

**Slower than on 2026-12-28,** with `41163dcf` instead of `13832b0b`. What the versions in between showed on 8 cores, on 2026-12-30:

| | On 32 cores | On 8 cores | Why |
|---|---|---|---|
| ClickBench Q32 | 65% longer | 5% | The small pieces of partitions in `41163dcf`. Fixed since. Whether that's all of it on 32 cores is open |
| ClickBench Q5 and Q16 | 11, 14% | 4 to 6% | The same |
| TPC-DS Q72 | 29% | 1 to 2% at scale factor 10, on one core | Not known. It's not another plan, and not how row groups are handed out |
| TPC-DS Q11 | 16% | 1 to 2% at scale factor 10, on one core | Not known |
| Join Order Benchmark | 7% | 4%, but not in CPU time | Since threads can share a row group (`6481787f`), those with nothing to do waited until the end of each step. That was about 1.4%, and is fixed. Starting the program takes 0.3 to 0.5 ms longer, because it has grown. For the rest, there's no single cause |

**To measure the next time that the large machine runs:** Q72 and Q11 at scale factor 100, in turns with `13832b0b`, `76afffce`, `08f2ed4c`, `6481787f`, `e84cca5e`, `41163dcf` and `235fdd31`. These programs are in `local/experiments/large-machine/`, built for Graviton5. If one of them stands out, then `PERF=1 scripts/scaling.py` for that one and the one before.

**What failed or was far too slow in the first run,** and has been fixed since: TPC-H Q21 took over 120 s and TPC-DS Q95 6.2, because joins copied a list with a number for each stored key, again for each batch of rows. Now it's 0.67 and 0.36 s, both faster than all others. TPC-H Q1 failed, and Q11 from scale factor 5 on, because decimals only had 64 bits. `scripts/growth.py` compares scale factor 1 and 5, and finds nothing else that fails or gets far too slow.

### With fewer cores

ClickBench on the same machine, with only some of its cores. In brackets is how many times as fast that is as with the number before it, as a geometric average:

|  | 8 cores | 16 cores | 32 cores |
| --- | --- | --- | --- |
| DuckDB | 24.45 s | 13.34 s (1.64x) | 8.14 s (1.45x) |
| DataFusion | 23.12 s | 13.62 s (1.52x) | 9.86 s (1.28x) |
| ClickHouse | 9.77 s | 6.11 s (1.47x) | 4.67 s (1.27x) |
| Ours | 5.95 s | 3.48 s (1.48x) | 2.54 s (1.26x) |

### ClickBench, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 10 | 1 | 8 | 0.5 | 1.8x |
| Q2 | 11 | 6 | 7 | 2.4 | 2.5x |
| Q3 | 20 | 15 | 12 | 4.9 | 2.4x |
| Q4 | 22 | 15 | 19 | 4.8 | 3.1x |
| Q5 | 82 | 119 | 27 | 45.9 | 0.6x |
| Q6 | 121 | 128 | 65 | 55.9 | 1.2x |
| Q7 | 15 | 1 | 6 | 1.6 | 0.6x |
| Q8 | 12 | 7 | 7 | 2.8 | 2.5x |
| Q9 | 108 | 148 | 98 | 50.2 | 2.0x |
| Q10 | 143 | 205 | 117 | 85.8 | 1.4x |
| Q11 | 33 | 34 | 24 | 14.1 | 1.7x |
| Q12 | 36 | 38 | 26 | 16 | 1.6x |
| Q13 | 124 | 142 | 95 | 53.5 | 1.8x |
| Q14 | 201 | 221 | 115 | 96 | 1.2x |
| Q15 | 132 | 150 | 97 | 61.3 | 1.6x |
| Q16 | 107 | 139 | 38 | 45.2 | 0.8x |
| Q17 | 266 | 305 | 143 | 133 | 1.1x |
| Q18 | 210 | 298 | 15 | 4.2 | 3.6x |
| Q19 | 466 | 642 | 218 | 209 | 1.0x |
| Q20 | 14 | 14 | 10 | 3.9 | 2.6x |
| Q21 | 273 | 257 | 160 | 78.2 | 2.0x |
| Q22 | 227 | 257 | 180 | 89.5 | 2.0x |
| Q23 | 395 | 541 | 261 | 131 | 2.0x |
| Q24 | 159 | 1,908 | 59 | 54.5 | 1.1x |
| Q25 | 38 | 29 | 16 | 10.5 | 1.5x |
| Q26 | 66 | 49 | 79 | 20.9 | 2.3x |
| Q27 | 38 | 30 | 16 | 11.6 | 1.4x |
| Q28 | 292 | 312 | 249 | 97.4 | 2.6x |
| Q29 | 2,132 | 1,021 | 529 | 198 | 2.7x |
| Q30 | 22 | 19 | 463 | 5.7 | 3.3x |
| Q31 | 131 | 141 | 93 | 42.6 | 2.2x |
| Q32 | 173 | 167 | 122 | 70.8 | 1.7x |
| Q33 | 529 | 591 | 246 | 142 | 1.7x |
| Q34 | 598 | 770 | 421 | 308 | 1.4x |
| Q35 | 600 | 765 | 433 | 307 | 1.4x |
| Q36 | 87 | 121 | 77 | 31.1 | 2.5x |
| Q37 | 48 | 53 | 25 | 10.3 | 2.4x |
| Q38 | 44 | 29 | 20 | 4.7 | 4.3x |
| Q39 | 22 | 34 | 19 | 6.2 | 3.1x |
| Q40 | 96 | 106 | 31 | 19.8 | 1.6x |
| Q41 | 12 | 11 | 11 | 4.2 | 2.6x |
| Q42 | 12 | 11 | 10 | 3.8 | 2.6x |
| Q43 | 14 | 11 | 8 | 3.6 | 2.2x |

### TPC-H, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 628 | 1,083 | 1,248 | 242 | 2.6x |
| Q2 | 172 | 392 | 173 | 97.7 | 1.8x |
| Q3 | 809 | 967 | 1,096 | 256 | 3.2x |
| Q4 | 494 | 385 | 354 | 192 | 1.8x |
| Q5 | 869 | 1,760 | timeout | 378 | 2.3x |
| Q6 | 350 | 289 | 266 | 88.7 | 3.0x |
| Q7 | 822 | 3,139 | 1,560 | 354 | 2.3x |
| Q8 | 1,035 | 1,111 | 701 | 433 | 1.6x |
| Q9 | 1,855 | 3,004 | 1,701 | 634 | 2.7x |
| Q10 | 877 | 1,354 | 953 | 367 | 2.4x |
| Q11 | 149 | 388 | 589 | 68.9 | 2.2x |
| Q12 | 458 | 446 | 633 | 210 | 2.1x |
| Q13 | 1,259 | 1,430 | 1,624 | 440 | 2.9x |
| Q14 | 595 | 629 | 409 | 174 | 2.4x |
| Q15 | 555 | 1,165 | 731 | 161 | 3.5x |
| Q16 | 191 | 227 | 189 | 79.6 | 2.4x |
| Q17 | 882 | 3,532 | 533 | 301 | 1.8x |
| Q18 | 1,512 | 4,810 | 1,714 | 372 | 4.1x |
| Q19 | 566 | 871 | 646 | 162 | 3.5x |
| Q20 | 675 | 1,210 | 642 | 247 | 2.6x |
| Q21 | 1,836 | 4,583 | 4,532 | 672 | 2.7x |
| Q22 | 217 | 183 | 182 | 102 | 1.8x |

### TPC-DS, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 74 | 129 | 96 | 37.2 | 2.0x |
| Q2 | 244 | 383 | 191 | 97.2 | 2.0x |
| Q3 | 213 | 214 | 148 | 67.9 | 2.2x |
| Q4 | 909 | 6,124 | 1,785 | 499 | 1.8x |
| Q5 | 490 | 449 | 466 | 202 | 2.2x |
| Q6 | 306 | 537 | 164 | 80.7 | 2.0x |
| Q7 | 379 | 419 | 239 | 130 | 1.8x |
| Q8 | 203 | 184 | 126 | 54 | 2.3x |
| Q9 | 2,054 | 976 | 1,091 | 271 | 3.6x |
| Q10 | 304 | 208 | 193 | 70 | 2.8x |
| Q11 | 564 | 4,358 | 821 | 344 | 1.6x |
| Q12 | 88 | 186 | 56 | 39 | 1.4x |
| Q13 | 402 | 553 | 323 | 104 | 3.1x |
| Q14 | 2,008 | 3,148 | 3,575 | 552 | 3.6x |
| Q15 | 87 | 85 | 270 | 33.9 | 2.5x |
| Q16 | 154 | 208 | 97 | 19.8 | 4.9x |
| Q17 | 482 | 1,090 | 634 | 159 | 3.0x |
| Q18 | 163 | 224 | 495 | 59.2 | 2.8x |
| Q19 | 286 | 269 | 204 | 92.2 | 2.2x |
| Q20 | 93 | 91 | 65 | 21.7 | 3.0x |
| Q21 | 43 | 203 | 133 | 15.7 | 2.7x |
| Q22 | 328 | 550 | 900 | 275 | 1.2x |
| Q23 | 2,903 | 6,629 | 5,162 | 1,200 | 2.4x |
| Q24 | 430 | 1,711 | 986 | 158 | 2.7x |
| Q25 | 435 | 1,196 | 551 | 144 | 3.0x |
| Q26 | 123 | 153 | 125 | 34.9 | 3.5x |
| Q27 | 321 | 1,234 | 652 | 127 | 2.5x |
| Q28 | 1,385 | 998 | 982 | 320 | 3.1x |
| Q29 | 527 | 1,332 | 639 | 166 | 3.2x |
| Q30 | 60 | 102 | 103 | 37.5 | 1.6x |
| Q31 | 368 | 764 | 472 | 109 | 3.4x |
| Q32 | 130 | 100 | 115 | 10.7 | 9.3x |
| Q33 | 449 | 301 | 256 | 120 | 2.1x |
| Q34 | 222 | 235 | 142 | 76.1 | 1.9x |
| Q35 | 402 | 401 | 349 | 111 | 3.1x |
| Q36 | 414 | 1,230 | 624 | 106 | 3.9x |
| Q37 | 139 | 251 | 175 | 41.5 | 3.3x |
| Q38 | 446 | 435 | 700 | 217 | 2.0x |
| Q39 | 126 | 584 | 260 | 47.1 | 2.7x |
| Q40 | 89 | 95 | 118 | 18.1 | 4.9x |
| Q41 | 13 | 20 | 25 | 7.7 | 1.7x |
| Q42 | 212 | 176 | 144 | 64.6 | 2.2x |
| Q43 | 245 | 228 | 170 | 70.4 | 2.4x |
| Q44 | 744 | 489 | 323 | 161 | 2.0x |
| Q45 | 121 | 315 | 76 | 55.3 | 1.4x |
| Q46 | 371 | 441 | 224 | 143 | 1.6x |
| Q47 | 640 | 3,992 | 2,227 | 199 | 3.2x |
| Q48 | 353 | 525 | 313 | 93.7 | 3.3x |
| Q49 | 512 | 680 | 422 | 137 | 3.1x |
| Q50 | 400 | 818 | 73,041 | 139 | 2.9x |
| Q51 | 1,890 | 1,651 | 1,100 | 314 | 3.5x |
| Q52 | 214 | 175 | 144 | 65.6 | 2.2x |
| Q53 | 258 | 284 | 180 | 83.8 | 2.1x |
| Q54 | 269 | 355 | 181 | 78.4 | 2.3x |
| Q55 | 214 | 176 | 143 | 63.8 | 2.2x |
| Q56 | 453 | 310 | 251 | 122 | 2.1x |
| Q57 | 259 | 1,158 | 1,116 | 95.8 | 2.7x |
| Q58 | 376 | 863 | 234 | 147 | 1.6x |
| Q59 | 537 | 1,291 | 503 | 225 | 2.2x |
| Q60 | 508 | 322 | 286 | 140 | 2.0x |
| Q61 | 596 | 663 | 395 | 189 | 2.1x |
| Q62 | 81 | 132 | 90 | 27.3 | 3.0x |
| Q63 | 259 | 284 | 178 | 82 | 2.2x |
| Q64 | 849 | 5,128 | 946 | 248 | 3.4x |
| Q65 | 968 | 1,189 | 783 | 290 | 2.7x |
| Q66 | 196 | 545 | 209 | 53.6 | 3.7x |
| Q67 | 3,544 | 24,795 | 32,568 | 1,200 | 3.0x |
| Q68 | 382 | 478 | 232 | 131 | 1.8x |
| Q69 | 293 | 208 | 214 | 70.9 | 2.9x |
| Q70 | 414 | 498 | 324 | 115 | 2.8x |
| Q71 | 368 | 281 | 260 | 116 | 2.2x |
| Q72 | 716 | timeout | 10,510 | 485 | 1.5x |
| Q73 | 206 | 248 | 131 | 67.4 | 1.9x |
| Q74 | 493 | 2,389 | 569 | 249 | 2.0x |
| Q75 | 773 | 1,642 | 1,434 | 320 | 2.4x |
| Q76 | 503 | 431 | 303 | 152 | 2.0x |
| Q77 | 382 | 338 | 213 | 81.8 | 2.6x |
| Q78 | 1,900 | 2,891 | 2,220 | 910 | 2.1x |
| Q79 | 400 | 447 | 242 | 141 | 1.7x |
| Q80 | 535 | 1,774 | 511 | 172 | 3.0x |
| Q81 | 132 | 124 | 108 | 48.1 | 2.2x |
| Q82 | 197 | 263 | 230 | 62.8 | 3.1x |
| Q83 | 52 | 107 | 71 | 46.6 | 1.1x |
| Q84 | 33 | 37 | 189 | 20.3 | 1.6x |
| Q85 | 136 | 185 | 132 | 65.2 | 2.0x |
| Q86 | 90 | 90 | 81 | 50.2 | 1.6x |
| Q87 | 502 | 515 | 745 | 317 | 1.6x |
| Q88 | 1,392 | 1,145 | 694 | 340 | 2.0x |
| Q89 | 275 | 331 | 203 | 91.5 | 2.2x |
| Q90 | 96 | 67 | 58 | 23.5 | 2.5x |
| Q91 | 24 | 35 | 32 | 14.2 | 1.7x |
| Q92 | 121 | 109 | 80 | 33.3 | 2.4x |
| Q93 | 387 | 914 | 1,674 | 110 | 3.5x |
| Q94 | 119 | 109 | 82 | 37.7 | 2.2x |
| Q95 | 554 | 793 | 3,356 | 316 | 1.8x |
| Q96 | 167 | 167 | 83 | 41 | 2.0x |
| Q97 | 616 | 613 | 675 | 282 | 2.2x |
| Q98 | 256 | 685 | 156 | 86.3 | 1.8x |
| Q99 | 120 | 374 | 203 | 37.3 | 3.2x |

### Join Order Benchmark, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| 1a | 10 | 15 | 18 | 5.1 | 2.0x |
| 1b | 20 | 19 | 21 | 4.2 | 4.5x |
| 1c | 15 | 11 | 17 | 4.5 | 2.4x |
| 1d | 17 | 15 | 21 | 4.2 | 3.6x |
| 2a | 15 | 17 | 20 | 9.3 | 1.6x |
| 2b | 14 | 16 | 19 | 9.3 | 1.5x |
| 2c | 10 | 7 | 16 | 4.7 | 1.5x |
| 2d | 18 | 24 | 29 | 10.4 | 1.7x |
| 3a | 103 | 83 | 73 | 51.9 | 1.4x |
| 3b | 92 | 82 | 71 | 51.4 | 1.4x |
| 3c | 98 | 83 | 73 | 52.8 | 1.4x |
| 4a | 19 | 20 | 23 | 9.9 | 1.9x |
| 4b | 12 | 17 | 18 | 8.7 | 1.4x |
| 4c | 24 | 21 | 24 | 10.7 | 2.0x |
| 5a | 91 | 5 | 72 | 2.9 | 1.7x |
| 5b | 73 | 6 | 13 | 4.6 | 1.3x |
| 5c | 88 | 83 | 73 | 49 | 1.5x |
| 6a | 25 | 34 | 23 | 11.7 | 2.0x |
| 6b | 21 | 33 | 25 | 12.9 | 1.6x |
| 6c | 19 | 31 | 23 | 11.7 | 1.6x |
| 6d | 29 | 37 | 27 | 13.4 | 2.0x |
| 6e | 26 | 35 | 23 | 11.8 | 1.9x |
| 6f | 53 | 176 | 51 | 20.7 | 2.5x |
| 7a | 35 | 46 | 39 | 13.7 | 2.6x |
| 7b | 36 | 36 | 36 | 11.9 | 3.0x |
| 7c | 117 | 74 | 68 | 30.5 | 2.2x |
| 8a | 28 | 35 | 50 | 17.3 | 1.6x |
| 8b | 28 | 38 | 35 | 14.1 | 2.0x |
| 8c | 72 | 160 | 116 | 19.9 | 3.6x |
| 8d | 48 | 43 | 68 | 17.2 | 2.5x |
| 9a | 46 | 61 | 73 | 22.1 | 2.1x |
| 9b | 40 | 219 | 67 | 20.2 | 2.0x |
| 9c | 38 | 67 | 58 | 22.8 | 1.7x |
| 9d | 90 | 70 | 69 | 26 | 2.7x |
| 10a | 25 | 46 | 53 | 13.6 | 1.8x |
| 10b | 23 | 29 | 51 | 9.8 | 2.3x |
| 10c | 46 | 53 | 59 | 17 | 2.7x |
| 11a | 18 | 27 | 35 | 9 | 2.0x |
| 11b | 16 | 22 | 35 | 8.8 | 1.8x |
| 11c | 22 | 27 | 34 | 8.5 | 2.6x |
| 11d | 29 | 49 | 35 | 9.1 | 3.2x |
| 12a | 21 | 39 | 88 | 13.2 | 1.6x |
| 12b | 12 | 62 | 34 | 8.9 | 1.3x |
| 12c | 28 | 36 | 91 | 15.2 | 1.8x |
| 13a | 32 | 38 | 76 | 13.1 | 2.4x |
| 13b | 23 | 41 | 41 | 12.5 | 1.8x |
| 13c | 19 | 39 | 61 | 11.5 | 1.7x |
| 13d | 32 | 40 | 46 | 14.4 | 2.2x |
| 14a | 22 | 40 | 80 | 11.6 | 1.9x |
| 14b | 20 | 43 | 86 | 11.3 | 1.8x |
| 14c | 27 | 43 | 88 | 14.1 | 1.9x |
| 15a | 34 | 73 | 88 | 16.3 | 2.1x |
| 15b | 31 | 71 | 87 | 14.2 | 2.2x |
| 15c | 40 | 98 | 87 | 16.2 | 2.5x |
| 15d | 41 | 48 | 40 | 16.4 | 2.4x |
| 16a | 31 | 2,780 | 61 | 18 | 1.7x |
| 16b | 60 | 2,875 | 75 | 26.2 | 2.3x |
| 16c | 51 | 2,814 | 132 | 22.5 | 2.3x |
| 16d | 47 | 2,822 | 64 | 22.1 | 2.1x |
| 17a | 28 | 967 | 46 | 18.9 | 1.5x |
| 17b | 27 | 819 | 36 | 17.4 | 1.6x |
| 17c | 27 | 817 | 30 | 17.4 | 1.6x |
| 17d | 32 | 1,220 | 34 | 19.3 | 1.7x |
| 17e | 45 | 1,455 | 59 | 19.2 | 2.3x |
| 17f | 36 | 1,193 | 46 | 20.3 | 1.8x |
| 18a | 31 | 70 | 33 | 16.1 | 1.9x |
| 18b | 27 | 58 | 89 | 15.1 | 1.8x |
| 18c | 36 | 59 | 91 | 18.9 | 1.9x |
| 19a | 56 | 110 | 90 | 25 | 2.2x |
| 19b | 36 | 113 | 99 | 19.9 | 1.8x |
| 19c | 50 | 121 | 101 | 25 | 2.0x |
| 19d | 86 | 115 | 100 | 27 | 3.2x |
| 20a | 44 | 45 | 61 | 19.8 | 2.2x |
| 20b | 44 | 37 | 43 | 19.2 | 1.9x |
| 20c | 44 | 51 | 74 | 23.7 | 1.9x |
| 21a | 88 | 97 | 89 | 36.5 | 2.4x |
| 21b | 86 | 97 | 84 | 33.8 | 2.5x |
| 21c | 76 | 101 | 91 | 35.3 | 2.2x |
| 22a | 48 | 54 | 105 | 20.3 | 2.4x |
| 22b | 39 | 53 | 107 | 20.2 | 1.9x |
| 22c | 72 | 62 | 108 | 21.5 | 2.9x |
| 22d | 60 | 64 | 123 | 19.8 | 3.0x |
| 23a | 32 | 88 | 85 | 15 | 2.1x |
| 23b | 30 | 63 | 90 | 15.6 | 1.9x |
| 23c | 34 | 88 | 91 | 15.1 | 2.3x |
| 24a | 48 | 170 | 90 | 27.8 | 1.7x |
| 24b | 36 | 124 | 104 | 25.6 | 1.4x |
| 25a | 40 | 72 | 98 | 22.3 | 1.8x |
| 25b | 33 | 69 | 106 | 17.8 | 1.9x |
| 25c | 45 | 77 | 103 | 24.7 | 1.8x |
| 26a | 52 | 75 | 86 | 26.6 | 2.0x |
| 26b | 43 | 68 | 74 | 23 | 1.9x |
| 26c | 56 | 75 | 81 | 24.4 | 2.3x |
| 27a | 82 | 101 | 98 | 35 | 2.3x |
| 27b | 89 | 100 | 103 | 36.2 | 2.5x |
| 27c | 88 | 100 | 100 | 35.1 | 2.5x |
| 28a | 56 | 58 | 115 | 20.6 | 2.7x |
| 28b | 35 | 43 | 112 | 19.8 | 1.8x |
| 28c | 49 | 55 | 110 | 21.6 | 2.3x |
| 29a | 37 | 111 | 107 | 32.1 | 1.2x |
| 29b | 39 | 93 | 136 | 33 | 1.2x |
| 29c | 49 | 138 | 111 | 31.3 | 1.6x |
| 30a | 36 | 56 | 110 | 23.7 | 1.5x |
| 30b | 29 | 55 | 116 | 20.4 | 1.4x |
| 30c | 38 | 66 | 111 | 25.9 | 1.5x |
| 31a | 44 | 82 | 113 | 23.6 | 1.9x |
| 31b | 39 | 57 | 116 | 23.1 | 1.7x |
| 31c | 46 | 87 | 123 | 25.1 | 1.8x |
| 32a | 12 | 6 | 30 | 1.8 | 3.3x |
| 32b | 16 | 17 | 34 | 9 | 1.8x |
| 33a | 23 | 41 | 56 | 17.8 | 1.3x |
| 33b | 27 | 39 | 51 | 17.1 | 1.6x |
| 33c | 24 | 52 | 90 | 19.5 | 1.2x |

<!-- Until here -->

## Are the results right?

`run.py --check` runs every query once more at the same size, and compares all results with DuckDB's. **All that our engine returned were right:**

- **267 of our 277 results are the same,** up to a difference of one in a million for floats.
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
