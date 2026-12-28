# Stored results: rows or columns

What happens to the result of a part of a query before the next part reads it, what that costs, and what we do about it. For example, the groups of a subquery that's joined with another table.

**How to read this:** the measurements are facts. *Plan* is what Kuba agreed to on 2026-12-26. The question came from Kuba: whether scanners that work directly on rows could avoid turning results into columns.

## What happens today

```
groups in hash tables → rows of the result → columns → next pipeline
                      1                    2
```

1. **The last pipeline of a part writes rows,** with 8 bytes for each number, and 16 for text. For groups, that's when things like `avg` are calculated, and `HAVING` is checked.
2. **All threads turn the rows into columns,** and find the smallest and largest values and nulls on the way. The next part knows these as facts then. (`MemoryTable::of_result` in `crates/runtime/src/memory.rs`)

**Not everything goes this way:**

- **A grouping of groups** passes each finished partition straight into the next grouping, while it's still in the cache.
- **Sorting, `HAVING` and window functions** read rows directly. (`Input` in `crates/compiler/src/pipeline.rs`)
- **Functions of text over groups** already read rows in small batches, which are turned into columns in the cache. (`crates/runtime/src/group_table.rs`)

## What the second copy costs

20M rows are grouped, and the groups are joined with a table of 200,000 rows. Elapsed time in ms, best of 7, on a busy Graviton5 with 4 cores:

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
- **In the last row, 80 of the 177 ms are for getting memory,** on a single thread. It has to be filled with zeros if it was used before, and the other threads wait for that.
- **Without storing anything, it's faster still:** grouping these 8.5M groups with 5 columns once more takes 134.7 ms for the whole query, which is less than writing the rows takes on its own.

The script and the timers weren't kept.

## Tried: reading rows in small batches

**It isn't in the engine,** because it wasn't a proper improvement, which was Kuba's condition. The result stayed as rows, and a scan turned 2,048 of them at a time into columns, in a small buffer that stays in the cache. All kernels after that were the same.

**Getting the memory for the columns on all threads** is better than before in any case, and that's what we do now. Each thread clears its own part. The largest results take up to 28% less time, and nothing got slower.

20M rows are grouped, and the result is joined with 200,000 rows. Best of 6 to 10 runs in ms on a quiet Graviton5 with 4 cores, taking turns, with the CPU time in brackets:

| Groups, columns | Before | Memory on all threads | Rows in batches as well |
|---|---|---|---|
| 100, 5 | 16.7 | 16.5 | 16.5 |
| 100,000, 5 | 41.2 | 40.2 | 40.5 |
| 1M, 2 | 42.5 | 41.1 | 42.0 |
| 1M, 5 | 53.7 | 51.4 | 51.3 |
| 8.6M, 2 | 87.4 (338) | 80.0 (311) | 81.2 (316) |
| 8.6M, 5 | 190.2 (572) | 144.4 (573) | 109.9 (430) |
| 8.6M, 5, joined with only 1,000 rows | 187.1 (549) | 134.3 (526) | 98.5 (387) |
| 1M, 5, then grouped again | 49.5 | 47.9 | 48.4 |
| 1M, 5, used twice | 51.1 | 48.9 | 49.6 |
| Union of 1M and 100,000 | 70.0 | 68.2 | 69.3 |
| 1M texts | 264.6 | 257.1 | 266.5 |

- **Batches only help with very large results,** by another 24 to 27% for the two queries with 8.6M groups and 5 columns. Everything else is as fast or up to 2% slower, and texts are 4% slower.
- **It could be limited to results of about 200 MB and more,** but that would be a second form of tables for a rare case. Passing results on without storing them should help the same queries more.
- **The code is in commit `6e4ed402`,** and passed the tests for sets, subqueries, TPC-DS, windows and random joins. It still goes over all rows once to find the smallest and largest values.

## Plan: two experiments

As a step of its own, after `WITH RECURSIVE` and lists:

1. **Passing results on without storing them.** Each finished partition goes straight into whatever comes next, such as a lookup or the table of a join. It only works if the result is used once. The price is that its exact size isn't known before the rest is planned, which the [optimizer](20261225-optimizer-plan.md#after-each-part) wants to rely on. So something has to choose between the two.
2. **Possibly: kernels that work directly on rows,** without any columns in between. Columns suit SIMD better, and rows take 8 bytes even for small numbers. (Claude) Reading rows in batches only helped results with more than about 200 MB, so there's probably little to gain for all others.
