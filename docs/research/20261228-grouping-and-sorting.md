# Grouping, sorting, windows and lists

What we measured, what others do, and what we tried and dropped. How it all works today is [on its own page](../architecture/grouping-and-sorting.md).

Times are the best of several runs in ms, over 20M rows unless noted otherwise. "M4" is the MacBook Air, and "Graviton5" the AWS machine, with 8 or 4 cores. Most scripts weren't kept.

## Grouping

### What made it faster

On the M4, on 2026-12-23:

- **Not branching on whether a group is new.** If half of the rows are in one group and most others are new, the CPU can't predict it. Always storing the key took that case from 34 to 28 ms. With few groups, it's 13% slower, so a thread only changes to this version once its table was full.
- **Splitting large partitions again,** until merging takes a table of at most 512 KB: 44 instead of 55 ms with only different keys, and 234 instead of 398 with 100M of them.
- **Using null counts.** Many columns could have nulls, but the footer says that there are none. Without room for them, 100M different keys took 234 instead of 280 ms, and 2.0 instead of 2.9 GB.
- **Trying the table again** after a while: 43 instead of 75 ms if all keys are different at first, and the same later. Otherwise, one thread has to merge most of the rows.

### What didn't help

- **Prefetching while merging:** 2 ms slower with 2M groups, and at best 3 ms faster with only different keys.
- **Tables that are up to three quarters full,** instead of half: 4 ms slower with 2M groups.
- **1,024 instead of 256 partitions from the start:** 43 instead of 54 ms with only different keys, but 27 instead of 23 with 2M groups, and 40 instead of 33 with one very common key.

### When a thread gives up on its table

**From 40 groups per 100 rows on,** a full table isn't worth it, and the next rows go straight to the partitions. At first, the limit was 70. On a Graviton5, for groups of 16 and about 40 bytes:

| Keys | From 70 on | From 40 on |
|---|---|---|
| 20,000 | 9.0 / 28.4 | 9.1 / 18.4 |
| 45,000 | 23.9 / 19.0 | 14.7 / 18.9 |
| Long tail (Zipf 1, 100M keys) | 36.4 / 44.4 | 31.1 / 38.3 |
| Half different, then a single one | 40.8 / 31.4 | 23.5 / 28.1 |
| 60% of the rows in 3 groups, the others different | 27.0 / 33.7 | 29.2 / 40.8 |

**The last one is the price.** But tens of thousands of groups and long tails are common in real data, and a few huge groups among different keys are rare. A limit of 20 didn't help.

### UUIDs as keys

On 2027-01-02, on a Graviton5 with 8 cores, with 10M random UUIDs in Parquet, in ms. Before, they were texts with 36 characters.

| | As text | 16 bytes | Two numbers | DuckDB |
|---|---:|---:|---:|---:|
| `GROUP BY id`, 10M groups | 42 | 38 | 31 | 130 |
| `GROUP BY user_id`, 1M groups | 46 | 40 | 29 | 144 |
| `GROUP BY kind`, 1,000 groups in a dictionary | 8 | 8 | 8 | 44 |
| `ORDER BY id LIMIT 1 OFFSET 5000000` | 63 | 55 | 29 | 268 |
| Join of 1M users with 10M events | 63 | 44 | - | 141 |
| Join of 10M events with themselves | 102 | 86 | - | 187 |
| `id > '8...'` | 13 | 7 | - | 47 |
| `COPY` of two columns to Parquet in memory | 1,033 | 152 | - | 341 |

- **Two numbers need no access to other memory.** A text with more than 12 bytes is an address, which has to be copied with its bytes for each group, and followed to compare it. So keys of groups and sorts are both halves of a UUID, and the UUID is only put together for the rows that are left.
- **With a dictionary, they'd be slower** (11 ms) if each row calculated its halves. So rows still find their group by the code, and only the entries are split.
- **Joins still have bytes as keys.** If a file has both halves as columns of numbers, the two joins above take 36 and 73 ms instead of 45 and 84. But then the runtime has to put the keys together again for conditions that go to files and servers, such as Bloom filters. `count(DISTINCT id)` (34 ms) and `PARTITION BY id` (143 ms) could also use halves, and don't yet.

### Larger tables if all groups fit

**Tried on 2026-12-27 and dropped.** The commit is parked as `5f3a4afd`, and the results are in `local/experiments/groups`.

**The problem:** a thread's table has at most 1 MB. With slightly more groups than fit, it's filled and emptied hundreds of times. A table for all groups is much faster then, although it's larger than the cache. With 10M rows and evenly spread keys:

| | 1 MB, as today | Up to 8 MB |
|---|---|---|
| A sum, 33,000 groups | 25.7 | 10.2 |
| 5 values for each group, 8,000 groups | 69.4 | 14.1 |
| 5 values for each group, 33,000 groups | 77.1 | 26.7 |

**But it made more queries of our benchmark slower than faster.** Threads estimated the number of groups while their table filled up, and only got a larger one if all groups would fit. With the stricter of two rules, 12 of 156 queries were 6 to 27% slower, mostly distinct values and grouping by text. Only 2 were faster (32 to 23 ms, and 46 to 38).

- **Real columns are hardly ever evenly spread,** apart from numbers of customers or products. For those, the estimate is within 3%. For search phrases, URLs or users, it's off by up to 23%, or there's no end in sight.
- **A larger table for everybody** makes keys that keep changing up to 40% slower.
- **The benchmark should have come first.** The experiment had no texts that are compared, no distinct values, and very many rows for each group.

**Still open:** why distinct values and texts got slower, although the estimate was right for them. Claude's guess is that merging the large tables of all threads doesn't fit into the cache, unlike partitions. And whether only groups with several values, which gain the most, could have larger tables.

### Partitions with chunks of the right size

**Room for a whole batch in each partition was most of the memory.** Generated code used to append rows without any check. So each thread needed room for 2,048 groups in each of its 256 partitions, for every grouping, which is 25 MB for groups of 24 bytes, or more. Since 2026-12-29, the loop stops at a partition that's full, and goes on once it has a new chunk. (The process as a whole, 8 threads, TPC-H at scale factor 1 and ClickBench's files on the Linux machine)

| | Memory in MB |
|---|---|
| `count(DISTINCT l_partkey)` with `CUBE` over 3 keys | 2,600 → 851 |
| `ROLLUP` over 3 keys, with 10,000 suppliers | 1,026 → 523 |
| 4.6M different texts | 797 → 571 |
| `string_agg` for 1.5M keys | 557 → 369 |
| 200,000 keys | 213 → 157 |

**The check for each row can't be measured, but each chunk takes about 0.4 µs.** At first, chunks started with 4 KB and grew by half. That made 20,000 of them for ClickBench Q33, which took 7 to 9% longer. It only shows in processes that run several queries, because the first one has far more to do for new memory. So now a chunk is as large as what its partition probably still gets, going by how many rows are left for the thread. In CPU time for each run, if a process runs the same query again and again (2026-12-30):

| | Room for a batch | Chunks from 4 KB on | By what's to come |
|---|---|---|---|
| ClickBench Q5 | 64.1 ms, 279 MB | 65.9 ms, 186 MB | 63.9 ms, 197 MB |
| Q16 | 71.1 ms, 322 MB | 73.0 ms, 201 MB | 70.9 ms, 191 MB |
| Q32 | 85.0 ms, 561 MB | 88.4 ms, 337 MB | 86.4 ms, 359 MB |
| Q33 | 170.8 ms, 1,008 MB | 186.2 ms, 589 MB | 172.3 ms, 623 MB |

- **An estimate can be wrong,** so a chunk has at most eight times as much as what's there already, and the first one 64 KB. If a table can't tell how many rows are left, as in joins, chunks still grow by half.
- **Reserving memory for each chunk** made threads wait for each other, so they reserve 1 MB at once.
- **The first chunk always with 128 KB** was as fast, but takes as much memory as before if there are few groups.

### When memory gets scarce

Rows that go straight to the partitions can fill the memory, although there are few groups in the end. So threads merge their partitions early then. If no two rows share a group, that's in vain, and takes 2.1 times as long as with enough memory. (2026-12-25)

### Distinct counts are two groupings

**The other way is a set of values for each group.** With many small groups, that's a lot of tiny tables, and with a huge one, a single set that all threads need. Two groupings avoid both, and need hardly any new code that has to be fast.

**What didn't help:** a separate grouping for the query's other aggregates. It saved 7 to 15% with few keys and many values, and cost up to 60% otherwise. (2026-12-24)

**Exact counts were about as fast as DuckDB's approximate ones,** which use HyperLogLog, or much faster. 10M rows on a Graviton5 with 8 cores, in ms (2026-12-28):

| Different values | Groups | DuckDB, approximate | Ours, exact |
|---|---|---|---|
| 1,000 numbers | 1 | 9 | 4 |
| | 1,000 | 20 | 11 |
| | 1M | 816 | 31 |
| 1M numbers | 1 | 17 | 15 |
| | 1,000 | 26 | 26 |
| | 1M | 851 | 37 |
| 10M timestamps | 1 | **13** | 17 |
| | 1,000 | 22 | 24 |
| | 1M | 855 | 35 |
| 10M addresses, as text | 1 | 61 | 50 |
| | 1,000 | 72 | 64 |
| | 1M | 897 | 76 |

**With more different values, a sketch wins,** if there are no groups. With 100M of them, DuckDB took 58 ms, and our exact count 141. With 1,000 groups, it was 144 and 207. So without groups, we have a sketch as well from 8M rows on. Next to other jobs, but in turns:

| Different values | Rows | DuckDB | Ours, exact | Ours, sketch |
|---|---|---|---|---|
| 100M numbers | 100M | 164 | 343 | 70 |
| 10M timestamps | 10M | 44 | 49 | 10 |
| 10M addresses, as text | 10M | 158 | 151 | 79 |
| 5,000 short texts | 10M | 34 | 23 | 10 |

- **The usual error is 0.81%,** with 16,384 registers of a byte. Up to 4,096 different values, the count is exact, because each thread keeps their hashes first.
- **The result is always the same for the same values,** no matter how threads share them, because the registers have seen all values from the start.

### `ROLLUP`

- **With few groups, subtotals cost nearly nothing.** If nearly all rows are different, the query takes about twice as long as without them. (Graviton5 with 4 cores, 2026-12-25)
- **Tried and dropped:** partitions by only some of the keys, so that the next subtotal can stay in the same one. Of 20 queries, two got 8 and 10% faster, and one with eight keys 3% slower. Most of the time goes into hash tables, which stay the same.

## Sorting

### What made it faster

Random keys took 35.1 ms at first, and then 25.7: about 5 for reading and packing, 9 for moving rows to their parts, and 11 for the rest. (Graviton5 with 8 cores, 2026-12-23)

- **Finding the part of a row by its first bits.** They choose one of 8,192 ranges, with only a few splitters in each. A [tree of splitters](https://arxiv.org/abs/1705.02257) takes 10 steps for each row. That took 2.8 instead of 9.2 ms. If a few keys are huge, the logarithm of the key does the same.
- **Not moving anything if the rows are in order already:** 13.2 instead of 25.4 ms.
- **Parts of their own for very common keys:** 21.7 instead of 31.9 ms if half of the rows have the same one.
- **Sorting only rows with the same first bits by the next ones,** and not the whole part again: 53 instead of 82 ms with clusters of close numbers.

### What didn't help

- **Digits of at most 8, 9 or 11 bits** instead of 10, and moving fewer or more rows one by one.
- **Other sizes of parts.** 1 MB instead of 512 KB was up to 7% faster for most queries, but 9% slower with three keys, and 13% with 8 columns. 256 KB was 4 to 11% slower everywhere.

**Open:** the best size on the M4, whose caches are different. And whether moving rows gets faster if a few of each part are collected first, and then written at once.

### The best rows

- **Starting with the best row groups** took `LIMIT 10` from 4.6 to 0.6 ms for a sorted file, and to 1.6 for random numbers, whose smallest values differ a bit between row groups. DataFusion [does it as well](https://datafusion.apache.org/blog/2025/09/10/dynamic-filters/), and was faster before.
- **The first bound comes from all threads together.** With "the latest 100 entries of one user", a single thread takes long to find so many. That way, at most 30 of 98 row groups were read, instead of 57 to 90.
- **`min` and `max` can do the same,** if footers don't say that their bounds are exact, or if there's a filter. Several of them also work, because row groups are only skipped if none of them needs these. In ms, over 10 of ClickBench's files (Graviton5 with 8 cores, 2026-12-28):

  | | Reading everything | Best row groups first |
  |---|---|---|
  | `max(URL)` | 42 | 18 |
  | `min(URL)` | 44 | 1.6 |
  | `min(Title), max(URL), max(Title)` | 76 | 24 |
  | `min(EventDate), max(EventDate)`, which is Q7 | 1.0 | 0.8 |
  | `min(EventTime), max(EventTime)` with `URL LIKE '%google%'` | 51 | 14 |
  | `max(l_comment)`, a join of TPC-H | 16 | 7 |

  It doesn't help together with a `count` or `sum`, which need all rows.
- **Calculating columns after the `LIMIT` isn't faster** if they can't fail. Threads skip rows that aren't among the best ones before they calculate anything, so `regexp_replace` and `upper` took about the same time with a limit of 10 to 100,000 rows. With 100,000, `||` took 14% more, and `length` and `LIKE` 35 to 40%, because the whole texts have to be sorted along. Only with `QUALIFY`, `regexp_replace` was 12% faster. If something can fail, the best row groups can't come first, so there it's worth it: `CAST(s AS INTEGER) || 'x'` took 36% less time.

### The first groups by their keys

In `GROUP BY day ORDER BY day DESC LIMIT 7`, no day before the 7th best one so far can be in the result, so all of its rows can be skipped. Without an `ORDER BY`, any groups are right, so we take those with the smallest keys.

**What others do:**

- **ClickHouse** does the same, also without an order, and threads share the limit. It stops if it skips under 10% of the first 65,536 rows (the settings `enable_group_by_top_k_optimization` and `group_by_top_k_optimization_observation_rows`, tried in 27.1.1).
- **DuckDB** passes a filter [from its top-N through the grouping](https://github.com/duckdb/duckdb/blob/v2.0.1/src/optimizer/topn_optimizer.cpp) to the scan. But the top-N only starts once all groups are done, so it comes too late: in a sorted file, 98 of 98 row groups were read.
- **DataFusion** [only keeps the best groups](https://github.com/apache/datafusion/blob/56.0.0/datafusion/physical-plan/src/aggregates/optimizations.rs) in a heap if there's a single key and the order is by a single `min` or `max`, or by the key without any aggregates. So not with a `count` or `sum`.

**What we do further** is that the check is a part of the generated filter, before other columns are read. And the best row groups come first, so a sorted file is hardly read at all. CPU time in ms, with `count(*)` and `sum(v)` over 12M rows (Graviton5 with 8 cores, 2026-12-29):

| Groups | Keys in the file | `LIMIT` | Before | Now |
|---|---|---|---|---|
| 7M | sorted | 10 | 298 | 8 |
| 7M | random | 10 | 248 | 15 |
| 7M | random | 1,000 | 245 | 64 |
| 7M | sorted | 100,000 | 326 | 85 |
| 7M | random | 100,000 | 281 | 284 |
| 10,000 | sorted | 10 | 72 | 7 |
| 10,000 | random | 10 | 98 | 62 |
| 5 | any | any | 40 to 71 | the same |

In ClickBench, with 10M rows, Q18 went from 150 to 17 ms of CPU time, and from 32 to 6 ms in total. `GROUP BY URL ORDER BY URL LIMIT 10` went from 487 to 216 ms of CPU time.

**What made it work:**

- **Adding rows to groups stays as it is.** Checking every new group would have made that slower for all. Instead, a thread looks at all groups of its table when their number has doubled, or when enough rows have come that it doesn't matter.
- **Threads put together what they have.** In a sorted table, a thread only sees a few groups at a time, so it may never have as many as are needed.
- **They never wait for each other.** If another thread is putting something together right now, a thread tries again after its next batch. Waiting made a `LIMIT` of 100,000 1.5 times as slow.
- **Whether it's worth it is measured** if the filter removes between an eighth and half of the rows. With 15 groups and a `LIMIT` of 10, `count(*)` took 16% more CPU time before that, because adding a row to a group is as cheap as skipping it.
- **Threads give up on looking** if it hasn't improved the bound three times in a row. We only compare the first 8 bytes of a text, so for `https://...`, there's never a bound. Until then, that took 17% more.
- **Groups that aren't complete must not fail.** If the values of a group are the largest number, 1 and -1, its sum fits. If the last row is skipped, it doesn't. So these groups are left out before anything is calculated with them.

**Without an order, a number has to be among the keys.** Texts often start with the same bytes, and many are empty, so `GROUP BY "SearchPhrase" LIMIT 10` got slower at first.

### Quantiles

**Exact quantiles were faster than DuckDB's approximate ones,** which use a t-digest, as `duckdb_functions()` says. So `approx_quantile` is exact in ours. 10M rows on a Graviton5 with 8 cores, in ms (2026-12-28):

| | Groups | DuckDB | Ours |
|---|---|---|---|
| `median` of 1M different numbers | 1 | 96 | 10 |
| | 1,000 | 110 | 19 |
| | 1M | 255 | 34 |
| `quantile_cont` for 0.5, 0.9 and 0.99 | 1 | 116 | 12 |
| | 1,000 | 137 | 28 |
| | 1M | 270 | 49 |
| `quantile_disc` of texts | 1 | 334 | 36 |
| | 1,000 | 401 | 65 |
| | 1M | 311 | 78 |
| `approx_quantile` | 1 | 77 | 10 |
| | 1,000 | 243 | 19 |
| | 1M | 441 | 34 |
| `mode` of 1M different numbers | 1 | 52 | 16 |
| | 1,000 | 81 | 27 |
| | 1M | 140 | 42 |

- **A sample does most of it.** With up to about 8,000 groups, it gives two values on both sides of each quantile, and only the rows between them are kept. Each quantile that isn't close to another one goes through all rows once more. Ten of them took 14 ms without groups, and one took 10.
- **Each group leaves a single row,** with the values at all places. It was one or two for a median before, which took as long.
- **Fractions are exact.** With floats, 7% of 100 values are 7.000000000000001, so PostgreSQL returns the 8th one.

### Summaries of a table

`SUMMARIZE` asks for the smallest and largest value, the number of different values, the average, the spread and three quantiles of every column. As exact aggregates, these took 2.2 s of CPU time and 2.7 GB for the 16 columns of `lineitem`, because each column needs groups of its own. So counts always come from a sketch there, and quantiles from a random sample. Both have a fixed size, and nothing needs groups. On a Graviton5 with 8 cores, with debug builds and next to other jobs (2026-12-30):

| | DuckDB, CPU time | Ours | DuckDB, elapsed | Ours |
|---|---|---|---|---|
| `lineitem`, 6M rows, 16 columns | 10.6 s | 0.6 s | 2.2 s | 0.18 s |
| ClickBench, 1M rows, 105 columns | 9.5 s | 1.2 s | 5.3 s | 0.42 s |

- **Each thread keeps between 8,192 and 131,072 values of a column.** Once there are more, it throws half of them away by chance, and only takes half of the rows from then on. So a large table hardly takes longer than the aggregates that need every row. ([code](../../crates/runtime/src/quantiles.rs))
- **We take more memory for the second one,** 1.1 GB instead of 0.3, mostly for the pages of 105 columns that are read at the same time.
- **`approx_quantile` on its own stays exact up to 134M rows,** because that's as fast as a sample.

## Window functions

### What queries use

- **TPC-DS** has `rank()` in 8 of its queries, totals of partitions in 8, and a running total in one.
- **SQLStorm:** of the 4,700 queries that we may read, 2,065 have a window. 1,328 use `row_number`, 900 a rank, 7 `lag` or `lead`, and 3 a sliding frame. (Counted with `grep` on 2026-12-28)

So neither says much about frames, and tests and benchmarks for them have to be our own.

### What the paper from HyPer says

[Leis et al. 2015](https://www.vldb.org/pvldb/vol8/p1058-leis.pdf), read without the appendices:

- **Sorting is nearly everything.** For `rank` over 10M rows, partitioning took 32 to 46 ms, sorting 139 to 198, and the function itself 6 to 12. (table 2)
- **Large partitions have to be split between threads.** If one has half of the rows, that was 5.9 times as fast as a single thread, and only 1.9 times without splitting. (section 5.5) They choose parts by the hash of the partition, so that's a special case. We split by the sorted keys, and it isn't.
- **Sliding frames get a tree of partial results,** the segment tree, whenever another way could take quadratic time. (section 4.3)

**DuckDB does the same,** and splits large partitions since version 1.1. (Articles from [2021](https://duckdb.org/2021/10/13/windowing.html) and [2025](https://duckdb.org/2025/02/14/window-flying.html), read by an agent)

### Why we need no segment tree

- **Sums of whole numbers and decimals** are the difference of two running sums.
- **Everything else** is merged about twice for each row, for any size of the frame, and also if the size changes. `crates/compiler/src/frames.rs` explains how.
- **Nothing is subtracted from floats.** After a value of 1e16, later sums would be wrong, as [in DataFusion](../other_engine_bugs.md#sums-of-floats-in-sliding-frames-lose-rows).

**The largest of 1,000 rows** took us 69 ms, DataFusion 4,384, and DuckDB 6,462, though over a sorted column, which helps us. (Graviton5 with 4 cores, 2026-12-26)

### Quantiles and different values in frames

For `median(x) OVER (ORDER BY t ROWS 99 PRECEDING)`, nothing can be added up. DuckDB has two ways ([source](https://github.com/duckdb/duckdb/blob/v2.0.1/extension/core_functions/include/core_functions/aggregate/quantile_state.hpp) of 2.0.1): a skip list with the values of the frame if the first two frames share more than three quarters of their rows, and otherwise a merge sort tree over the partition, as in [Vogelsgesang et al. 2022](https://dl.acm.org/doi/10.1145/3514221.3526184), of which we only found summaries. DataFusion looks for the middle of all values in the frame again for each row ([source](https://github.com/apache/datafusion/blob/main/datafusion/functions-aggregate/src/percentile_cont.rs)).

**We use that frames never move backwards in SQL.** The values of a partition are sorted once, a frame is a bitmap over them, and each quantile is a pointer that moves by at most one bit for each row that comes in or leaves. For different values, each row knows the last and the next one with the same value. [The code](../../crates/runtime/src/sort/frame_values.rs) explains both. So the size of a frame hardly matters, and neither does whether it has a start. 6M rows of `lineitem` in the order of the file, on a Graviton5 with 8 cores next to other jobs (2026-12-30):

| | Frame | DuckDB | Ours | DuckDB, CPU time | Ours |
|---|---|---|---|---|---|
| `median(l_extendedprice)` | 10 rows | 0.90 s | 0.29 s | 2.2 s | 0.79 s |
| | 100 rows | 0.82 | 0.20 | 2.9 | 0.63 |
| | 10,000 rows | 2.7 | 0.18 | 7.9 | 0.55 |
| | 1M rows | 27.6 | 0.27 | 78 | 0.62 |
| | All rows so far | 9.8 | 0.36 | 23 | 0.57 |
| | 100 rows of each supplier | 1.5 | 0.23 | 3.0 | 0.45 |
| `count(DISTINCT l_partkey)` | 100 rows | 4.9 | 0.20 | 9.6 | 0.33 |
| | 1M rows | 5.5 | 0.22 | 11.8 | 0.35 |
| | All rows so far | 5.7 | 0.20 | 10.7 | 0.35 |
| `count(DISTINCT l_shipmode)` | 100 rows | 3.3 | 0.26 | 5.4 | 0.42 |

For comparison, `max(l_extendedprice)` over 100 rows takes us 0.06 s, and DuckDB 0.55. Small frames are the slowest ones for medians, because the next bit is further away in a bitmap with few of them.

### The first row of each partition

**DuckDB groups for `row_number() = 1`,** if there's one key in `ORDER BY`, with nulls last, and the partition only has columns ([source](https://github.com/duckdb/duckdb/blob/v2.0.1/src/optimizer/topn_window_elimination.cpp) of version 2.0.1):

- **With up to two columns** besides the partition, it uses `max` or `arg_max`.
- **With more,** the grouping only finds the file and the number of the best row. A semi join then reads the table again. With calculated columns or tables that can't be read again, all columns become a single `STRUCT` instead.
- **With two keys or `NULLS FIRST`,** it's a window that sorts.
- **`DISTINCT ON`** has an aggregate for each column, each with its own copy of the key as text.
- **Equal keys:** any row wins, and it's another one in each run.

**We group as well since 2026-12-28.** Before that, threads only kept the best rows of each partition, and sorted those. That was faster than DuckDB for random times, but not if rows come in the order of time, as events do, because every row is better than all before. 10M rows on a Graviton5 with 8 cores, in ms:

| Groups | Order in the file | Columns | DuckDB | Sorting | Grouping |
|---|---|---|---|---|---|
| 100 | Random | 10 | 84 | 36 | 22 |
| | | 50 | 516 | 269 | 155 |
| | By time | 10 | 57 | 123 | 14 |
| 100,000 | Random | 10 | 156 | 114 | 44 |
| | | 50 | 645 | 803 | 298 |
| | By time | 10 | 130 | 131 | 28 |
| 4.3M | Random | 10 | 351 | 112 | 76 |
| | | 50 | 1133 | 761 | 416 |
| | By time | 10 | 371 | 122 | 85 |

**Other queries with a best row:**

| | Groups | DuckDB | Ours |
|---|---|---|---|
| `DISTINCT ON`, 10 columns | 100 | 188 | 20 |
| | 100,000 | 457 | 40 |
| | 4.3M | 1045 | 97 |
| `arg_max(a, t)` | 100 | 28 | 11 |
| | 100,000 | 59 | 20 |
| | 4.3M | 106 | 38 |
| Four of them, two with text | 100 | 97 | 44 |
| | 100,000 | 201 | 82 |
| | 4.3M | 408 | 107 |

- **Reading large rows again** is only worth it from about 100 bits of other values on. Below that, groups keep them. Around that size, it hardly matters.
- **A bit for each row** says what to read. With a hash map from row groups to bits, and on one thread, setting 4.3M of them took about 50 ms, more than the grouping itself. A flat bitmap that all threads fill takes hardly any time.
- **Rows of a join** can't be read again. With 10 columns, grouping still takes 8 to 27% less time than sorting. With 47 columns and 4.3M groups, it needed more than 16 GB, because every row is copied before the groups of all threads are merged. Sorting needed less.
- **It makes no difference where the winners are.** In a file in the order of time, the last row of each day is on nearly every page. With 10 columns, reading them again took 46 ms, keeping them 48, and sorting 54. With 50 columns, it was 257, 294 and 312.
- **`arg_max(y, x)` without groups** took 10 ms in a single pass, and 1.7 by first looking for `max(x)` and then for its row, because both skip most row groups. DuckDB takes 22.

**An idea for later:** if all groups are known, row groups where no key is better than the worst one so far can be skipped. For events in the order of time, that would be nearly all.

### Rows with the same key

**The first of several best rows wins,** because the place in the table is a part of the key. In `arg_max` over 10M rows, that costs 0 to 3% if many rows have the same key. With timestamps, where hardly any have, the key gets a second word: 8 to 12% with 100 and 1,000 groups, and 0 to 7% with more. Without groups, it costs nothing. (8 cores, 2026-12-28)

**In DuckDB and DataFusion, `row_number()` gave another result in each of five runs** if rows had the same key. (3M rows in 1,000 partitions, 2026-12-25)

**Ours goes by the place in the table,** which is free with a single sort. But with two unrelated orders, queries took 2.0 to 2.6 times as long. So by [the rule of 10%](../clarifications.md#windows), such rows then go by the order that the first window leaves, which is still the same in every run. (2026-12-26)

## `string_agg` and `array_agg`

**`DISTINCT` is by far the most common form.** Of the 4,700 queries, 875 have `string_agg`, 662 of them with `DISTINCT`. `array_agg` is in 78, with `DISTINCT` in 72. An `ORDER BY` inside is rare, and so are all other functions for lists.

**What made them faster,** on a Graviton5 with 4 cores:

- **For many groups:** a single short text stays right in its group, and groups leave a thread's table after each morsel. That made `array_agg` with a million groups 6 times faster.
- **For a few groups with much text:** threads share them by how much text they have, and not by their number. For 100 groups with 264 MB, `array_agg` took 42 instead of 73 ms, and `string_agg` 34 instead of 40. (2026-12-27)

**The order of distinct values is expensive.** With 18M different pairs in 100 groups, `array_agg(DISTINCT x)` took 294 ms, and DuckDB 230. Finding the pairs only took 67. The rest was for the order in which the values first came, and a third of all time for loading each value from another place after sorting. That's why it [returns any order](../clarifications.md#order-of-rows) since 2026-12-28, which hasn't been measured yet. `string_agg(DISTINCT x, ', ')` still keeps the order.

## How a list is stored

**Each list is one gapless block of memory,** and the engine sees 16 bytes for it, with a length and an address. That's the same as for a text, so grouping, joining and sorting need hardly any code of their own.

**Others keep the values of many lists in one long column,** and a list is a place in it. [ClickHouse](https://github.com/ClickHouse/ClickHouse/blob/master/src/Columns/ColumnArray.h) and [Arrow](https://arrow.apache.org/docs/format/Columnar.html#variable-size-list-layout) store where each list ends. [DuckDB](https://github.com/duckdb/duckdb/blob/v2.0.1/src/include/duckdb/common/types.hpp) stores a place and a length, so lists can change their order without moving values.

**But for stored rows and keys of groups, they need blocks as well.** [ClickHouse](https://github.com/ClickHouse/ClickHouse/blob/master/src/Columns/ColumnArray.cpp) (`serializeValueIntoArena`) and [DuckDB](https://github.com/duckdb/duckdb/blob/v2.0.1/src/common/types/row/tuple_data_scatter_gather.cpp) copy each list into one, and Arrow has a [format for rows](https://docs.rs/arrow-row). So they have two formats, and we only have the second one.

| | Gapless blocks | One long column |
|---|---|---|
| Grouping, joining, sorting, storing | The same code as for texts | Has to be built for lists |
| Going over all values of all lists | One jump for each list | Fastest |
| Reading from Parquet | Each list is put together | Values can stay in the page |

**Our weak spot is reading lists only to go over them once.** So `unnest`, `cardinality(a)`, `a[1]` and `= ANY(a)` work right on the values of the Parquet page, without putting lists together.

### Lists of structs, and maps

These are several lists with the same lengths, one for each field, or one for the keys and one for the values. Measured on 2026-12-29 on the Linux machine with 8 cores, while other things were running there. So these are CPU times in ms, the best of several runs:

| | Ours | DuckDB |
|---|---|---|
| **1.5M orders with 6M items, 10 fields each** | | |
| `unnest`, and the sum of a field | 9 | 772 |
| Two fields | 45 | 789 |
| Groups by a field | 60 | 854 |
| `items[1].price` | 37 | 696 |
| `list_transform` that calculates with one field | 59 to 93 | about 750 |
| With two fields | 128 | 793 |
| With three fields | 166 | 794 |
| `array_agg` of all structs | 142 | 826 |
| **2M maps with 4 to 8 texts** | | |
| `map_contains(m, 'a')` | 29 | 207 |
| All keys with `unnest`, and groups by them | 44 | 343 |
| Keys with their values | 230 | 396 |
| `m['a']` | 57 | 212 |
| `m['a']` if no map has the key | 44 | 195 |
| `n[7]`, where both are numbers | 48 | 150 |

DuckDB takes nearly as long for one field as for two, so it probably reads all ten. We only read those that a query needs.

**`m['a']` never makes a list.** The keys say at which place the wanted one is, and the reader for the values gets these places, one for each row. It only decodes the values there, or a whole chunk of 2,048 if at least one in 8 is wanted. Before that, the list of all values was put together only to take one of them, which took 156 ms. The same reader is behind `a[1]`, which went from 20 to 12 ms, and `a[p]` with a column, from 30 to 19 ms.

**Picking single values has to be rare to pay off.** The first version always collected the wanted ones, sorted them and only decoded these. For three of four values in a list, as in `a[1] + a[2] + a[3]`, that took 100 ms, and decoding all of them 20 ms.

**A lambda goes over all fields together.** The second field is a list of its own with the same length, so its values are taken apart in the same steps as those of the first one. Looking up each of them by its place took 166 ms for two fields, and it's 128 ms now.

**What's left in lambdas** is that lists are made from the values of the file, and taken apart again. With two fields, 75% of the time is in eight different kernels, which each go over all values once. `unnest` reads the values directly, and takes 45 ms for two fields.

### Long columns as a second format

**An option for later,** which Kuba wants to keep. Lists would stay in long columns while they're read and calculated with, and only become blocks for groups, joins and stored rows. That would help queries that go over many short lists after a join, or right after `array_agg` has made them. The price is a second version of each function, and converting between the two.
