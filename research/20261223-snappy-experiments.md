# Snappy experiments

Results of the [planned experiments](../current_status.md#plan-snappy-experiments) for making Snappy decompression faster in the engine. The first version of our decompressor, and how it compares with other libraries, is in the [prototype's results](20261223-prototype-results.md#snappy). Everything here was measured on Kuba's MacBook Air (M4, 10 cores).

## How many row groups to take at once

Measured on 2026-12-23. Our decompressor is fastest with three pages of the same column at a time, so a worker used to take three row groups at once. The last 20 were handled one by one instead, to let all threads finish together. We wanted to know what that costs.

Whole queries with a filter and one to three sums, best (median) of 50 runs in ms. All versions took turns in one process:

| Data | Three, then 20 single ones | Always three | Always one |
|---|---|---|---|
| Integers, plain, 163 row groups | 12.8 (13.2) | 12.0 (12.6) | 18.4 (19.0) |
| Same, delta-packed | 4.9 (5.1) | 5.0 (5.1) | 4.4 (4.6) |
| Very wide integers, plain | 8.0 (8.3) | 8.1 (8.3) | 7.2 (7.5) |
| TPC-H `lineitem` from DuckDB, 49 row groups | 7.1 (7.4) | 5.9 (6.1) | 8.6 (8.7) |
| TPC-H `lineitem` from PyArrow, 6 large row groups | 11.3 (11.4) | 25.6 (26.2) | 11.2 (11.4) |
| Random integers from PyArrow, 20 large row groups | 16.6 (16.9) | 30.1 (30.3) | 16.5 (16.9) |

- **Small row groups that compress well** should always go three at a time, even at the end. This also held for small tables: with only 10 row groups, three at a time took 1.33 ms, and one at a time 1.48 ms.
- **Data that doesn't compress** should go one at a time, because decompressing it only copies bytes. Interleaving then gains nothing. Our explanation for why three are slower, which we haven't verified, is that they need three times as much memory for decompressed pages, so less of it stays in cache.
- **Large row groups** should go one at a time as well. They have several pages per column already, and there are too few of them to share between threads otherwise.

**So the engine now decides from the file's footer.** It takes up to three row groups with at most 400,000 rows together, if at least one of the columns got at least 10% smaller by compression, and otherwise one. This was the best rule in every case, or within 2% of the best. Compared with before, queries on plain integers got about 6% faster, on `lineitem` from DuckDB 15%, and on delta-packed integers 8%.

We also tried rules that depend on the number of threads, and take fewer row groups when few are left. They were slower or equal nearly everywhere.

The script for this wasn't kept.
