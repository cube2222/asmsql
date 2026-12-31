# Stored results

**Goal:** large results of a part shouldn't be copied more often than necessary before the next part reads them. For example, the groups of a subquery that's joined with another table.

**Two experiments,** which Kuba agreed to on 2026-12-26. It started with a question from Kuba: could scanners that work directly on rows avoid turning results into columns?

## What happens today

```
groups in hash tables → rows of the result → columns → next part
                      1                    2
```

1. **The last pipeline of a part writes rows,** with 8 bytes for each number, and 16 for text. For groups, that's when `avg` is calculated, and `HAVING` is checked.
2. **They become columns.** Since 2026-12-31, each thread does that with every batch, as long as it's in its cache. (`runtime/src/made.rs`) Before, that only happened once all rows were there. It also finds the smallest and largest values and nulls, which the next part then knows for certain.

If the next part is a join and the result isn't its last table, the rows are stored once more, in the table for lookups.

**Some already go another way:**

- **A grouping of groups** passes each finished partition straight on, while it's still in the cache.
- **Sorting, `HAVING` and window functions** read rows directly. (`Input` in `compiler/src/pipeline.rs`)
- **Functions of text over groups** turn small batches of rows into columns in the cache. (`runtime/src/group_table.rs`)

## What the second copy costs

This was measured when all rows were there first, before they became columns.

20M rows are grouped, and the groups are joined with 200,000 rows. Elapsed time in ms, best of 7, on a busy Graviton5 with 4 cores:

| Groups | Columns | Whole query | Up to the rows | Rows to columns | Share |
|---|---|---|---|---|---|
| 100 | 5 | 39.7 | 36.4 | 0.01 | 0% |
| 100,000, uneven | 2 | 53.7 | 49.2 | 0.49 | 1% |
| | 5 | 111.5 | 98.7 | 1.19 | 1% |
| 1M | 2 | 61.8 | 53.0 | 2.92 | 5% |
| | 5 | 150.0 | 129.0 | 8.68 | 6% |
| 8.5M | 2 | 149.1 | 107.2 | 24.3 | 16% |
| | 5 | 370.1 | 159.7 | 177 | 48% |

- **It only matters for large results.** Up to 100,000 groups, it's about 1%.
- **80 of the 177 ms were for getting memory** on a single thread. All threads do that now, so the last row should be better today. The largest results took up to 28% less time with that.
- **Without storing anything, it's faster still:** grouping these 8.5M groups with 5 columns once more takes 134.7 ms for the whole query. That's less than it takes to write the rows.

The script and the timers weren't kept.

## Tried: reading rows in small batches

The result stayed as rows, and a scan turned 2,048 of them at a time into columns, in a buffer that stays in the cache. All kernels after that were the same.

The same query, best of 6 to 10 runs in ms on a quiet Graviton5 with 4 cores, with the CPU time in brackets. "Today" gets the memory on all threads:

| Groups, columns | Today | Rows in batches |
|---|---|---|
| 100, 5 | 16.5 | 16.5 |
| 100,000, 5 | 40.2 | 40.5 |
| 1M, 2 | 41.1 | 42.0 |
| 1M, 5 | 51.4 | 51.3 |
| 8.6M, 2 | 80.0 (311) | 81.2 (316) |
| 8.6M, 5 | 144.4 (573) | 109.9 (430) |
| 8.6M, 5, joined with only 1,000 rows | 134.3 (526) | 98.5 (387) |
| 1M, 5, then grouped again | 47.9 | 48.4 |
| 1M, 5, used twice | 48.9 | 49.6 |
| Union of 1M and 100,000 | 68.2 | 69.3 |
| 1M texts | 257.1 | 266.5 |

- **It only helps with very large results,** by 24 to 27% for the two queries with 8.6M groups and 5 columns. Everything else is as fast or up to 2% slower, and texts are 4% slower.
- **So it isn't in the engine.** Kuba's condition was a proper improvement. It could be limited to results of about 200 MB and more, but that would be a second form of tables for a rare case.
- **The code is in the commit `b74b4d57`,** which nobody may abandon. It passed the tests for sets, subqueries, TPC-DS, windows and random joins. It still goes over all rows once to find the smallest and largest values.

## The two experiments

1. **Passing results on without storing them.** Each finished partition goes straight into whatever comes next, such as a lookup or the table of a join.
   - **It only works if the result is used once.**
   - **The price:** the exact size and values aren't known before the rest is planned, which the [optimizer](../architecture/optimizer.md) relies on. So something has to choose between the two.
   - **The test cases** (agreed with Kuba on 2026-12-28): sides of a `UNION ALL` with joins or groups, which are stored first. In an old measurement, such a query took 264 ms of CPU time, and DuckDB 136. And `INTERSECT` and `EXCEPT`, where TPC-DS's Q38 and Q87 are [slower than in DuckDB](../benchmarks.md#where-were-slower) because all rows are stored.
2. **Possibly: kernels that work directly on rows,** without any columns in between. Columns suit SIMD better, and rows take 8 bytes even for small numbers. (Claude) Reading rows in batches only helped results with more than about 200 MB, so there's probably little to gain for all others.

**State:** nothing is built.
