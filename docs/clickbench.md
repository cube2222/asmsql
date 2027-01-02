# ClickBench by its own rules

Our [other benchmarks](benchmarks-large.md) only measure with files in memory and after a warm-up. Here, ClickBench's own scripts run all engines, so the results can be compared with [the published ones](https://benchmark.clickhouse.com).

| | |
|---|---|
| **Measured on** | 2027-01-02. DataFusion on the two Graviton machines was measured on the same day, but a few hours before the others |
| **Our version** | [`6dd5effb`](https://github.com/cube2222/asmsql/commit/6dd5effb), compiled for the CPU |
| **DuckDB** | 2.0.1, the official program. On the Mac, compiled for its CPU |
| **DataFusion** | 56.0.0, compiled as ClickBench does it, which still uses 54.0.0. On the Mac, compiled for its CPU |
| **ClickHouse** | 27.1.1, the official program, as a server |
| **Data** | The variant "Parquet, partitioned": all 100M rows in 100 files |
| **Disk** | 250 MB/s on both Graviton machines, as ClickBench has it. The Mac has its own SSD |

**The rules:** before each query, the page cache is emptied. Then the query runs three times. The first one is the cold result, and the better one of the other two is the hot one. DuckDB, DataFusion and we get a new process for each run, so we generate our code again each time. ClickHouse's server keeps running between the three. All results are printed. ([README](https://github.com/ClickHouse/ClickBench), [script](https://github.com/ClickHouse/ClickBench/blob/main/lib/benchmark-common.sh))

**What it shows:**

- **We'd be [third of 25](#our-place-on-clickbenchs-page) on ClickBench's page,** among the entries for the same files and the same type of machine. Both entries before us are in the category "enthusiast", and we'd be as well. The page hides it at first, so people would have to turn it on to see us. Among the entries that it shows at first, nobody is faster than us.
- **Hot, we're the fastest of these four on all three machines,** in total and by score, but not in every query. ClickHouse, whose server stays warm, is ahead in most of those that we lose, and most of them only take a few ms.
- **Cold, we have the best score on all three, but not the best total.** The score includes the time that a program takes to start, which is shortest for us. Without it, we're slower than the fastest engine in most queries.
- **Short cold queries are still slow:** on 16 cores, Q41 to Q43 take about 150 ms, and ClickHouse 30 to 40. Of that, loading our own program takes 40 to 70.
- **Our results are right.** On all three machines, all 43 are the same as DuckDB's, if rows with the same place in the order are sorted by all columns.

**Compared with the run in the morning,** with `0a8f8d37`, before the work on [cold runs](research/20270102-cold-runs.md):

| | Hot, before | Hot | Cold, before | Cold | Start, before | Start |
|---|---|---|---|---|---|---|
| 16 cores | 4.64 s | 4.48 s | 132.3 s | 123.2 s | 0.21 s | 0.13 s |
| 32 cores | 3.07 s | 3.03 s | 135.3 s | 125.3 s | 0.18 s | 0.12 s |

Most of the gain is from Q24, which took 8.2 s cold on 16 cores, and takes 0.57 now. DuckDB and ClickHouse were within 4% of the morning.

**Good to know:**

- The timers of DuckDB, DataFusion and us don't include the start of the process. Hot, `SELECT 1` as a whole process took us 1.8 ms in the morning, DataFusion 4.3 and DuckDB 28.5, on 16 cores. ClickBench adds a cold start to the cold times.
- Our time includes finding and opening the files. The others make their tables before their timers start.
- From one second on, `asmsql --timing` only has one digit after the point.
- On the Mac, all engines ran one after the other without a break, and we were the last. So if it got hot, that was to our disadvantage.

**The score** is ClickBench's: (10 ms + time) / (10 ms + best time), as a geometric mean over all queries. Lower is better, and 1 means the fastest in every query. In the tables for each machine, the best times are only from the four engines there.

## `c8g.4xlarge`, Graviton4 with 16 cores and 32 GB

"Published" are the newest results in ClickBench's repository, from 2026-12-12 for DuckDB and DataFusion, and from 2027-01-02 for ClickHouse.

|  | Hot, all 43 | Score, hot | Cold, all 43 | Score, cold | Start |
| --- | --- | --- | --- | --- | --- |
| DuckDB | 16.65 s | 3.05 | 121.8 s | 1.22 | 0.23 s |
| DataFusion | 16.08 s | 2.55 | 178.9 s | 1.67 | 0.36 s |
| ClickHouse | 5.75 s | 1.20 | 118.8 s | 1.25 | 0.25 s |
| asmsql | 4.48 s | 1.05 | 123.2 s | 1.10 | 0.13 s |
| DuckDB, published | 17.48 s |  | 120.2 s |  | 0.41 s |
| DataFusion 54, published | 16.07 s |  | 176.7 s |  | 0.50 s |
| ClickHouse, published | 6.08 s |  | 120.4 s |  | 0.46 s |

Hot: faster than all others in 26 queries, the same in 4, slower in 13.

Cold: faster than all others in 3 queries, the same in 8, slower in 32.


## `m9g.8xlarge`, Graviton5 with 32 cores and 128 GB

|  | Hot, all 43 | Score, hot | Cold, all 43 | Score, cold | Start |
| --- | --- | --- | --- | --- | --- |
| DuckDB | 9.86 s | 2.93 | 124.0 s | 1.39 | 0.37 s |
| DataFusion | 10.02 s | 2.32 | 182.8 s | 1.56 | 0.33 s |
| ClickHouse | 4.06 s | 1.23 | 122.2 s | 1.54 | 0.47 s |
| asmsql | 3.03 s | 1.06 | 125.3 s | 1.03 | 0.12 s |

Hot: faster than all others in 24 queries, the same in 9, slower in 10.

Cold: faster than all others in 2 queries, the same in 5, slower in 36.


## MacBook Air, M4 with 10 cores and 16 GB

|  | Hot, all 43 | Score, hot | Cold, all 43 | Score, cold | Start |
| --- | --- | --- | --- | --- | --- |
| DuckDB | 23.94 s | 2.71 | 27.8 s | 1.35 | 0.14 s |
| DataFusion | 32.96 s | 2.77 | 39.0 s | 2.53 | 0.37 s |
| ClickHouse | 11.35 s | 1.21 | 17.3 s | 2.63 | 0.63 s |
| asmsql | 8.36 s | 1.10 | 18.0 s | 1.00 | 0.08 s |

Hot: faster than all others in 25 queries, the same in 4, slower in 14.

Cold: faster than all others in 5 queries, the same in 8, slower in 30.


## Our place on ClickBench's page

Calculated by `scripts/clickbench/rank.py` with the published results and the formula of the page, as of 2027-01-02. It's for `c8g.4xlarge`, and only for entries over Parquet files in several parts that aren't tuned. The place is in brackets. Our own results aren't published.

**We'd be an "enthusiast".** [Every new entry starts as one](https://github.com/ClickHouse/ClickBench/blob/main/README.md#system-categories). To become a "challenger", a system has to run on x86 as well, among other things, and we only support ARM64. So the first table is only a comparison, and not what the page would show.

"Combined" is what the page shows at first. It's 60% hot, 20% cold, and 10% each for the time to load and the size of the data. There's nothing to load here, and the files are the same for nearly everybody.

Us and what the page shows at first, without the categories "enthusiast" and "joke". We'd be an "enthusiast" as well, 21 entries. We're 1. in combined of 20, 1. in hot of 21, 1. in cold of 20.

| | Entry | Combined | Hot | Cold | From |
| --- | --- | --- | --- | --- | --- |
| 1 | **asmsql** | 1.08 (1.) | 1.06 (1.) | 1.16 (1.) |  |
| 2 | ClickHouse (Parquet, partitioned) | 1.32 (2.) | 1.26 (2.) | 1.70 (5.) | 2027-01-02 |
| 3 | Opteryx (Parquet, partitioned) | 1.72 (3.) | 1.69 (3.) | 2.33 (9.) | 2026-12-12 |
| 4 | chDB (Parquet, partitioned) | 2.04 (4.) | 1.79 (4.) | 4.17 (16.) | 2026-12-12 |
| 5 | DataFusion (Parquet, partitioned) | 2.21 (5.) | 2.61 (5.) | 1.93 (7.) | 2026-12-12 |
| 6 | zpq (Parquet, partitioned) | 2.22 (6.) | 2.97 (9.) | 1.35 (2.) | 2026-12-12 |
| 7 | Hardcharger (Parquet, partitioned) | 2.26 (7.) | 2.61 (6.) | 2.14 (8.) | 2026-11-22 |
| 8 | DuckDB (Parquet, partitioned) | 2.47 (8.) | 3.30 (12.) | 1.59 (4.) | 2026-12-12 |
| 9 | Polars (SQL, Parquet, partitioned) | 2.48 (9.) | 2.82 (7.) | 2.61 (11.) | 2026-12-10 |
| 10 | Parseable (Parquet, partitioned) | 2.51 (10.) | 3.17 (10.) | 3.14 (14.) | 2026-12-12 |
| 11 | Polars (Parquet, partitioned) | 2.58 (11.) | 2.83 (8.) | 3.05 (13.) | 2026-12-10 |
| 12 | Salesforce Hyper (Parquet, partitioned) | 2.65 (12.) | 3.20 (11.) | 2.40 (10.) | 2026-12-31 |
| 13 | roastedDuck (Parquet, partitioned) | 3.18 (13.) | 4.58 (16.) | 1.84 (6.) | 2026-12-12 |
| 14 | Spice.ai OSS (Parquet, partitioned) | 3.20 (14.) | 4.00 (13.) | 2.85 (12.) | 2026-12-12 |
| 15 | Sail (Parquet, partitioned) | 3.64 (15.) | 4.19 (14.) | 4.46 (17.) | 2026-12-12 |
| 16 | Krishiv (Parquet, partitioned) | 3.76 (16.) | 4.86 (17.) | 3.31 (15.) | 2026-11-28 |
| 17 | Firebolt (Parquet, partitioned) | 4.06 (17.) | 4.22 (15.) | 7.12 (18.) | 2026-12-12 |
| 18 | GlareDB (Parquet, partitioned) | 4.75 (18.) | 8.86 (19.) | 1.55 (3.) | 2026-12-12 |
| 19 | Trino (Parquet, partitioned) | 11.96 (19.) | 15.15 (20.) | 19.83 (20.) | 2026-12-12 |
| 20 | StarRocks (Parquet, partitioned) | 13.82 (20.) | 20.61 (21.) | 15.10 (19.) | 2026-12-12 |

With all categories, 26 entries. We're 3. in combined of 25, 3. in hot of 26, 2. in cold of 25.

| | Entry | Combined | Hot | Cold | From |
| --- | --- | --- | --- | --- | --- |
| 1 | iceblood (Parquet, partitioned, server) | 1.24 (1.) | 1.33 (2.) | 1.11 (1.) | 2026-12-30 |
| 2 | Pivotlake (Parquet, partitioned) | 1.31 (2.) | 1.15 (1.) | 2.19 (7.) | 2026-12-12 |
| 3 | **asmsql** | 1.36 (3.) | 1.40 (3.) | 1.41 (2.) |  |
| 4 | ClickHouse (Parquet, partitioned) | 1.66 (4.) | 1.67 (4.) | 2.05 (6.) | 2027-01-02 |
| 5 | Opteryx (Parquet, partitioned) | 2.17 (5.) | 2.24 (5.) | 2.82 (11.) | 2026-12-12 |
| 6 | chDB (Parquet, partitioned) | 2.56 (6.) | 2.37 (6.) | 5.05 (19.) | 2026-12-12 |
| 7 | DataFusion (Parquet, partitioned) | 2.77 (7.) | 3.45 (8.) | 2.33 (9.) | 2026-12-12 |
| 8 | zpq (Parquet, partitioned) | 2.79 (8.) | 3.93 (12.) | 1.63 (3.) | 2026-12-12 |
| 9 | Hardcharger (Parquet, partitioned) | 2.84 (9.) | 3.45 (9.) | 2.59 (10.) | 2026-11-22 |
| 10 | Parseable (Parquet, partitioned) | 3.09 (10.) | 4.19 (13.) | 3.80 (16.) | 2026-12-12 |
| 11 | DuckDB (Parquet, partitioned) | 3.11 (11.) | 4.36 (15.) | 1.93 (5.) | 2026-12-12 |
| 12 | Umbra (Parquet, partitioned) | 3.12 (12.) | 3.29 (7.) | 4.58 (18.) | 2026-12-12 |
| 13 | Polars (SQL, Parquet, partitioned) | 3.12 (13.) | 3.73 (10.) | 3.16 (13.) | 2026-12-10 |
| 14 | Polars (Parquet, partitioned) | 3.24 (14.) | 3.74 (11.) | 3.69 (15.) | 2026-12-10 |
| 15 | Salesforce Hyper (Parquet, partitioned) | 3.34 (15.) | 4.24 (14.) | 2.90 (12.) | 2026-12-31 |
| 16 | roastedDuck (Parquet, partitioned) | 3.99 (16.) | 6.06 (19.) | 2.22 (8.) | 2026-12-12 |
| 17 | Spice.ai OSS (Parquet, partitioned) | 4.02 (17.) | 5.30 (16.) | 3.45 (14.) | 2026-12-12 |
| 18 | Sail (Parquet, partitioned) | 4.58 (18.) | 5.54 (17.) | 5.40 (20.) | 2026-12-12 |
| 19 | Krishiv (Parquet, partitioned) | 4.73 (19.) | 6.42 (20.) | 4.00 (17.) | 2026-11-28 |
| 20 | Firebolt (Parquet, partitioned) | 5.11 (20.) | 5.58 (18.) | 8.62 (22.) | 2026-12-12 |
| 21 | GlareDB (Parquet, partitioned) | 5.97 (21.) | 11.72 (22.) | 1.88 (4.) | 2026-12-12 |
| 22 | Trino (Parquet, partitioned) | 15.03 (22.) | 20.03 (23.) | 24.01 (24.) | 2026-12-12 |
| 23 | StarRocks (Parquet, partitioned) | 17.37 (23.) | 27.26 (24.) | 18.28 (23.) | 2026-12-12 |
| 24 | Presto (Parquet, partitioned) | 27.34 (24.) | 71.18 (25.) | 7.91 (21.) | 2026-11-09 |
| 25 | ZeroDuck (Parquet, partitioned) | 256.32 (25.) | 761.73 (26.) | 152.51 (25.) | 2026-12-27 |

## All queries on `c8g.4xlarge`, in ms

| Query | DuckDB, hot | DataFusion, hot | ClickHouse, hot | asmsql, hot | DuckDB, cold | DataFusion, cold | ClickHouse, cold | asmsql, cold |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Q1 | 19 | 2.0 | 2.0 | 3.5 | 36 | 26 | 22 | 79 |
| Q2 | 30 | 12 | 7.0 | 7.5 | 40 | 57 | 38 | 88 |
| Q3 | 56 | 38 | 20 | 14 | 72 | 114 | 60 | 169 |
| Q4 | 61 | 35 | 23 | 15 | 393 | 816 | 853 | 444 |
| Q5 | 180 | 203 | 38 | 49 | 1,048 | 1,301 | 889 | 1,300 |
| Q6 | 274 | 249 | 100 | 104 | 1,087 | 1,202 | 1,218 | 1,600 |
| Q7 | 36 | 2.0 | 2.0 | 4.9 | 53 | 22 | 30 | 88 |
| Q8 | 29 | 14 | 8.0 | 9.0 | 42 | 65 | 38 | 94 |
| Q9 | 240 | 282 | 141 | 101 | 706 | 910 | 1,105 | 1,100 |
| Q10 | 322 | 370 | 190 | 141 | 1,036 | 1,608 | 1,458 | 1,500 |
| Q11 | 87 | 68 | 37 | 32 | 422 | 604 | 884 | 1,000 |
| Q12 | 96 | 77 | 42 | 34 | 956 | 1,240 | 948 | 1,300 |
| Q13 | 287 | 229 | 126 | 86 | 1,346 | 1,517 | 1,197 | 1,600 |
| Q14 | 427 | 344 | 149 | 146 | 2,136 | 2,628 | 2,424 | 2,700 |
| Q15 | 318 | 239 | 133 | 101 | 930 | 1,020 | 1,290 | 1,400 |
| Q16 | 228 | 226 | 45 | 54 | 470 | 850 | 873 | 1,100 |
| Q17 | 538 | 502 | 175 | 192 | 2,283 | 2,533 | 2,461 | 2,800 |
| Q18 | 451 | 500 | 12 | 14 | 2,035 | 2,484 | 764 | 141 |
| Q19 | 925 | 945 | 301 | 287 | 4,086 | 4,702 | 4,363 | 4,600 |
| Q20 | 30 | 30 | 7.0 | 10 | 164 | 302 | 301 | 391 |
| Q21 | 560 | 446 | 300 | 213 | 10,230 | 10,373 | 9,907 | 10,300 |
| Q22 | 489 | 474 | 185 | 220 | 11,148 | 11,496 | 11,466 | 11,600 |
| Q23 | 857 | 905 | 425 | 302 | 21,594 | 22,314 | 19,724 | 22,000 |
| Q24 | 264 | 2,801 | 58 | 55 | 5,339 | 52,351 | 2,006 | 565 |
| Q25 | 74 | 43 | 13 | 23 | 439 | 506 | 297 | 358 |
| Q26 | 170 | 102 | 81 | 52 | 1,441 | 1,600 | 1,162 | 1,700 |
| Q27 | 78 | 43 | 13 | 27 | 580 | 617 | 319 | 479 |
| Q28 | 442 | 461 | 341 | 209 | 10,241 | 10,690 | 9,900 | 10,400 |
| Q29 | 4,765 | 2,270 | 692 | 415 | 8,786 | 8,347 | 8,494 | 8,500 |
| Q30 | 56 | 39 | 23 | 16 | 72 | 90 | 68 | 110 |
| Q31 | 318 | 255 | 134 | 90 | 1,991 | 3,283 | 2,572 | 2,000 |
| Q32 | 370 | 256 | 166 | 94 | 5,594 | 7,214 | 6,151 | 6,200 |
| Q33 | 860 | 730 | 247 | 178 | 4,494 | 5,161 | 4,635 | 4,700 |
| Q34 | 1,027 | 1,177 | 649 | 517 | 9,774 | 9,851 | 9,966 | 10,000 |
| Q35 | 1,072 | 1,171 | 659 | 524 | 9,817 | 9,891 | 9,964 | 9,600 |
| Q36 | 203 | 222 | 38 | 43 | 227 | 318 | 530 | 208 |
| Q37 | 76 | 66 | 35 | 18 | 122 | 141 | 72 | 132 |
| Q38 | 65 | 37 | 23 | 12 | 93 | 93 | 48 | 111 |
| Q39 | 43 | 40 | 26 | 13 | 82 | 127 | 54 | 122 |
| Q40 | 143 | 134 | 47 | 31 | 246 | 236 | 95 | 190 |
| Q41 | 28 | 15 | 13 | 10 | 64 | 79 | 41 | 151 |
| Q42 | 25 | 14 | 12 | 9.2 | 59 | 71 | 35 | 148 |
| Q43 | 29 | 13 | 9.0 | 9.1 | 62 | 67 | 30 | 159 |


## All queries on `m9g.8xlarge`, in ms

| Query | DuckDB, hot | DataFusion, hot | ClickHouse, hot | asmsql, hot | DuckDB, cold | DataFusion, cold | ClickHouse, cold | asmsql, cold |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Q1 | 24 | 1.0 | 1.0 | 3.0 | 43 | 19 | 30 | 76 |
| Q2 | 24 | 8.0 | 4.0 | 5.8 | 47 | 39 | 48 | 79 |
| Q3 | 41 | 20 | 9.0 | 8.5 | 67 | 73 | 65 | 146 |
| Q4 | 45 | 19 | 16 | 12 | 384 | 1,005 | 931 | 444 |
| Q5 | 109 | 125 | 25 | 34 | 1,090 | 1,397 | 906 | 1,300 |
| Q6 | 152 | 136 | 66 | 64 | 1,267 | 1,441 | 1,281 | 1,600 |
| Q7 | 31 | 1.0 | 2.0 | 4.2 | 40 | 20 | 41 | 80 |
| Q8 | 26 | 8.0 | 5.0 | 6.3 | 46 | 52 | 44 | 84 |
| Q9 | 138 | 158 | 96 | 65 | 684 | 1,319 | 1,142 | 1,200 |
| Q10 | 177 | 216 | 111 | 109 | 1,256 | 1,918 | 1,504 | 1,600 |
| Q11 | 56 | 38 | 22 | 21 | 657 | 885 | 947 | 1,000 |
| Q12 | 64 | 45 | 23 | 22 | 1,031 | 1,378 | 1,024 | 1,300 |
| Q13 | 158 | 151 | 97 | 63 | 1,412 | 1,658 | 1,288 | 1,600 |
| Q14 | 247 | 235 | 117 | 110 | 2,363 | 2,901 | 2,485 | 2,800 |
| Q15 | 167 | 157 | 99 | 76 | 905 | 1,260 | 1,344 | 1,500 |
| Q16 | 136 | 148 | 34 | 35 | 650 | 1,096 | 932 | 1,100 |
| Q17 | 310 | 322 | 129 | 166 | 2,445 | 2,878 | 2,552 | 2,900 |
| Q18 | 246 | 318 | 13 | 13 | 2,059 | 2,468 | 746 | 123 |
| Q19 | 532 | 658 | 210 | 253 | 4,049 | 4,611 | 4,385 | 4,700 |
| Q20 | 31 | 16 | 5.0 | 8.5 | 167 | 332 | 334 | 392 |
| Q21 | 310 | 251 | 183 | 86 | 10,196 | 10,527 | 10,020 | 10,400 |
| Q22 | 280 | 261 | 116 | 98 | 11,049 | 11,731 | 11,661 | 11,800 |
| Q23 | 451 | 538 | 264 | 151 | 21,452 | 22,553 | 20,250 | 22,200 |
| Q24 | 273 | 1,892 | 40 | 40 | 6,377 | 51,924 | 2,699 | 869 |
| Q25 | 60 | 35 | 10 | 29 | 1,160 | 325 | 437 | 368 |
| Q26 | 93 | 53 | 57 | 24 | 1,506 | 1,709 | 1,226 | 1,700 |
| Q27 | 381 | 33 | 11 | 16 | 347 | 1,118 | 540 | 543 |
| Q28 | 254 | 269 | 270 | 83 | 10,348 | 10,747 | 10,092 | 10,300 |
| Q29 | 2,214 | 980 | 522 | 197 | 8,514 | 8,497 | 8,551 | 8,700 |
| Q30 | 42 | 21 | 13 | 10 | 67 | 59 | 55 | 93 |
| Q31 | 167 | 150 | 88 | 53 | 1,999 | 3,363 | 2,659 | 2,500 |
| Q32 | 219 | 180 | 121 | 62 | 5,747 | 7,533 | 6,287 | 6,200 |
| Q33 | 602 | 621 | 234 | 172 | 4,373 | 5,404 | 4,631 | 4,700 |
| Q34 | 678 | 786 | 447 | 412 | 9,695 | 9,828 | 10,032 | 10,000 |
| Q35 | 676 | 784 | 443 | 404 | 9,690 | 9,820 | 10,035 | 9,600 |
| Q36 | 119 | 127 | 25 | 26 | 149 | 258 | 605 | 158 |
| Q37 | 57 | 54 | 29 | 15 | 99 | 115 | 88 | 112 |
| Q38 | 48 | 29 | 20 | 9.9 | 76 | 76 | 57 | 97 |
| Q39 | 34 | 33 | 21 | 10 | 70 | 103 | 57 | 110 |
| Q40 | 111 | 106 | 33 | 26 | 210 | 219 | 97 | 319 |
| Q41 | 27 | 12 | 10 | 7.9 | 63 | 61 | 45 | 157 |
| Q42 | 26 | 12 | 9.0 | 6.8 | 56 | 60 | 40 | 157 |
| Q43 | 28 | 10 | 7.0 | 7.2 | 59 | 56 | 36 | 156 |


## All queries on the MacBook Air, in ms

| Query | DuckDB, hot | DataFusion, hot | ClickHouse, hot | asmsql, hot | DuckDB, cold | DataFusion, cold | ClickHouse, cold | asmsql, cold |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Q1 | 15 | 1.0 | 5.0 | 3.5 | 24 | 30 | 15 | 51 |
| Q2 | 23 | 11 | 9.0 | 8.1 | 34 | 63 | 33 | 66 |
| Q3 | 53 | 42 | 28 | 17 | 68 | 102 | 68 | 119 |
| Q4 | 59 | 40 | 38 | 20 | 111 | 125 | 113 | 161 |
| Q5 | 237 | 377 | 62 | 89 | 267 | 457 | 135 | 227 |
| Q6 | 387 | 399 | 140 | 164 | 442 | 475 | 185 | 243 |
| Q7 | 36 | 1.0 | 5.0 | 4.7 | 48 | 37 | 18 | 68 |
| Q8 | 22 | 13 | 10 | 8.3 | 34 | 68 | 41 | 60 |
| Q9 | 311 | 484 | 238 | 176 | 354 | 548 | 291 | 307 |
| Q10 | 447 | 557 | 307 | 259 | 504 | 670 | 365 | 409 |
| Q11 | 92 | 83 | 54 | 41 | 139 | 179 | 147 | 176 |
| Q12 | 104 | 98 | 57 | 56 | 139 | 173 | 187 | 210 |
| Q13 | 394 | 392 | 185 | 136 | 449 | 472 | 245 | 288 |
| Q14 | 632 | 578 | 208 | 248 | 754 | 660 | 296 | 409 |
| Q15 | 426 | 408 | 185 | 184 | 454 | 489 | 291 | 276 |
| Q16 | 313 | 435 | 62 | 87 | 329 | 507 | 139 | 212 |
| Q17 | 771 | 942 | 242 | 386 | 848 | 1,018 | 329 | 499 |
| Q18 | 615 | 949 | 14 | 9.2 | 649 | 1,003 | 113 | 120 |
| Q19 | 1,399 | 2,255 | 457 | 940 | 1,447 | 2,550 | 543 | 1,100 |
| Q20 | 26 | 31 | 9.0 | 11 | 95 | 138 | 72 | 123 |
| Q21 | 778 | 755 | 530 | 314 | 911 | 1,025 | 1,012 | 870 |
| Q22 | 741 | 760 | 297 | 334 | 983 | 1,103 | 1,090 | 999 |
| Q23 | 1,235 | 1,486 | 692 | 458 | 1,796 | 2,039 | 1,853 | 1,800 |
| Q24 | 290 | 5,588 | 51 | 47 | 546 | 5,681 | 317 | 251 |
| Q25 | 72 | 44 | 12 | 18 | 110 | 115 | 128 | 110 |
| Q26 | 208 | 139 | 115 | 71 | 240 | 235 | 171 | 213 |
| Q27 | 74 | 45 | 12 | 23 | 115 | 129 | 87 | 119 |
| Q28 | 619 | 761 | 553 | 286 | 902 | 1,040 | 972 | 892 |
| Q29 | 6,981 | 3,391 | 1,131 | 690 | 7,057 | 3,465 | 1,367 | 881 |
| Q30 | 52 | 36 | 24 | 16 | 62 | 95 | 65 | 108 |
| Q31 | 427 | 418 | 180 | 134 | 464 | 545 | 395 | 342 |
| Q32 | 523 | 421 | 234 | 144 | 641 | 634 | 798 | 632 |
| Q33 | 1,410 | 3,018 | 400 | 410 | 1,627 | 3,066 | 746 | 703 |
| Q34 | 1,867 | 3,553 | 2,328 | 1,200 | 2,511 | 4,291 | 2,656 | 2,600 |
| Q35 | 1,769 | 3,820 | 2,316 | 1,200 | 1,898 | 4,604 | 1,463 | 1,500 |
| Q36 | 287 | 411 | 50 | 75 | 311 | 489 | 104 | 202 |
| Q37 | 45 | 47 | 22 | 17 | 73 | 105 | 68 | 92 |
| Q38 | 44 | 25 | 14 | 10 | 60 | 85 | 63 | 111 |
| Q39 | 24 | 31 | 15 | 10 | 59 | 99 | 57 | 85 |
| Q40 | 86 | 93 | 36 | 32 | 133 | 165 | 99 | 131 |
| Q41 | 17 | 9.0 | 8.0 | 8.2 | 33 | 64 | 60 | 61 |
| Q42 | 16 | 9.0 | 8.0 | 7.2 | 37 | 61 | 43 | 60 |
| Q43 | 17 | 8.0 | 6.0 | 7.8 | 41 | 76 | 39 | 80 |


## Running it again

```sh
cargo build --release -p cli --bin asmsql
sudo ln -s "$PWD/target/release/asmsql" /usr/local/bin/asmsql    # not on a Mac
(cd ~/ClickBench/duckdb-parquet-partitioned && ./install)        # and the same for the other two. DataFusion takes about 10 minutes
scripts/clickbench/run.sh <folder with hits_*.parquet>           # about 15 minutes
scripts/clickbench/report.py ~/clickbench-results
scripts/clickbench/rank.py data.generated.js ~/clickbench-results c8g.4xlarge
```

On a Mac, only ClickHouse needs `./install`, and `run.sh` asks for a password, because `sudo purge` empties the page cache there. Without changes, ClickBench's scripts only run on Linux, and `run.sh` makes these changes in `~/ClickBench`.

Our entry is in [scripts/clickbench/asmsql-partitioned](../scripts/clickbench/asmsql-partitioned), in the form that ClickBench expects. The logs are in [clickbench](clickbench).
