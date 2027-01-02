# Benchmarks at a larger size, with ClickHouse

How fast we are on a machine with 32 cores, compared with DuckDB, DataFusion and ClickHouse, over Parquet files of up to 34 GB. The results at smaller sizes are in [benchmarks.md](benchmarks.md) and, for the MacBook Air, in [benchmarks-m4.md](benchmarks-m4.md).

| | |
|---|---|
| **Measured on** | 2027-01-01. The other engines on 2026-12-28, on the same machine. A sample of 17 queries still took the same time in them, within 0.2% on average |
| **Our version** | [`de3199c8`](https://github.com/cube2222/asmsql/commit/de3199c8) |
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

**We're faster than all three others in every query,** 277 of 277, and 2.3x as fast as the fastest of them on average.

- **The closest ones are in ClickBench:** Q17, Q19 and Q24, where ClickHouse only takes 9 to 13% longer, and Q5, where it's 15%.
- **Q7 of ClickBench is too short to compare with DataFusion.** We take 0.77 ms, and DataFusion prints 1 ms, which can be anything from 0.5 to 1.5.
- **Two queries take the others longer than 120 s,** and both are known for it:
  - **TPC-H Q5 in ClickHouse.** With Parquet files, it doesn't know enough about the columns to find a good order for the joins. In its own tables, it does: with statistics, [the same query took 2.7 s instead of 3,904](https://clickhouse.com/blog/clickhouse-fast-joins), as ClickHouse measured itself at the same scale factor.
  - **TPC-DS Q72 in DataFusion,** which is an [open issue](https://github.com/apache/datafusion/issues/17494). One of its joins makes billions of pairs, of which few are left.

### What has changed since

In total, and on average for each query, compared with `41163dcf` on 2026-12-29:

| | `41163dcf` | `de3199c8` | Each query, on average |
|---|---|---|---|
| ClickBench | 2.54 s | 2.40 s | 15% less time |
| TPC-H | 6.03 s | 5.98 s | 2% |
| TPC-DS | 15.80 s | 14.70 s | 8% |
| Join Order Benchmark | 2.16 s | 2.06 s | 5% |

What got faster the most, in ms:

| | `41163dcf` | `de3199c8` |
|---|---|---|
| TPC-DS, Q22 | 275 | 116 |
| ClickBench, Q5 and Q16, where ClickHouse was faster before | 45.9, 45.2 | 23.5, 24.8 |
| ClickBench, Q36 | 31.1 | 18.8 |
| TPC-H, Q1 | 242 | 161 |
| ClickBench, Q32 | 70.8 | 49.7 |
| TPC-DS, Q87 | 317 | 233 |

**What's slower than it once was,** measured with all versions in turns, as the best time in ms. The first version is from 2026-12-28, and the last one from 2027-01-01:

| | `13832b0b` | `76afffce` | `08f2ed4c` | `6481787f` | `e84cca5e` | `41163dcf` | `235fdd31` | `de3199c8` |
|---|---|---|---|---|---|---|---|---|
| TPC-DS Q11 | 297 | 298 | 300 | 302 | 300 | 348 | 346 | 293 |
| TPC-DS Q72 | 372 | 458 | 458 | 466 | 463 | 479 | 478 | 457 |
| TPC-DS Q21 | 14.6 | 15.3 | 15.6 | 15.0 | 14.7 | 15.6 | 14.9 | 17.4 |
| TPC-DS Q62 | 26.2 | 27.4 | 27.7 | 27.4 | 26.8 | 26.6 | 27.0 | 30.5 |
| ClickBench Q32 | 43.1 | 43.6 | 43.6 | 43.5 | 43.7 | 69.5 | 46.7 | 47.8 |

- **Q11 is as fast as before.** It got slower with the smaller pieces of partitions in `41163dcf`, as did Q32 of ClickBench.
- **Q32 is still 11 to 16% slower than before that.** With `235fdd31`, its two rounds were 46.7 and 61.8 ms, so it also varies more.

Why the other three got slower was found out on 2027-01-02, with 8 cores and scale factor 10. With 32 cores, nothing was measured again yet. In ms:

| | Before it got slower | `c9bd3f0f` | Now |
|---|---|---|---|
| Q72, without the filter for `cd_marital_status` | 427 | 476 | 274 |
| Q21 | 14.6 | 16.6 | 14.7 |
| Q62, with ten times as many rows in `web_sales` | 93 | 93 | 93 |

- **Q72 looked at far too many pairs.** For each row of the inventory, it went through all sales of the item, and only then compared the week. That was always the case, but since `5d5659ef`, finding these sales takes twice as long. With a tenth of the data, that only shows without one of the filters, because an item has too few sales otherwise. Now they're [stored by item and week](research/20261228-joins-and-subqueries.md#when-joins-form-a-cycle), so Q72 itself takes 246 instead of 366 ms. The search itself [stays as it is](research/20261228-joins-and-subqueries.md#with-an-inequality).
- **Q21 calculated with 128 bits since `5222c6f9`,** because of `sum(x) * 1.000`. A sum of whole numbers counted as anything that fits into 64 bits. Now it's at most the largest value times the number of rows, which is small enough here.
- **Q62 doesn't group its rows before the joins anymore since `24f573a8`,** although that would be faster. Other changes have made up for it since then, and with groups it could take 67 ms. We [don't have a good fix yet](research/20261228-planning.md#when-it-pays-off).

<!-- Everything from here is written by scripts/standard/report.py -->

Added up over all queries. If an engine doesn't finish some of them, it has no total, and there's a second row without these queries:

| Queries | DuckDB | DataFusion | ClickHouse | Ours |
| --- | --- | --- | --- | --- |
| ClickBench, all 43 | 8.14 s | 9.86 s | 4.67 s | 2.40 s |
| TPC-H, all 22 | 16.81 s | 32.96 s | - | 5.98 s |
| TPC-H, without Q5 | 15.94 s | 31.20 s | 20.48 s | 5.60 s |
| TPC-DS, all 99 | 46.56 s | - | 166.77 s | 14.70 s |
| TPC-DS, without Q72 | 45.84 s | 103.63 s | 156.26 s | 14.25 s |
| Join Order Benchmark, all 113 | 4.64 s | 24.08 s | 7.77 s | 2.06 s |

How many times as fast we are, as a geometric average over each query that both can run, and in how many queries we're faster or slower than the fastest of the others:

|  | Against DuckDB | Against DataFusion | Against ClickHouse | Against the fastest one | Faster | Same | Slower | We have no result |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ClickBench | 4.1x | 3.9x | 2.6x | 2.1x | 43 | 0 | 0 | 0 |
| TPC-H | 2.8x | 4.4x | 3.2x | 2.5x | 22 | 0 | 0 | 0 |
| TPC-DS | 3.3x | 4.9x | 3.7x | 2.6x | 99 | 0 | 0 | 0 |
| Join Order Benchmark | 2.2x | 4.2x | 3.8x | 2.1x | 113 | 0 | 0 | 0 |
| **All** | 2.9x | 4.4x | 3.5x | 2.3x | 277 | 0 | 0 | 0 |

### Queries without a time

| Query | Engine | Why |
| --- | --- | --- |
| TPC-H, Q5 | ClickHouse | timeout: longer than 120 s |
| TPC-DS, Q72 | DataFusion | timeout: longer than 120 s |

### With fewer cores

ClickBench on the same machine, with only some of its cores. In brackets is how many times as fast that is as with the number before it, as a geometric average:

|  | 8 cores | 16 cores | 32 cores |
| --- | --- | --- | --- |
| DuckDB | 24.45 s | 13.34 s (1.64x) | 8.14 s (1.45x) |
| DataFusion | 23.12 s | 13.62 s (1.52x) | 9.86 s (1.28x) |
| ClickHouse | 9.77 s | 6.11 s (1.47x) | 4.67 s (1.27x) |
| Ours | 5.66 s | 3.29 s (1.51x) | 2.40 s (1.28x) |

### ClickBench, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 10 | 1 | 8 | 0.2 | 5.3x |
| Q2 | 11 | 6 | 7 | 1.8 | 3.3x |
| Q3 | 20 | 15 | 12 | 4 | 3.0x |
| Q4 | 22 | 15 | 19 | 4.2 | 3.6x |
| Q5 | 82 | 119 | 27 | 23.5 | 1.1x |
| Q6 | 121 | 128 | 65 | 52.5 | 1.2x |
| Q7 | 15 | 1 | 6 | 0.8 | 1.3x |
| Q8 | 12 | 7 | 7 | 2.3 | 3.0x |
| Q9 | 108 | 148 | 98 | 47.9 | 2.0x |
| Q10 | 143 | 205 | 117 | 80.8 | 1.4x |
| Q11 | 33 | 34 | 24 | 13 | 1.8x |
| Q12 | 36 | 38 | 26 | 14.7 | 1.8x |
| Q13 | 124 | 142 | 95 | 48 | 2.0x |
| Q14 | 201 | 221 | 115 | 90.3 | 1.3x |
| Q15 | 132 | 150 | 97 | 58.8 | 1.6x |
| Q16 | 107 | 139 | 38 | 24.8 | 1.5x |
| Q17 | 266 | 305 | 143 | 127 | 1.1x |
| Q18 | 210 | 298 | 15 | 3.1 | 4.8x |
| Q19 | 466 | 642 | 218 | 200 | 1.1x |
| Q20 | 14 | 14 | 10 | 2.7 | 3.7x |
| Q21 | 273 | 257 | 160 | 77.4 | 2.1x |
| Q22 | 227 | 257 | 180 | 87.8 | 2.1x |
| Q23 | 395 | 541 | 261 | 129 | 2.0x |
| Q24 | 159 | 1,908 | 59 | 53.8 | 1.1x |
| Q25 | 38 | 29 | 16 | 9.4 | 1.7x |
| Q26 | 66 | 49 | 79 | 18.6 | 2.6x |
| Q27 | 38 | 30 | 16 | 10.2 | 1.6x |
| Q28 | 292 | 312 | 249 | 95 | 2.6x |
| Q29 | 2,132 | 1,021 | 529 | 194 | 2.7x |
| Q30 | 22 | 19 | 463 | 5.1 | 3.7x |
| Q31 | 131 | 141 | 93 | 39 | 2.4x |
| Q32 | 173 | 167 | 122 | 49.7 | 2.5x |
| Q33 | 529 | 591 | 246 | 135 | 1.8x |
| Q34 | 598 | 770 | 421 | 310 | 1.4x |
| Q35 | 600 | 765 | 433 | 311 | 1.4x |
| Q36 | 87 | 121 | 77 | 18.8 | 4.1x |
| Q37 | 48 | 53 | 25 | 10.3 | 2.4x |
| Q38 | 44 | 29 | 20 | 6 | 3.3x |
| Q39 | 22 | 34 | 19 | 5.9 | 3.2x |
| Q40 | 96 | 106 | 31 | 19.3 | 1.6x |
| Q41 | 12 | 11 | 11 | 4 | 2.8x |
| Q42 | 12 | 11 | 10 | 3.4 | 2.9x |
| Q43 | 14 | 11 | 8 | 3.4 | 2.4x |

### TPC-H, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 628 | 1,083 | 1,248 | 161 | 3.9x |
| Q2 | 172 | 392 | 173 | 93.3 | 1.8x |
| Q3 | 809 | 967 | 1,096 | 260 | 3.1x |
| Q4 | 494 | 385 | 354 | 193 | 1.8x |
| Q5 | 869 | 1,760 | timeout | 385 | 2.3x |
| Q6 | 350 | 289 | 266 | 89.9 | 3.0x |
| Q7 | 822 | 3,139 | 1,560 | 361 | 2.3x |
| Q8 | 1,035 | 1,111 | 701 | 435 | 1.6x |
| Q9 | 1,855 | 3,004 | 1,701 | 634 | 2.7x |
| Q10 | 877 | 1,354 | 953 | 373 | 2.4x |
| Q11 | 149 | 388 | 589 | 69.1 | 2.2x |
| Q12 | 458 | 446 | 633 | 213 | 2.1x |
| Q13 | 1,259 | 1,430 | 1,624 | 435 | 2.9x |
| Q14 | 595 | 629 | 409 | 176 | 2.3x |
| Q15 | 555 | 1,165 | 731 | 160 | 3.5x |
| Q16 | 191 | 227 | 189 | 81.6 | 2.3x |
| Q17 | 882 | 3,532 | 533 | 305 | 1.7x |
| Q18 | 1,512 | 4,810 | 1,714 | 365 | 4.1x |
| Q19 | 566 | 871 | 646 | 167 | 3.4x |
| Q20 | 675 | 1,210 | 642 | 254 | 2.5x |
| Q21 | 1,836 | 4,583 | 4,532 | 678 | 2.7x |
| Q22 | 217 | 183 | 182 | 94.2 | 1.9x |

### TPC-DS, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| Q1 | 74 | 129 | 96 | 34.3 | 2.2x |
| Q2 | 244 | 383 | 191 | 91.7 | 2.1x |
| Q3 | 213 | 214 | 148 | 63.2 | 2.3x |
| Q4 | 909 | 6,124 | 1,785 | 445 | 2.0x |
| Q5 | 490 | 449 | 466 | 197 | 2.3x |
| Q6 | 306 | 537 | 164 | 70 | 2.3x |
| Q7 | 379 | 419 | 239 | 126 | 1.9x |
| Q8 | 203 | 184 | 126 | 48 | 2.6x |
| Q9 | 2,054 | 976 | 1,091 | 274 | 3.6x |
| Q10 | 304 | 208 | 193 | 58.2 | 3.3x |
| Q11 | 564 | 4,358 | 821 | 324 | 1.7x |
| Q12 | 88 | 186 | 56 | 38.3 | 1.5x |
| Q13 | 402 | 553 | 323 | 88.2 | 3.7x |
| Q14 | 2,008 | 3,148 | 3,575 | 456 | 4.4x |
| Q15 | 87 | 85 | 270 | 33.8 | 2.5x |
| Q16 | 154 | 208 | 97 | 19.3 | 5.0x |
| Q17 | 482 | 1,090 | 634 | 152 | 3.2x |
| Q18 | 163 | 224 | 495 | 58.3 | 2.8x |
| Q19 | 286 | 269 | 204 | 81.6 | 2.5x |
| Q20 | 93 | 91 | 65 | 20.9 | 3.1x |
| Q21 | 43 | 203 | 133 | 17.5 | 2.5x |
| Q22 | 328 | 550 | 900 | 116 | 2.8x |
| Q23 | 2,903 | 6,629 | 5,162 | 1,200 | 2.4x |
| Q24 | 430 | 1,711 | 986 | 143 | 3.0x |
| Q25 | 435 | 1,196 | 551 | 135 | 3.2x |
| Q26 | 123 | 153 | 125 | 33.6 | 3.7x |
| Q27 | 321 | 1,234 | 652 | 114 | 2.8x |
| Q28 | 1,385 | 998 | 982 | 317 | 3.1x |
| Q29 | 527 | 1,332 | 639 | 158 | 3.3x |
| Q30 | 60 | 102 | 103 | 36.6 | 1.6x |
| Q31 | 368 | 764 | 472 | 102 | 3.6x |
| Q32 | 130 | 100 | 115 | 9.9 | 10.1x |
| Q33 | 449 | 301 | 256 | 111 | 2.3x |
| Q34 | 222 | 235 | 142 | 61.4 | 2.3x |
| Q35 | 402 | 401 | 349 | 101 | 3.5x |
| Q36 | 414 | 1,230 | 624 | 100 | 4.1x |
| Q37 | 139 | 251 | 175 | 40.7 | 3.4x |
| Q38 | 446 | 435 | 700 | 203 | 2.1x |
| Q39 | 126 | 584 | 260 | 35.8 | 3.5x |
| Q40 | 89 | 95 | 118 | 18.2 | 4.9x |
| Q41 | 13 | 20 | 25 | 7.6 | 1.7x |
| Q42 | 212 | 176 | 144 | 59.8 | 2.4x |
| Q43 | 245 | 228 | 170 | 58.2 | 2.9x |
| Q44 | 744 | 489 | 323 | 161 | 2.0x |
| Q45 | 121 | 315 | 76 | 53.3 | 1.4x |
| Q46 | 371 | 441 | 224 | 126 | 1.8x |
| Q47 | 640 | 3,992 | 2,227 | 169 | 3.8x |
| Q48 | 353 | 525 | 313 | 84 | 3.7x |
| Q49 | 512 | 680 | 422 | 139 | 3.0x |
| Q50 | 400 | 818 | 73,041 | 135 | 3.0x |
| Q51 | 1,890 | 1,651 | 1,100 | 316 | 3.5x |
| Q52 | 214 | 175 | 144 | 59.3 | 2.4x |
| Q53 | 258 | 284 | 180 | 77 | 2.3x |
| Q54 | 269 | 355 | 181 | 69.2 | 2.6x |
| Q55 | 214 | 176 | 143 | 59.5 | 2.4x |
| Q56 | 453 | 310 | 251 | 111 | 2.3x |
| Q57 | 259 | 1,158 | 1,116 | 68.5 | 3.8x |
| Q58 | 376 | 863 | 234 | 142 | 1.6x |
| Q59 | 537 | 1,291 | 503 | 203 | 2.5x |
| Q60 | 508 | 322 | 286 | 131 | 2.2x |
| Q61 | 596 | 663 | 395 | 170 | 2.3x |
| Q62 | 81 | 132 | 90 | 30.5 | 2.7x |
| Q63 | 259 | 284 | 178 | 77.4 | 2.3x |
| Q64 | 849 | 5,128 | 946 | 240 | 3.5x |
| Q65 | 968 | 1,189 | 783 | 285 | 2.7x |
| Q66 | 196 | 545 | 209 | 50.4 | 3.9x |
| Q67 | 3,544 | 24,795 | 32,568 | 1,300 | 2.7x |
| Q68 | 382 | 478 | 232 | 116 | 2.0x |
| Q69 | 293 | 208 | 214 | 58.8 | 3.5x |
| Q70 | 414 | 498 | 324 | 101 | 3.2x |
| Q71 | 368 | 281 | 260 | 117 | 2.2x |
| Q72 | 716 | timeout | 10,510 | 457 | 1.6x |
| Q73 | 206 | 248 | 131 | 53 | 2.5x |
| Q74 | 493 | 2,389 | 569 | 216 | 2.3x |
| Q75 | 773 | 1,642 | 1,434 | 283 | 2.7x |
| Q76 | 503 | 431 | 303 | 142 | 2.1x |
| Q77 | 382 | 338 | 213 | 77.3 | 2.8x |
| Q78 | 1,900 | 2,891 | 2,220 | 832 | 2.3x |
| Q79 | 400 | 447 | 242 | 129 | 1.9x |
| Q80 | 535 | 1,774 | 511 | 169 | 3.0x |
| Q81 | 132 | 124 | 108 | 45.3 | 2.4x |
| Q82 | 197 | 263 | 230 | 61.7 | 3.2x |
| Q83 | 52 | 107 | 71 | 44.8 | 1.2x |
| Q84 | 33 | 37 | 189 | 19.8 | 1.7x |
| Q85 | 136 | 185 | 132 | 63.6 | 2.1x |
| Q86 | 90 | 90 | 81 | 40.3 | 2.0x |
| Q87 | 502 | 515 | 745 | 233 | 2.2x |
| Q88 | 1,392 | 1,145 | 694 | 310 | 2.2x |
| Q89 | 275 | 331 | 203 | 88.1 | 2.3x |
| Q90 | 96 | 67 | 58 | 16.5 | 3.5x |
| Q91 | 24 | 35 | 32 | 14.2 | 1.7x |
| Q92 | 121 | 109 | 80 | 30.1 | 2.7x |
| Q93 | 387 | 914 | 1,674 | 110 | 3.5x |
| Q94 | 119 | 109 | 82 | 36.1 | 2.3x |
| Q95 | 554 | 793 | 3,356 | 307 | 1.8x |
| Q96 | 167 | 167 | 83 | 34.3 | 2.4x |
| Q97 | 616 | 613 | 675 | 260 | 2.4x |
| Q98 | 256 | 685 | 156 | 80 | 1.9x |
| Q99 | 120 | 374 | 203 | 38 | 3.2x |

### Join Order Benchmark, all queries

|  | DuckDB | DataFusion | ClickHouse | Ours | Speedup |
| --- | --- | --- | --- | --- | --- |
| 1a | 10 | 15 | 18 | 4.9 | 2.0x |
| 1b | 20 | 19 | 21 | 4.2 | 4.5x |
| 1c | 15 | 11 | 17 | 4.5 | 2.4x |
| 1d | 17 | 15 | 21 | 4.3 | 3.5x |
| 2a | 15 | 17 | 20 | 8.9 | 1.7x |
| 2b | 14 | 16 | 19 | 8.6 | 1.6x |
| 2c | 10 | 7 | 16 | 4.6 | 1.5x |
| 2d | 18 | 24 | 29 | 9.8 | 1.8x |
| 3a | 103 | 83 | 73 | 50.5 | 1.4x |
| 3b | 92 | 82 | 71 | 49.1 | 1.4x |
| 3c | 98 | 83 | 73 | 51.4 | 1.4x |
| 4a | 19 | 20 | 23 | 9.2 | 2.1x |
| 4b | 12 | 17 | 18 | 8.2 | 1.5x |
| 4c | 24 | 21 | 24 | 10.2 | 2.1x |
| 5a | 91 | 5 | 72 | 2.7 | 1.9x |
| 5b | 73 | 6 | 13 | 4.5 | 1.3x |
| 5c | 88 | 83 | 73 | 47.6 | 1.5x |
| 6a | 25 | 34 | 23 | 10.8 | 2.1x |
| 6b | 21 | 33 | 25 | 11.6 | 1.8x |
| 6c | 19 | 31 | 23 | 10.8 | 1.8x |
| 6d | 29 | 37 | 27 | 12.1 | 2.2x |
| 6e | 26 | 35 | 23 | 11 | 2.1x |
| 6f | 53 | 176 | 51 | 19.7 | 2.6x |
| 7a | 35 | 46 | 39 | 12.8 | 2.7x |
| 7b | 36 | 36 | 36 | 11.4 | 3.2x |
| 7c | 117 | 74 | 68 | 29.8 | 2.3x |
| 8a | 28 | 35 | 50 | 15.8 | 1.8x |
| 8b | 28 | 38 | 35 | 13.5 | 2.1x |
| 8c | 72 | 160 | 116 | 19.7 | 3.7x |
| 8d | 48 | 43 | 68 | 16.8 | 2.6x |
| 9a | 46 | 61 | 73 | 21.1 | 2.2x |
| 9b | 40 | 219 | 67 | 19.9 | 2.0x |
| 9c | 38 | 67 | 58 | 22.2 | 1.7x |
| 9d | 90 | 70 | 69 | 25.8 | 2.7x |
| 10a | 25 | 46 | 53 | 13 | 1.9x |
| 10b | 23 | 29 | 51 | 9.4 | 2.4x |
| 10c | 46 | 53 | 59 | 15.7 | 2.9x |
| 11a | 18 | 27 | 35 | 9.1 | 2.0x |
| 11b | 16 | 22 | 35 | 9 | 1.8x |
| 11c | 22 | 27 | 34 | 8.9 | 2.5x |
| 11d | 29 | 49 | 35 | 9.3 | 3.1x |
| 12a | 21 | 39 | 88 | 13.1 | 1.6x |
| 12b | 12 | 62 | 34 | 8.7 | 1.4x |
| 12c | 28 | 36 | 91 | 14.8 | 1.9x |
| 13a | 32 | 38 | 76 | 12.9 | 2.5x |
| 13b | 23 | 41 | 41 | 12.3 | 1.9x |
| 13c | 19 | 39 | 61 | 11.1 | 1.7x |
| 13d | 32 | 40 | 46 | 14.5 | 2.2x |
| 14a | 22 | 40 | 80 | 11 | 2.0x |
| 14b | 20 | 43 | 86 | 10.6 | 1.9x |
| 14c | 27 | 43 | 88 | 13.6 | 2.0x |
| 15a | 34 | 73 | 88 | 15.3 | 2.2x |
| 15b | 31 | 71 | 87 | 13.8 | 2.2x |
| 15c | 40 | 98 | 87 | 15.8 | 2.5x |
| 15d | 41 | 48 | 40 | 15.9 | 2.5x |
| 16a | 31 | 2,780 | 61 | 17.2 | 1.8x |
| 16b | 60 | 2,875 | 75 | 25.3 | 2.4x |
| 16c | 51 | 2,814 | 132 | 21.4 | 2.4x |
| 16d | 47 | 2,822 | 64 | 20.9 | 2.2x |
| 17a | 28 | 967 | 46 | 15.9 | 1.8x |
| 17b | 27 | 819 | 36 | 15.4 | 1.8x |
| 17c | 27 | 817 | 30 | 14 | 1.9x |
| 17d | 32 | 1,220 | 34 | 15.8 | 2.0x |
| 17e | 45 | 1,455 | 59 | 17.9 | 2.5x |
| 17f | 36 | 1,193 | 46 | 18.4 | 2.0x |
| 18a | 31 | 70 | 33 | 15.1 | 2.1x |
| 18b | 27 | 58 | 89 | 14.3 | 1.9x |
| 18c | 36 | 59 | 91 | 18 | 2.0x |
| 19a | 56 | 110 | 90 | 23.8 | 2.4x |
| 19b | 36 | 113 | 99 | 17 | 2.1x |
| 19c | 50 | 121 | 101 | 23.7 | 2.1x |
| 19d | 86 | 115 | 100 | 25.7 | 3.3x |
| 20a | 44 | 45 | 61 | 19 | 2.3x |
| 20b | 44 | 37 | 43 | 18.3 | 2.0x |
| 20c | 44 | 51 | 74 | 22.8 | 1.9x |
| 21a | 88 | 97 | 89 | 35 | 2.5x |
| 21b | 86 | 97 | 84 | 33.3 | 2.5x |
| 21c | 76 | 101 | 91 | 35.2 | 2.2x |
| 22a | 48 | 54 | 105 | 19.5 | 2.5x |
| 22b | 39 | 53 | 107 | 18.9 | 2.1x |
| 22c | 72 | 62 | 108 | 20.4 | 3.0x |
| 22d | 60 | 64 | 123 | 19 | 3.2x |
| 23a | 32 | 88 | 85 | 14.4 | 2.2x |
| 23b | 30 | 63 | 90 | 15.3 | 2.0x |
| 23c | 34 | 88 | 91 | 14.8 | 2.3x |
| 24a | 48 | 170 | 90 | 26.3 | 1.8x |
| 24b | 36 | 124 | 104 | 22.5 | 1.6x |
| 25a | 40 | 72 | 98 | 21.4 | 1.9x |
| 25b | 33 | 69 | 106 | 16.8 | 2.0x |
| 25c | 45 | 77 | 103 | 23.3 | 1.9x |
| 26a | 52 | 75 | 86 | 25.1 | 2.1x |
| 26b | 43 | 68 | 74 | 21.8 | 2.0x |
| 26c | 56 | 75 | 81 | 23.3 | 2.4x |
| 27a | 82 | 101 | 98 | 34.6 | 2.4x |
| 27b | 89 | 100 | 103 | 35.7 | 2.5x |
| 27c | 88 | 100 | 100 | 34.7 | 2.5x |
| 28a | 56 | 58 | 115 | 20.3 | 2.8x |
| 28b | 35 | 43 | 112 | 19.4 | 1.8x |
| 28c | 49 | 55 | 110 | 21 | 2.3x |
| 29a | 37 | 111 | 107 | 29.3 | 1.3x |
| 29b | 39 | 93 | 136 | 29.1 | 1.3x |
| 29c | 49 | 138 | 111 | 28.2 | 1.7x |
| 30a | 36 | 56 | 110 | 21.2 | 1.7x |
| 30b | 29 | 55 | 116 | 19.4 | 1.5x |
| 30c | 38 | 66 | 111 | 23.4 | 1.6x |
| 31a | 44 | 82 | 113 | 22.3 | 2.0x |
| 31b | 39 | 57 | 116 | 22.4 | 1.7x |
| 31c | 46 | 87 | 123 | 24.1 | 1.9x |
| 32a | 12 | 6 | 30 | 1.9 | 3.2x |
| 32b | 16 | 17 | 34 | 8.9 | 1.8x |
| 33a | 23 | 41 | 56 | 17.6 | 1.3x |
| 33b | 27 | 39 | 51 | 16.9 | 1.6x |
| 33c | 24 | 52 | 90 | 19.6 | 1.2x |

<!-- Until here -->

## Are the results right?

`run.py --check` runs every query once more at the same size, and compares all results with DuckDB's. **All that our engine returned were right,** which was checked again on 2027-01-01:

- **274 of our 277 results are the same,** up to a difference of one in a million for floats. For the eight queries of ClickBench that are known to have ties at their `LIMIT`, that's with a complete order.
- **Q31 and Q42 of ClickBench have ties as well.** With a complete order, their results are the same, too.
- **In Q49 of TPC-DS, our ranks are exact, and 30 of DuckDB's 100 rows have one that's slightly off.** Its ratios are rounded floats, so equal ones can get different ranks. We calculated them with fractions to be sure.
- **DataFusion** differs in ten queries, and **ClickHouse** in 23. We only looked at some of these. In ClickBench, most are ties as well. ClickHouse also cuts off digits when it divides decimals, counts the length of texts in bytes, and its average in Q4 of ClickBench overflows.

## How it's measured

- **All engines run through their own command-line tool,** with the same SQL over the same files. The tables are views of these files, so nothing is imported first. ClickHouse and DuckDB are often used with their own formats, where they can be faster.
- **Each query runs once in a new process, and then again in a second one,** where the first runs don't count: at least one, and at least 0.1 s of them. Then the best of 9 runs counts, or of 3 if the first run took longer than a second. The raw file also has the median.
- **The files are in memory,** so this doesn't measure the disk. Results are calculated completely, but not printed.
- **So these aren't ClickBench's own hot results.** There, engines without a server get a new process for each run, and the better one of two counts. These are [in a document of their own](clickbench.md), together with cold ones.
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
