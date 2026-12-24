# Sorting: results

How `ORDER BY`, `LIMIT` and `OFFSET` work in the engine, how fast they are, and what we learned while building them. They are part of the [third slice](../current_status.md#the-third-slice). Everything here was measured on 2026-12-23 on an AWS Graviton5 (`m9g.2xlarge`, 8 cores), because several agents were using the M4 at the same time. It got its own benchmark [at the end](#on-the-m4).

## How it works

### Rows are large numbers

Before sorting, each row is packed into one or more 64-bit words. First come the bits of its keys, then those of the other columns in the result:

```
ORDER BY a DESC, b                 a: 20 bits    b: 24 bits    c: 17 bits    unused
SELECT a, b, c                   ├─────────────┼─────────────┼─────────────┼────────┤
                                  max(a) - a    b - min(b)    c - min(c)
```

- **Comparing two rows is comparing two numbers.** Types, directions, and where nulls go only matter for packing. Null gets the number after the largest value, or 0 if nulls come first.
- **Every column only takes as many bits as its smallest and largest value need.** In TPC-H, order, part, supplier and line number of `lineitem` fit into one word together. As the 64-bit integers that they are in the file, they would take four.
- **A key that's also in the result is only stored once.** Its value can be calculated back.
- **Floats** are turned into integers with the same order. Both kinds of zero are the same, and `NaN` is larger than infinity.
- **Strings** only have their [first bytes](#strings) in there.

### Sorting all rows

1. **Each thread packs the rows that pass the filter,** without sorting anything.
2. **A sample of 16 rows per part gives the splitters.** These cut the range of all keys into up to 1,024 parts of about 64K words. A key with many rows gets a part of its own, which doesn't have to be sorted.
3. **All threads move the rows to their parts,** in two steps. First, they find the part of each row and count, and then they copy the rows to their final part.
4. **Each part is sorted by one thread.** It looks at the first bits where keys differ, just enough to tell most rows apart: two digits of 9 or 10 bits. Rows are scattered by the second digit and then by the first. The few that are still out of place are moved one by one.
5. **The words are unpacked** into rows of the result.

Some cases take less:

- **If the pieces that threads collected don't overlap,** steps 2 and 3 are skipped. That's how tables look that are in this order already, or in the opposite one. A part that's in order is only read once.
- **With `OFFSET` or `LIMIT`,** only parts with rows of the result are sorted.
- **Rows of more than two words** aren't moved while sorting a part. Pairs of their first word and a pointer are.
- **If many rows have the same first bits,** these are sorted on their own by the bits after them.

The splitters and the parts for repeated keys are the idea of [samplesort](https://arxiv.org/abs/1705.02257), which finds the part of a row in a tree of splitters without any branches. We only need that tree if keys are spread very unevenly.

### The best rows

With `ORDER BY` and `LIMIT`, each thread only keeps the best rows it has seen. Once it has twice as many as needed, it drops the worse half. The worst row that's left is the bound: generated code compares the keys of 8 rows at a time with it, and skips everything that isn't better. If no row of a batch is better, the other columns of the next batches are only decoded [if a row is left](20261224-strings-and-floats-plan.md#how-it-works). Threads share the first word of the best bound.

This only happens if `LIMIT` and `OFFSET` add up to less than half of the table. Otherwise, no thread would ever have twice as many rows, and all of them are sorted.

**It starts with the row groups that can have the best rows,** according to the smallest and largest values in the footer, and skips those that can't have any:

- **Without a filter, the footers say most of it before anything is read.** If a row group has enough rows, none of them is worse than its worst possible row. So row groups that only have worse ones than that aren't needed. In a file that's sorted by the key, `LIMIT 10` reads a single row group.
- **While the query runs,** the bound gets better, and more row groups can be skipped, also in the middle of one. With a filter, that's the only way.
- **The first bound comes from all threads together.** Once they have as many rows as needed, nothing that's worse than all of them matters. With "the latest 100 entries of one user", a thread takes much longer to find that many on its own. In a test with 98 row groups and three threads, this reduced what's read from 57 to 90 of them to at most 30.
- **It only works if the first key is a column,** and if nothing in the query can fail, because an error has to be found even in a row that isn't needed.

If no row can be better than the bound, because all rows of the result have the smallest possible key, the query stops reading.

### Strings

Built on 2026-12-24, and only [measured roughly](20261224-strings-and-floats-plan.md#4-sorting-by-strings) so far.

- **The first bytes fill up a word of the row,** as many as fit after the keys before them. The whole string, which takes two words, is at the end of the row.
- **Rows with the same first bytes** are sorted by the next 7 bytes, starting where not all of their strings are the same anymore. So a long common start, as in URLs, is only looked at once. Up to 12 strings are compared directly instead.
- **The splitters between parts** are a tree. Each place in it compares a word or the next bytes of a string, and skips what all splitters below it have in common. If a sample shows that the same strings come again and again, a small table remembers which part they went to.
- **Strings are copied after each batch,** because their page won't stay. With a `LIMIT`, rows that aren't good enough are dropped first, and once a thread throws away its worse half, their copies go as well.
- **Threads also share the string of the best bound,** not only its first bytes. So row groups can be skipped even if all of their strings start in the same way.

### Only `LIMIT`

**The result has the first rows of the table,** since 2026-12-24. Before that, it had whichever ones were found first.

- **After each batch, a thread says how many rows its morsel has so far.** Rows are only certain to be in the result once all morsels before their own are done, and then nothing more is read.
- **Long before that, some morsels aren't needed anymore,** because those before them have enough rows already. Threads stop working on them.
- **If a row can't be calculated,** the batch runs again with fewer rows, to find out which row it was. Everything before that still counts.

Without a filter, the footers say how many row groups that takes. With one, the query starts with a single row group per thread. So `LIMIT 10` on a file with 98 row groups reads one of them, or three with three threads and a filter.

Source: `crates/compiler/src/build/order.rs`, `crates/compiler/src/sort.rs`, `crates/runtime/src/sort/`, `crates/runtime/src/rows.rs` and `first.rs`, and `slow_storage.rs` for what is read

## Against DuckDB and DataFusion

DuckDB 2.0.1 and DataFusion 56.0.0 with default settings. Best (median) of 9 runs in ms, and "speedup" compares with the better of the two. No engine prints its result, because that would take most of the time. DuckDB's command line tool has a mode for that (`.mode trash`), and DataFusion's can print only the number of rows. Both take about as long as `EXPLAIN ANALYZE`, which runs a query without a result (194 against 181 ms, and 617 against 640 ms).

### All rows

20M rows from Parquet, delta-packed unless noted otherwise. The result has the key and an unrelated 32-bit column:

| Keys | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| Random, 10M different ones | 194.0 (196.0) | 619.0 (622.0) | 25.7 (25.8) | 7.6x |
| Random, all 64 bits | 225.0 (229.0) | 612.0 (617.0) | 38.1 (38.5) | 5.9x |
| Sorted already | 54.0 (55.0) | 358.0 (365.0) | 13.2 (13.6) | 4.1x |
| Sorted, in the opposite order | 60.0 (61.0) | 359.0 (368.0) | 15.8 (16.2) | 3.8x |
| Nearly sorted | 134.0 (136.0) | 410.0 (417.0) | 30.2 (30.4) | 4.4x |
| 8 sorted runs | 88.0 (91.0) | 281.0 (283.0) | 30.8 (31.0) | 2.9x |
| 100 different ones | 72.0 (73.0) | 357.0 (360.0) | 18.4 (18.7) | 3.9x |
| 5,000 different ones | 165.0 (170.0) | 340.0 (345.0) | 30.7 (31.2) | 5.4x |
| Half of the rows have the same | 121.0 (122.0) | 391.0 (395.0) | 21.8 (22.0) | 5.6x |
| Exponential distribution | 268.0 (275.0) | 609.0 (616.0) | 28.5 (28.8) | 9.4x |
| Mostly small, a few huge ones | 259.0 (262.0) | 363.0 (369.0) | 36.5 (37.3) | 7.1x |
| 99% below 1M, others up to 10^15 | 291.0 (295.0) | 468.0 (471.0) | 50.3 (50.5) | 5.8x |
| 1,000 clusters of close numbers | 261.0 (264.0) | 579.0 (584.0) | 50.7 (51.1) | 5.2x |
| 10% nulls, which come first | 201.0 (205.0) | 612.0 (618.0) | 27.5 (27.9) | 7.3x |
| Three keys | 295.0 (307.0) | 1,029.0 (1,037.0) | 33.9 (34.6) | 8.7x |
| Random, 8 columns in the result | 900.0 (903.0) | 832.0 (836.0) | 75.7 (76.2) | 11.0x |
| Random, only 1% pass a filter | 25.0 (25.0) | 20.0 (21.0) | 7.3 (7.7) | 2.7x |
| Random, one column, from memory | 133.0 (134.0) | 590.0 (591.0) | 21.2 (21.2) | 6.3x |

TPC-H's `lineitem` by part and order, with 6M rows and four columns, takes 13.6 ms from DuckDB's file and 21.9 ms from PyArrow's. That's 12.0x and 7.0x faster.

**With 60M rows,** from three files with the same rows, the lead is about the same. Best runs in ms, out of 7 for ours, 5 for DuckDB, and 3 for DataFusion:

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| Random keys and another column | 800 | 1,387 | 94.5 | 8.5x |
| The same with wide keys | 789 | 1,249 | 114.4 | 6.9x |
| Two keys, three columns | 1,952 | 2,102 | 139.9 | 14.0x |
| Random keys, `LIMIT 10 OFFSET 1000000` | 613 | 4,255 | 43.6 | 14.1x |

**With fewer threads,** 20M random keys take 163.5 ms with one, 83.9 with two, 44.0 with four, and 25.8 with all eight. So a single thread is faster than DuckDB with eight. The script for these two wasn't kept.

### The best rows, and limits

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| `ORDER BY` with `LIMIT 10`, random | 11.0 (12.0) | 4.0 (4.0) | 1.6 (1.9) | 2.5x |
| The same, `OFFSET 10000` | 31.0 (31.0) | 169.0 (174.0) | 5.2 (5.5) | 5.9x |
| `LIMIT 1000000` | 146.0 (152.0) | 1,695.0 (1,721.0) | 15.1 (15.3) | 9.7x |
| `LIMIT 10`, sorted already | 4.0 (4.0) | 1.0 (1.0) | 0.6 (0.6) | 1.7x |
| `LIMIT 10`, in the opposite order | 22.0 (22.0) | 3.0 (3.0) | 0.7 (0.7) | 4.3x |
| `LIMIT 10`, 8 columns in the result | 12.0 (14.0) | 12.0 (13.0) | 5.4 (6.2) | 2.2x |
| `LIMIT 10`, few different keys, then another one | 16.0 (16.0) | 9.0 (10.0) | 3.5 (3.7) | 2.5x |
| `LIMIT 100` of 10% that pass a filter | 21.0 (21.0) | 17.0 (18.0) | 7.3 (7.5) | 2.3x |
| `LIMIT 10` of 10M groups, by their count | 106.0 (107.0) | 139.0 (140.0) | 39.3 (39.4) | 2.7x |
| ClickBench, 10 users with the most rows | 26.0 (27.0) | 29.0 (29.0) | 10.6 (11.3) | 2.5x |
| ClickBench, by window size, `OFFSET 10000` | 29.0 (29.0) | 30.0 (31.0) | 9.5 (10.0) | 3.0x |
| All rows, without an order | 20.0 (22.0) | 10.0 (11.0) | 6.2 (6.3) | 1.6x |
| 10% of the rows, without an order | 23.0 (24.0) | 15.0 (16.0) | 6.8 (7.1) | 2.2x |
| Only `LIMIT 10` | 2.0 (3.0) | 1.0 (1.0) | 0.3 (0.3) | 3.8x |
| Only `LIMIT 10`, one in 1M rows passes a filter | 7.0 (7.0) | 7.0 (8.0) | 1.5 (1.7) | 4.6x |

**Starting with the best row groups made the difference for the first four with `LIMIT 10`.** Before, they took 4.6, 4.6, 4.8 and 15.0 ms, and DataFusion was faster. It uses the worst row so far as a filter for the scan as well ([dynamic filters](https://datafusion.apache.org/blog/2025/09/10/dynamic-filters/)). Even random data gains, because the smallest values of row groups differ a bit. With only a few different keys, it can't help.

**DataFusion also leaves out values of the other columns** in the row groups that are left, and we only do that in part. When we still read all of them, `LIMIT 10` took 14.8 ms with 8 columns, and 3.3 with only the key. Since 2026-12-24, batches without any good enough row skip the other columns, which took the query with 8 columns [from 4.9 to 3.9 ms](20261224-strings-and-floats-plan.md#how-fast-it-is). It isn't in the table above. If only a few rows of a batch are good enough, strings, dictionary codes and plain numbers are now read just for these, but delta-packed ones for all rows.

### On the M4

Measured on 2026-12-24 with nothing else running, best (median) of 9 runs in ms. Sorting all rows is 3.0 to 17.9x faster there, on all 22 queries:

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| Random, 10M different ones | 369 | 748 | 27.3 (28.9) | 13.5x |
| Sorted already | 76 | 343 | 13.1 (13.2) | 5.8x |
| Random, all 64 bits | 436 | 705 | 40.6 (42.2) | 10.7x |
| Three keys | 501 | 1,323 | 34.4 (36.9) | 14.6x |
| 1,000 clusters of close numbers | 464 | 655 | 53.7 (57.1) | 8.6x |
| 8 sorted runs | 137 | 277 | 32.7 (33.9) | 4.2x |
| Random, 8 columns in the result | 878 | 959 | 108.1 (116.5) | 8.1x |
| Random, only 1% pass a filter | 30 | 26 | 8.6 (8.7) | 3.0x |
| TPC-H `lineitem`, PyArrow's file | 142 | 258 | 17.2 (17.3) | 8.3x |
| `LIMIT 10`, random | 11 | 5 | 1.7 (2.1) | 2.9x |
| `LIMIT 10`, sorted already | 4 | 1 | 0.7 (0.7) | 1.4x |
| `LIMIT 10 OFFSET 10000` | 32 | 270 | 5.0 (5.1) | 6.4x |
| `LIMIT 1000000` | 205 | 3,628 | 17.9 (19.3) | 11.5x |
| `LIMIT 10`, from memory | 1 | 2 | 1.6 (1.6) | 0.6x |
| 10% of the rows, without an order | 32 | 28 | 8.4 (8.5) | 3.3x |

**The only query that's slower** is the one for the first rows of a table in memory, on both machines. DuckDB's own tables know the smallest and largest values of each part, and ours only those of the whole table.

Source: `cargo bench -p cli -- "sort, "`, and the same with `"top, "` and `"rows, "`

## What made it faster

For 20M random keys, the first version took 35.1 ms, and now it's 25.7. About 5 ms of this are for reading and packing, 9 for moving rows to their parts, and 11 for sorting them and making the result. All of these are the best of 12 runs:

- **Finding the part of a row by its first bits.** The first version searched the tree of splitters, which takes 10 steps for each row. Now a table with up to 8,192 ranges says which parts are possible, and a row is compared with the few splitters in its range. That took this step from 9.2 to 2.8 ms.
- **The same on a logarithmic scale.** If most keys are small and a few are huge, nearly all splitters are in the first range. Then the ranges are for the logarithm of a key, which is cheap to get by converting it to a float. That took the case with a few huge keys from 43 to 39 ms.
- **Not splitting what doesn't overlap.** It took sorted tables from 25.4 to 13.2 ms, and those in the opposite order from 31.0 to 15.5 ms. A few rows of each piece are enough to see that it's not the case, so others don't pay for it.
- **Parts for repeated keys.** They took the case where half of the rows have the same key from 31.9 to 21.7 ms.
- **Sorting only runs with the same first bits by later ones.** At first, a part where many rows had the same first bits was sorted again by all bits. With clusters of close numbers, that was nearly all parts. It took this case from 82 to 53 ms, and the one with three keys from 45 to 34 ms.

### What didn't help

- **Other sizes of digits.** At most 8, 9 or 11 bits instead of 10 changed very little. 8 bits were 2% slower with 64-bit keys.
- **Allowing fewer or more rows out of place.** Moving rows by 5 to 200 places per 100 rows made no difference, except for clusters, where more was slower.
- **Other sizes of parts.** Parts of 128K instead of 64K words were up to 7% faster for most queries, but 9% slower with three keys and 13% slower with 8 columns. Parts of 32K words were 4 to 11% slower everywhere. The M4's caches are different, so this should be measured there as well.

The scripts for these comparisons weren't kept.

## Rules for errors

Whether a query fails never depends on which thread is faster:

- **A row that isn't in the result can't fail because of the `SELECT`.** Its expressions are only calculated after sorting and limiting.
- **An error in a sort key or a filter always counts,** also for rows that the limit removes. The same goes for the sums of groups.
- **With only a `LIMIT`,** an error counts if its row comes before the last one that's needed. That includes rows that `OFFSET` skips.
- **For groups with only a `LIMIT`,** other groups are just as good as one with an error. So it only counts if there aren't enough others.

## Limits

- **All rows have to fit in memory,** once packed, and again as the result. Together with groups, they may take half of the machine's memory by default.
- **A row of the result can have up to 4,095 numbers** of 64 bits. A column that can be null takes two. With 8 columns, returning all rows takes 24.5 ms even without sorting, out of 75.7.

## Open questions

- Which size of parts is best on the M4?
- How much would it help to move rows to their parts right after reading them? The splitters would have to be known before most of the rows, which goes wrong if a table is partly sorted.
- Moving rows takes about a third of the time. Would it help to collect a few of each part, and write them at once without first loading what's there?
