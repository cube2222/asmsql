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

## Plan: reading rows in small batches

The result stays as rows, and is one more kind of table. A scan turns 2,048 rows at a time into columns, in a small buffer that stays in the cache. All kernels after that stay as they are. The agent for the slower queries builds it.

**It only goes into the engine if it's a proper improvement.** (Kuba) So whole queries with large results have to get clearly faster, and none with small ones slower. Otherwise, columns stay, only with faster memory, and this note says what was measured.

- **The smallest and largest values, nulls, and the number of rows** still have to be known before the next part is planned.
- **Getting memory** has to become parallel where columns are still made.
- **To measure:** whether columns are still better if a result is read several times, or if only a few of its columns are.

## Plan: two experiments

As a step of its own, after `WITH RECURSIVE` and lists:

1. **Passing results on without storing them.** Each finished partition goes straight into whatever comes next, such as a lookup or the table of a join. It only works if the result is used once. The price is that its exact size isn't known before the rest is planned, which the [optimizer](20261225-optimizer-plan.md#after-each-part) wants to rely on. So something has to choose between the two.
2. **Possibly: kernels that work directly on rows,** without any columns in between. It depends on how much is left to gain after reading in batches. Columns suit SIMD better, and rows take 8 bytes even for small numbers. (Claude)
