# Grouping: results

How `GROUP BY` works in the engine, how fast it is, and what we learned while building it. It was planned as the [second slice](../current_status.md#the-second-slice). Everything here was measured on 2026-12-23 on Kuba's MacBook Air (M4, 10 cores). The basic approach comes from HyPer and was tried in the [prototype](20261223-prototype-results.md#grouping-strategies) first.

## How it works

1. **Each thread groups its rows in a hash table of its own,** of up to 1 MB. This is all that happens if there are few groups.
2. **A full table is emptied into 256 partitions,** chosen by the first 8 bits of the key's hash.
3. **Unless most rows shared a group** (at least 40 groups per 100 rows), the thread sends the next rows straight to the partitions, each as a group of its own. After 32 times as many rows, it tries the table again. If one partition gets more than a third of the rows, it goes back to the table right away, because only one thread can merge that partition later.
4. **Once all rows are read, each partition is merged by one thread,** the largest first. If a partition has too many groups for the cache, it's first split again, by the next bits of the hash.
5. **Then `HAVING` runs,** and the groups that are left become rows of the result.

### Groups are rows of plain numbers

A group is stored the same way everywhere: first its key, and then numbers that can simply be added up to merge two parts of the group. So emptying a table, growing it, splitting a partition and merging all work on the same rows, and the code that moves them knows nothing about SQL.

| Part of the query | What's stored |
|---|---|
| Key column | The value, or 0 if it's null |
| Any key column that can be null | One shared number for all of them, with a bit for each that's null |
| `count(*)` | 32 bits, or 64 for tables with more than 4 billion rows |
| `sum`, if the statistics prove that it fits in 64 bits | The sum |
| `sum`, otherwise | Two sums, one of the low and one of the high halves of the values. They are only put together at the end |
| `sum` of a column that can be null | Also how many values there were |

An empty slot is all zeros, and one of these numbers is never 0 in a group. For the prototype's query, a group takes 16 bytes, just like there.

### A table's slots are in the order of the hashes

Slots are chosen by the first bits of the hash, and so are partitions. So each partition has its own range of slots in every table. When all rows are read, nobody has to empty the last tables, and threads merge their partition right from there. With few groups, that's the whole second phase, and it takes 0.15 ms.

### Loops

A batch goes through two loops. The first one filters and hashes with SIMD, and writes the row numbers and hashes of the rows that pass to a small buffer. The second one goes through these row by row and updates the table. Printed by the engine, for `SELECT k, sum(v), count(*) FROM t WHERE a < 500000 GROUP BY k`:

```
loop over batch                        loop over buffered rows
  %0 = column 0                          %0 = buffered hash
  %1 = 500000 as Int32                   %1 = column 1
  %2 = %0 Lt %1                          find group %1 at %0
  keep %2                                %2 = column 2
  %3 = column 1                          group.1 += %2
  %4 = hash of %3                        %3 = 1 as Int64
  append row and %4 to buffer            group.2 += %3
```

The second loop takes about 20 instructions per row, if the group is in its own slot.

Source: `crates/compiler/src/build/groups.rs` and `states.rs`, `crates/runtime/src/groups.rs`

## Against DuckDB and DataFusion

DuckDB 2.0.1 and DataFusion 56.0.0 with default settings. Best (median) of 9 runs in ms, and "speedup" compares with the better of the two. Each query has at least one aggregate, and a `HAVING` that only leaves a few groups. Otherwise this would measure how fast each engine prints them.

20M rows of synthetic data, with 32-bit keys unless noted otherwise:

| Keys | Source | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|
| 1,000 groups | memory | 15.0 (15.0) | 12.0 (12.0) | 4.3 (4.4) | 2.8x |
|  | Parquet, plain | 31.0 (31.0) | 30.0 (31.0) | 13.1 (13.2) | 2.3x |
| 2M groups | memory | 139.0 (144.0) | 134.0 (137.0) | 24.1 (24.5) | 5.6x |
|  | Parquet, plain | 178.0 (183.0) | 164.0 (170.0) | 32.0 (32.9) | 5.1x |
|  | Parquet, delta-packed | 179.0 (182.0) | 150.0 (154.0) | 28.6 (29.0) | 5.2x |
| 2M groups, 10% pass a filter | Parquet, delta-packed | 44.0 (45.0) | 36.0 (36.0) | 11.9 (12.7) | 3.0x |
| Half of the rows in one group | memory | 102.0 (106.0) | 139.0 (145.0) | 29.7 (30.1) | 3.4x |
|  | Parquet, plain | 136.0 (138.0) | 173.0 (176.0) | 44.1 (44.8) | 3.1x |
| All distinct | memory | 201.0 (203.0) | 155.0 (163.0) | 46.1 (47.2) | 3.4x |
|  | Parquet, plain | 228.0 (230.0) | 183.0 (193.0) | 55.2 (55.8) | 3.3x |
| All distinct, sorted, 64 bits | Parquet, delta-packed | 151.0 (153.0) | 150.0 (162.0) | 46.7 (47.0) | 3.2x |
| 10% nulls in keys, 90% in values | Parquet, delta-packed | 229.0 (234.0) | 178.0 (181.0) | 65.6 (66.6) | 2.7x |
| 100,000 groups, half in one, and 128-bit sums | Parquet, delta-packed | 90.0 (94.0) | 78.0 (81.0) | 35.8 (37.0) | 2.2x |
| Two keys, one of them skewed | Parquet, delta-packed | 104.0 (106.0) | 167.0 (172.0) | 50.0 (50.6) | 2.1x |

Real data:

| Keys | Source | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|
| TPC-H `lineitem` by order, 1.5M groups | from DuckDB | 34.0 (35.0) | 30.0 (30.0) | 13.4 (13.6) | 2.2x |
|  | from PyArrow | 42.0 (45.0) | 36.0 (37.0) | 14.9 (16.0) | 2.4x |
| TPC-H `lineitem` by supplier and line, 70,000 groups | from DuckDB | 29.0 (30.0) | 25.0 (26.0) | 8.3 (8.7) | 3.0x |
|  | from PyArrow | 31.0 (32.0) | 22.0 (24.0) | 9.0 (9.4) | 2.4x |
| ClickBench by region, 4,583 groups | 10 files | 21.0 (22.0) | 20.0 (21.0) | 6.5 (6.6) | 3.1x |
| ClickBench by user, 1.8M groups | 10 files | 29.0 (30.0) | 27.0 (28.0) | 11.8 (12.7) | 2.3x |
| ClickBench by two keys, nearly all distinct | 10 files | 131.0 (135.0) | 95.0 (100.0) | 33.8 (36.0) | 2.8x |

**It's 2.1 to 5.6x faster on all 21 queries.** The lead is largest with many groups that repeat a few times.

With 100M distinct 32-bit keys in a delta-packed file, it takes 234 ms (median: 247), against 967 ms (982) in DuckDB and 989 ms (1,157) in DataFusion.

Source: `cargo bench -p cli -- group`. The script for 100M keys wasn't kept.

## Against the prototype

The goal was to be within 10% of the prototype's adaptive strategy. Both ran in the same process, taking turns, on 20M rows. Best (median) of 15 runs in ms:

| Keys | Source | Engine | Prototype |
|---|---|---|---|
| 1,000 groups | memory | 4.4 (4.4) | 4.3 (4.3) |
| 2M groups | memory | 24.0 (24.3) | 26.3 (28.6) |
| | Parquet, plain | 32.0 (33.2) | 39.4 (41.7) |
| | Parquet, delta-packed | 26.4 (27.5) | 31.7 (33.8) |
| Half of the rows in one group | memory | 27.7 (28.5) | 31.4 (31.9) |
| All distinct | memory | 43.8 (44.4) | 49.8 (51.4) |
| First all distinct, then a single one | memory | 32.3 (35.4) | 35.3 (36.5) |

The engine does more than the prototype: it parses SQL, compiles, handles nulls, and its sums can't overflow. From Parquet, part of the gain is the [faster Snappy](20261223-snappy-experiments.md#1-a-faster-loop). The script wasn't kept.

## What made it faster

- **Not branching on whether a group is new.** If a slot is empty, the key has to be stored there, and otherwise compared. With half of the rows in one group and the others mostly new, the CPU can't predict which one it is. Always storing the key avoids the question, and took that case from 34 to 28 ms. But with few groups, where it's easy to predict, it's 13% slower. So there are two versions of the code, and a thread switches to this one once its table was full for the first time.
- **Splitting large partitions again.** Merging 20M distinct keys used tables of 4 MB per thread, which don't fit in the cache for all ten threads. Splitting partitions until a table takes at most 512 KB took it from 55 to 44 ms. With 100M distinct keys it matters more: 234 instead of 398 ms.
- **Using null counts.** Many columns are [declared as nullable but have no nulls](20261223-file-formats.md#how-parquet-stores-values), and the footer says how many there really are. Without any, groups need no null bits and no separate counts. With 100M distinct keys, that took it from 280 to 234 ms, and from 2.9 to 2.0 GB of memory.
- **Trying the table again.** If a table has distinct keys first and a single one later, a thread that never goes back to its table sends all of the later rows to one partition, which one thread then has to merge. Trying again took such a case from 75 to 43 ms, and merging the largest partition first, with a better estimate of its groups, to about 30 ms.

### When to give up on the table

At first, rows only went straight to the partitions from 70 groups per 100 rows on. The third slice made keys smaller, so tables hold more groups, and queries with two keys got slower. Now it's 40, together with the check for uneven partitions. On Graviton5, with 20M rows and best times in ms, for groups of 8, 16 and about 40 bytes:

| Keys | From 70 on | From 40 on |
|---|---|---|
| 1,000 | 3.8 / 5.0 / 7.3 | 3.8 / 4.9 / 7.3 |
| 20,000 | 7.8 / 9.0 / 28.4 | 7.8 / 9.1 / 18.4 |
| 45,000 | 9.0 / 23.9 / 19.0 | 9.0 / 14.7 / 18.9 |
| 80,000 | 21.1 / 14.9 / 19.2 | 11.0 / 14.9 / 19.1 |
| 2M | 17.4 / 21.2 / 26.5 | 17.5 / 21.3 / 26.5 |
| All distinct | 35.2 / 39.2 / 48.1 | 35.4 / 39.2 / 48.4 |
| 10% of the rows in one group | 21.5 / 14.1 / 19.6 | 11.2 / 14.1 / 19.6 |
| Long tail (Zipf 1, 100M keys) | 29.8 / 36.4 / 44.4 | 20.5 / 31.1 / 38.3 |
| Half distinct, then a single one | 45.1 / 40.8 / 31.4 | 21.9 / 23.5 / 28.1 |
| 60% in 3 groups, the others distinct | 23.8 / 27.0 / 33.7 | 27.3 / 29.2 / 40.8 |
| 60% in 10 groups, the others distinct | 23.5 / 26.9 / 33.7 | 23.1 / 29.2 / 40.2 |

**The last two are the price,** with up to 21% more. Tens of thousands of groups and long tails are common in real data, and a few huge groups among otherwise distinct keys are rare. An even lower threshold of 20 didn't help. The script for this wasn't kept.

### What didn't help

- **Prefetching slots while merging,** with a loop that hashes and prefetches before the one that looks up. It was 2 ms slower with 2M groups, and at best 3 ms faster with distinct keys. Splitting partitions helps far more there.
- **Fuller tables.** Filling them up to three quarters instead of half made 2M groups 4 ms slower, although the tables are smaller. Our explanation, which we haven't verified, is that more groups then end up outside of their own slot, which the CPU can't predict either.
- **More partitions from the start.** 1,024 instead of 256 are faster for distinct keys (43 instead of 54 ms), but slower with 2M groups (27 instead of 23 ms) and with a hot key (40 instead of 33 ms). Splitting only when it's needed gets both.

The scripts for these comparisons weren't kept.

## Limits

- **On Linux, it needs an allocator that keeps memory.** Otherwise it takes [twice as long](20261223-graviton-results.md#getting-memory-took-half-of-the-time-for-grouping).
- **All groups have to fit in memory.** By default they may take half of the machine's memory, and a query that needs more fails. The limit doesn't include files and buffers for decompressing.
- **More than 4 billion rows** can only be grouped if the statistics prove that all sums fit in 64 bits.
- **At most 31 key columns that can be null.**

## When memory gets scarce

**Built** on 2026-12-25. If few rows share a group, threads put rows into partitions without grouping them first. In a `GROUP BY` over a join with very many pairs, these could fill the memory, although there were few groups in the end.

- **Once a query uses more than half of its limit,** each thread merges its own partitions, one after the other, so that rows with the same group become one. The next time is when they have doubled since.
- **If a merge leaves less than a quarter,** the table of the thread may grow up to 64 MB, so that all groups fit.
- **A query that failed with a limit of 8 GB** runs in 2.2 s now, and takes 6.8 in DuckDB: a sum with an inequality over 1M rows, for 20,000 outer rows with 20 keys. (It has a [faster way](20261225-subqueries-plan.md#a-single-inequality-as-built) by now, but others don't.)
- **Without pressure, nothing changes:** 141 against 139 ms of CPU time for 10M different groups, and the same for fewer.
- **The worst case is if no two rows share a group,** and memory is scarce. That takes 2.1 times as long.

**Loose idea:** merging a single partition as a test after a while, even without pressure. The query above is faster with a limit of 1 GB than with 8, because it notices earlier that there are few groups. (Claude)

## Open questions

- How much would it help to store rows that go straight to the partitions without counts and with narrower values? The prototype did that, with 12 bytes per row instead of 16.
- Would it pay off to group by dictionary codes or, for small ranges of keys, without hashing? Both are [loose ideas](20261223-operators-architecture.md#aggregation).
- How well does this work with keys that are much larger, such as strings? It works since 2026-12-24, but other than for [ClickBench](20261224-strings-to-csv-results.md#clickbench-and-tpc-h), there are only [rough measurements](20261224-strings-and-floats-plan.md#3-grouping-by-strings).

## Tried: larger tables if all groups fit

**The start** was an odd number: 10 million rows took 15 ms with 16,000 groups, 27 with about 30,000, and 21 with 62,500 (noticed by an agent on 2026-12-26). Claude looked for the reason on 2026-12-27.

**A thread's table has at most 1 MB.** If there are only a few more groups than fit, it's filled slowly, emptied, and filled again, hundreds of times. With more groups than that, most rows go straight to the partitions. In an experiment with evenly spread keys, a table with room for all groups was much faster, although it doesn't fit into the L2 cache:

| 10 million rows, in ms | 1 MB, as today | Up to 8 MB |
|---|---|---|
| A sum, 33,000 groups | 25.7 | 10.2 |
| A sum, 125,000 groups | 33.5 | 19.3 |
| 5 values for each group, 8,000 groups | 69.4 | 14.1 |
| 5 values for each group, 33,000 groups | 77.1 | 26.7 |

**But in our own benchmark, it made more queries slower than faster,** so it isn't on `main`. Two versions were tried:

1. **From two points of the curve,** a thread estimated how many groups there will be, and got a larger table if they fit. 269 queries took 1% longer on average. `string_agg` with many groups took 87 instead of 47 ms, and TPC-H's Q13 29 instead of 24.
2. **With stricter rules:** a third point has to fit as well, there have to be 8 times as many rows as groups, and no texts are collected. ClickBench and the subqueries were as fast as before then. But 12 of 156 queries were still 6 to 27% slower, mostly distinct values and grouping by texts, and only 2 were faster (32 to 23, and 46 to 38 ms).

**What we learned:**

- **Whether keys are evenly spread shows in three points:** when a table is a quarter, half, and completely full. For evenly spread keys, the first point is within 1% of what follows from the other two, and the estimate within 3%. For search phrases, URLs, titles, users, and the keywords of films, it's off by 2 to 23%, or there's no end in sight. So real columns are hardly ever evenly spread, apart from numbers of customers or products.
- **A table that's larger for everybody** makes keys that keep changing up to 40% slower.
- **Sending rows to the partitions earlier,** from 15 or 25 instead of 40 new groups for 100 rows, doesn't help.
- **The experiment was too artificial.** It had no texts that are compared, no distinct values, and very many rows for each group. The benchmark should have come first.

**Still open:** why distinct values and texts get slower, although the estimate is right for them. Claude's guess is that all threads then have large tables, which have to be merged at the end, while partitions are merged one by one in the cache. And whether the gain for groups with several values, which is the largest, can be had on its own.

Source: `local/experiments/groups`, with the experiment, the simulation, both results and the patch. The commit is parked as `58fa53db1b7f`.
