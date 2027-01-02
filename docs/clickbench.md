# ClickBench by its own rules

Our [other benchmarks](benchmarks-large.md) only measure with files in memory and after a warm-up. Here, ClickBench's own scripts run all engines, so the results can be compared with [the published ones](https://benchmark.clickhouse.com).

| | |
|---|---|
| **Measured on** | 2027-01-02 |
| **Our version** | `0a8f8d37`, compiled for the CPU |
| **DuckDB** | 2.0.1, the official program |
| **DataFusion** | 56.0.0, compiled as ClickBench does it, which still uses 54.0.0 |
| **ClickHouse** | 27.1.1.3095, the official program, as a server |
| **Data** | The variant "Parquet, partitioned": all 100M rows in 100 files |
| **Disk** | 250 MB/s on both machines, as ClickBench has it |

**The rules:** before each query, the page cache is emptied. Then the query runs three times. The first one is the cold result, and the better one of the other two is the hot one. DuckDB, DataFusion and we get a new process for each run, so we generate our code again each time. ClickHouse's server keeps running between the three. All results are printed. ([README](https://github.com/ClickHouse/ClickBench), [script](https://github.com/ClickHouse/ClickBench/blob/main/lib/benchmark-common.sh))

**What it shows:**

- **Hot, we're the fastest in total and by score on both machines,** but not in every query. ClickHouse, whose server stays warm, is ahead in most of those that we lose, and DataFusion in Q1 and Q7. Most of them only take a few ms.
- **Cold, it's mixed.** In total, we take 6 to 12% longer than DuckDB and ClickHouse, and we're slower than the fastest engine in nearly all queries. By score, which includes the start, we're second behind DuckDB with 16 cores, and first with 32. Most of the time goes to reading from the disk, which is equally slow for all.
- **About 170 ms of each cold run are for loading our own program,** of 422 MB with its debug information. Even `SELECT 1` takes that long. If only the program is in memory, Q2 takes 24 instead of 217 ms, on 16 cores.
- **Q24 takes us 8.2 s cold, and ClickHouse 2.0.** It's `SELECT *` with a filter, `ORDER BY` and a `LIMIT`.
- **Both are [much better since then](research/20270102-cold-runs.md),** but that's only measured with 10 of the 100 files so far, and isn't in the tables below.
- **The published results fit:** DuckDB and ClickHouse are within 4% of ours in total, on the same type of machine.
- **Our results are right.** All 43 are the same as DuckDB's, if rows with the same place in the order are sorted by all columns.

**Good to know:**

- The timers of DuckDB, DataFusion and us don't include the start of the process. Hot, `SELECT 1` as a whole process takes us 1.8 ms, DataFusion 4.3 and DuckDB 28.5. ClickBench adds a cold start to the cold times.
- Our time includes finding and opening the files. The others make their tables before their timers start.
- From one second on, `asmsql --timing` only has one digit after the point.

**The score** is ClickBench's: (10 ms + time) / (10 ms + best time), as a geometric mean over all queries. Lower is better, and 1 means the fastest in every query. The best times here are only from these four engines.

## `c8g.4xlarge`, Graviton4 with 16 cores and 32 GB

"Published" are the newest results in ClickBench's repository, from 2026-12-12 for DuckDB and DataFusion, and from 2027-01-02 for ClickHouse.

|  | Hot, all 43 | Score, hot | Cold, all 43 | Score, cold | Start |
| --- | --- | --- | --- | --- | --- |
| DuckDB | 16.85 s | 3.05 | 121.3 s | 1.07 | 0.27 s |
| DataFusion | 16.08 s | 2.51 | 178.9 s | 1.40 | 0.36 s |
| ClickHouse | 5.96 s | 1.21 | 118.5 s | 1.25 | 0.41 s |
| asmsql | 4.64 s | 1.07 | 132.3 s | 1.18 | 0.21 s |
| DuckDB, published | 17.48 s |  | 120.2 s |  | 0.41 s |
| DataFusion 54, published | 16.07 s |  | 176.7 s |  | 0.50 s |
| ClickHouse, published | 6.08 s |  | 120.4 s |  | 0.46 s |

Hot: faster than all others in 27 queries, the same in 1, slower in 15.

Cold: faster than all others in 1 queries, the same in 8, slower in 34.


## `m9g.8xlarge`, Graviton5 with 32 cores and 128 GB

|  | Hot, all 43 | Score, hot | Cold, all 43 | Score, cold | Start |
| --- | --- | --- | --- | --- | --- |
| DuckDB | 9.75 s | 2.90 | 124.4 s | 1.16 | 0.37 s |
| DataFusion | 10.02 s | 2.32 | 182.8 s | 1.31 | 0.33 s |
| ClickHouse | 4.04 s | 1.22 | 125.4 s | 1.28 | 0.41 s |
| asmsql | 3.07 s | 1.06 | 135.3 s | 1.09 | 0.18 s |

Hot: faster than all others in 25 queries, the same in 5, slower in 13.

Cold: faster than all others in 1 queries, the same in 5, slower in 37.


## All queries on `c8g.4xlarge`, in ms

| Query | DuckDB, hot | DataFusion, hot | ClickHouse, hot | asmsql, hot | DuckDB, cold | DataFusion, cold | ClickHouse, cold | asmsql, cold |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Q1 | 22 | 2.0 | 2.0 | 3.8 | 49 | 26 | 21 | 135 |
| Q2 | 29 | 12 | 7.0 | 8.1 | 46 | 57 | 49 | 156 |
| Q3 | 56 | 38 | 20 | 14 | 83 | 114 | 69 | 236 |
| Q4 | 63 | 35 | 23 | 16 | 405 | 816 | 843 | 507 |
| Q5 | 181 | 203 | 38 | 52 | 1,002 | 1,301 | 842 | 1,300 |
| Q6 | 282 | 249 | 99 | 105 | 1,037 | 1,202 | 1,208 | 1,600 |
| Q7 | 32 | 2.0 | 2.0 | 5.7 | 54 | 22 | 29 | 144 |
| Q8 | 28 | 14 | 9.0 | 10 | 52 | 65 | 53 | 158 |
| Q9 | 248 | 282 | 144 | 103 | 723 | 910 | 1,088 | 1,100 |
| Q10 | 327 | 370 | 191 | 140 | 1,014 | 1,608 | 1,408 | 1,500 |
| Q11 | 89 | 68 | 38 | 33 | 424 | 604 | 850 | 968 |
| Q12 | 100 | 77 | 44 | 36 | 901 | 1,240 | 953 | 1,300 |
| Q13 | 297 | 229 | 126 | 88 | 1,288 | 1,517 | 1,202 | 1,600 |
| Q14 | 430 | 344 | 150 | 153 | 2,155 | 2,628 | 2,375 | 2,700 |
| Q15 | 325 | 239 | 141 | 102 | 942 | 1,020 | 1,287 | 1,400 |
| Q16 | 231 | 226 | 47 | 56 | 485 | 850 | 835 | 1,100 |
| Q17 | 551 | 502 | 179 | 198 | 2,268 | 2,533 | 2,427 | 2,800 |
| Q18 | 458 | 500 | 16 | 11 | 2,062 | 2,484 | 752 | 236 |
| Q19 | 938 | 945 | 308 | 287 | 4,098 | 4,702 | 4,275 | 4,900 |
| Q20 | 35 | 30 | 7.0 | 11 | 200 | 302 | 293 | 355 |
| Q21 | 564 | 446 | 316 | 213 | 10,168 | 10,373 | 10,040 | 10,400 |
| Q22 | 492 | 474 | 184 | 224 | 11,089 | 11,496 | 11,432 | 11,500 |
| Q23 | 848 | 905 | 431 | 310 | 21,610 | 22,314 | 19,702 | 22,000 |
| Q24 | 269 | 2,801 | 59 | 92 | 5,201 | 52,351 | 2,005 | 8,200 |
| Q25 | 74 | 43 | 13 | 25 | 536 | 506 | 330 | 401 |
| Q26 | 176 | 102 | 78 | 51 | 1,353 | 1,600 | 1,153 | 1,600 |
| Q27 | 80 | 43 | 13 | 27 | 432 | 617 | 355 | 598 |
| Q28 | 446 | 461 | 343 | 202 | 10,149 | 10,690 | 9,899 | 10,400 |
| Q29 | 4,779 | 2,270 | 701 | 437 | 8,789 | 8,347 | 8,454 | 8,500 |
| Q30 | 57 | 39 | 24 | 16 | 80 | 90 | 76 | 193 |
| Q31 | 316 | 255 | 136 | 93 | 2,008 | 3,283 | 2,571 | 2,000 |
| Q32 | 380 | 256 | 167 | 96 | 5,536 | 7,214 | 6,171 | 6,200 |
| Q33 | 879 | 730 | 350 | 184 | 4,529 | 5,161 | 4,659 | 4,700 |
| Q34 | 1,048 | 1,177 | 693 | 541 | 9,795 | 9,851 | 9,943 | 10,100 |
| Q35 | 1,083 | 1,171 | 662 | 547 | 9,795 | 9,891 | 9,927 | 9,600 |
| Q36 | 207 | 222 | 41 | 45 | 238 | 318 | 511 | 268 |
| Q37 | 81 | 66 | 34 | 19 | 134 | 141 | 70 | 180 |
| Q38 | 74 | 37 | 23 | 12 | 96 | 93 | 45 | 167 |
| Q39 | 41 | 40 | 22 | 13 | 86 | 127 | 52 | 182 |
| Q40 | 149 | 134 | 47 | 32 | 223 | 236 | 133 | 276 |
| Q41 | 27 | 15 | 13 | 11 | 55 | 79 | 43 | 230 |
| Q42 | 27 | 14 | 12 | 9.5 | 56 | 71 | 34 | 229 |
| Q43 | 30 | 13 | 9.0 | 9.5 | 57 | 67 | 27 | 227 |


## All queries on `m9g.8xlarge`, in ms

| Query | DuckDB, hot | DataFusion, hot | ClickHouse, hot | asmsql, hot | DuckDB, cold | DataFusion, cold | ClickHouse, cold | asmsql, cold |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Q1 | 21 | 1.0 | 1.0 | 3.0 | 54 | 19 | 23 | 127 |
| Q2 | 25 | 8.0 | 4.0 | 6.3 | 40 | 39 | 44 | 207 |
| Q3 | 39 | 20 | 10 | 8.7 | 66 | 73 | 638 | 216 |
| Q4 | 46 | 19 | 16 | 12 | 395 | 1,005 | 1,230 | 514 |
| Q5 | 108 | 125 | 26 | 34 | 1,075 | 1,397 | 1,074 | 1,300 |
| Q6 | 155 | 136 | 69 | 64 | 1,267 | 1,441 | 2,071 | 1,600 |
| Q7 | 39 | 1.0 | 2.0 | 4.2 | 47 | 20 | 46 | 116 |
| Q8 | 27 | 8.0 | 5.0 | 7.0 | 41 | 52 | 39 | 122 |
| Q9 | 134 | 158 | 95 | 66 | 684 | 1,319 | 1,772 | 1,300 |
| Q10 | 173 | 216 | 112 | 114 | 1,244 | 1,918 | 1,758 | 1,600 |
| Q11 | 59 | 38 | 22 | 21 | 671 | 885 | 1,308 | 1,000 |
| Q12 | 65 | 45 | 23 | 23 | 1,044 | 1,378 | 1,030 | 1,300 |
| Q13 | 160 | 151 | 95 | 63 | 1,407 | 1,658 | 1,294 | 1,700 |
| Q14 | 242 | 235 | 113 | 112 | 2,361 | 2,901 | 2,517 | 2,800 |
| Q15 | 173 | 157 | 97 | 76 | 910 | 1,260 | 1,359 | 1,500 |
| Q16 | 137 | 148 | 34 | 36 | 650 | 1,096 | 932 | 1,100 |
| Q17 | 306 | 322 | 130 | 168 | 2,476 | 2,878 | 2,525 | 2,900 |
| Q18 | 250 | 318 | 13 | 9.8 | 2,070 | 2,468 | 684 | 534 |
| Q19 | 538 | 658 | 211 | 255 | 4,063 | 4,611 | 4,387 | 4,800 |
| Q20 | 30 | 16 | 5.0 | 8.8 | 162 | 332 | 339 | 438 |
| Q21 | 312 | 251 | 177 | 86 | 10,202 | 10,527 | 10,043 | 10,400 |
| Q22 | 279 | 261 | 109 | 98 | 11,068 | 11,731 | 11,650 | 11,800 |
| Q23 | 464 | 538 | 264 | 150 | 21,456 | 22,553 | 20,347 | 22,200 |
| Q24 | 211 | 1,892 | 41 | 70 | 6,776 | 51,924 | 2,670 | 8,600 |
| Q25 | 70 | 35 | 11 | 16 | 896 | 325 | 512 | 499 |
| Q26 | 93 | 53 | 56 | 25 | 1,611 | 1,709 | 1,235 | 1,700 |
| Q27 | 308 | 33 | 11 | 17 | 357 | 1,118 | 494 | 641 |
| Q28 | 252 | 269 | 277 | 84 | 10,402 | 10,747 | 10,022 | 10,400 |
| Q29 | 2,208 | 980 | 516 | 198 | 8,453 | 8,497 | 8,586 | 8,700 |
| Q30 | 42 | 21 | 13 | 10 | 70 | 59 | 62 | 133 |
| Q31 | 166 | 150 | 89 | 53 | 2,005 | 3,363 | 2,673 | 2,600 |
| Q32 | 218 | 180 | 122 | 61 | 5,791 | 7,533 | 6,277 | 6,400 |
| Q33 | 603 | 621 | 227 | 172 | 4,399 | 5,404 | 4,633 | 4,800 |
| Q34 | 670 | 786 | 447 | 410 | 9,689 | 9,828 | 10,058 | 10,000 |
| Q35 | 686 | 784 | 442 | 416 | 9,712 | 9,820 | 10,046 | 9,600 |
| Q36 | 114 | 127 | 24 | 28 | 146 | 258 | 602 | 200 |
| Q37 | 59 | 54 | 29 | 15 | 97 | 115 | 74 | 162 |
| Q38 | 47 | 29 | 20 | 9.9 | 75 | 76 | 55 | 133 |
| Q39 | 30 | 33 | 18 | 10 | 70 | 103 | 56 | 148 |
| Q40 | 111 | 106 | 36 | 25 | 214 | 219 | 85 | 299 |
| Q41 | 28 | 12 | 9.0 | 8.1 | 65 | 61 | 47 | 223 |
| Q42 | 24 | 12 | 8.0 | 6.9 | 58 | 60 | 41 | 220 |
| Q43 | 27 | 10 | 7.0 | 7.3 | 58 | 56 | 39 | 222 |


## Running it again

```sh
cargo build --release -p cli --bin asmsql
sudo ln -s "$PWD/target/release/asmsql" /usr/local/bin/asmsql
(cd ~/ClickBench/duckdb-parquet-partitioned && ./install)        # and the same for the other two. DataFusion takes about 10 minutes
scripts/clickbench/run.sh <folder with hits_*.parquet>           # about 15 minutes
scripts/clickbench/report.py ~/clickbench-results
```

Our entry is in [scripts/clickbench/asmsql-partitioned](../scripts/clickbench/asmsql-partitioned), in the form that ClickBench expects. The logs are in [clickbench](clickbench).
