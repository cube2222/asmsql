# Window functions and `ROLLUP`: detailed plan

Kuba asked for this plan on 2026-12-25.

**Status:** both [`ROLLUP`](#rollup-as-built) and [windows](#windows-as-built) are done since 2026-12-26, after Kuba answered all [questions](#choices). The design is from Claude, unless it says something else.

## In short

- **Window functions add a column to each row** that depends on other rows, such as the rank within a group, or a running total. `ROLLUP` groups by several keys, and adds subtotals.
- **Functions over a whole partition don't need any sorting.** `sum(x) OVER (PARTITION BY p)` is a grouping that's joined with its own rows, and we have both.
- **Everything with an order sorts the rows once,** by the partition and then the order, with the sorting that we have. After that, one pass over the sorted rows calculates all functions.
- **The latest row for each key,** probably the most common use, only keeps the best rows of each partition while reading, and never sorts the rest.
- **`ROLLUP` groups once by all keys,** and makes each subtotal from the groups before it, not from the rows.
- **With both, all of TPC-DS should run.** The last 21 of its 99 queries need them.

## What queries need

**All windows in TPC-DS,** found by a script:

| What | Queries |
|---|---|
| `rank()` with an order | 36, 44, 47, 49, 57, 67, 70, 86 |
| `sum` or `avg` over a whole partition, always of another aggregate, such as `sum(sum(x)) OVER (PARTITION BY c)` | 12, 20, 47, 53, 57, 63, 89, 98 |
| A running `sum` or `max`, with `ROWS UNBOUNDED PRECEDING` | 51 |
| `ROLLUP`, some with `grouping()` | 5, 14, 18, 22, 36, 67, 70, 77, 80, 86 |

- **They're simple.** There isn't a single sliding frame, no `lag`, and no `row_number`. So TPC-DS says little about what people use, and most tests and benchmarks have to be our own.
- **Q67 is the hardest:** a `ROLLUP` over eight keys, and then the best 100 of each category by `rank`.

**What else is common,** from Claude's experience and not measured: the latest row for each key with `row_number() = 1`, changes from one row to the next with `lag`, running totals, moving averages over some rows or days, and shares of a total.

## What others do

### The paper

[Leis et al. 2015](https://www.vldb.org/pvldb/vol8/p1058-leis.pdf) describe the operator in HyPer, which compiles queries as we do. We read all of it except for the appendices.

- **Sorting is nearly everything.** For `rank` over 10M rows on 6 cores, partitioning took 32 to 46 ms, sorting 139 to 198, and the function itself 6 to 12. (table 2)
- **They put the rows into 1,024 parts by the hash of the partition,** and then sort each part by partition and order. It hardly matters how many partitions there are: 197 ms with 10M of them, and 239 with a single one. (sections 3.2 and 5.4)
- **Giving each partition to one thread isn't enough.** If half of the rows are in one partition, that was only 1.9 times as fast as one thread, but 5.9 times if large partitions are split between threads. (section 5.5)
- **There are four ways for aggregates over a frame:** start again for each row, keep adding while the frame only grows, also remove what leaves the frame, or a tree of partial results, the segment tree. The first two get quadratic with sliding frames. The tree never does, and also lets several threads share one partition, but costs more for simple frames. (section 4.3)
- **They choose from the query alone,** and take the tree whenever something could get quadratic, because it's still small next to sorting. (section 4.3.5)
- **16 children per node** work well in the tree, which then takes 3.3% more memory. (section 5.8)

### DuckDB

From three of its articles, [2021](https://duckdb.org/2021/10/13/windowing.html), [2025](https://duckdb.org/2025/02/10/window-catchup.html), and [later in 2025](https://duckdb.org/2025/02/14/window-flying.html). An agent read them.

- **It follows the paper,** with 1,024 parts and segment trees. Before version 1.1, each partition had only one thread.
- **An aggregate over a whole partition** is calculated once for each partition, but the rows are still partitioned and stored.
- **Without partitions and order,** many functions run while reading, such as `row_number() OVER ()`.
- **The last row of each group is slow** with `rank`: 13 seconds in a user's example, against half a second with a join. The articles don't mention anything special for that.

### Measured today

CPU time in ms, on 20M rows and a busy Graviton5 with 4 cores, so these are rough. Ours is what we can do today, written by hand:

| | Partitions | DuckDB | DataFusion | Ours, by hand |
|---|---|---|---|---|
| `sum(x) OVER (PARTITION BY p)` | 102 | 580 | 980 | 110, as a grouping with a join |
| | 99,000, very uneven | 1,040 | 1,800 | 250 |
| | 1M | 1,890 | 2,400 | 260 |
| `rank() OVER (PARTITION BY p ORDER BY x)` | 102 | 2,230 | 4,750 | 150, only for sorting and a median |
| | 99,000, very uneven | 3,220 | 5,180 | 210 |
| | 1M | 2,000 | 5,090 | 270 |
| Running sum over everything | 1 | 2,940 | 5,110 | - |

- **The second part isn't a fair comparison,** because our sorting for a median doesn't return any rows. It only shows that the largest part of the work is fast already.

The script wasn't kept.

### What they mean

PostgreSQL 18.7, DuckDB 2.0.1 and DataFusion 56.0.0 returned the same for everything that we tried on 2026-12-25 and that they all can run: ranks with ties, default frames, `lag` and `lead`, `ROWS` and `RANGE`, nulls in the order, `ROLLUP`, and `GROUPING SETS`. So we do the same. The details that are easy to get wrong:

- **With an order, the default frame ends at the last row with the same key,** and not at the current row. So `sum(x) OVER (ORDER BY o)` is the same for all rows with the same `o`.
- **So `last_value(x) OVER (ORDER BY o)`** isn't the last value of the partition.
- **A `ROLLUP` over no rows** still has the row for the total.
- **`QUALIFY`** is a filter on window functions. DuckDB and DataFusion have it, and PostgreSQL doesn't.

**Who can do what,** tried on the same day:

| | PostgreSQL | DuckDB | DataFusion |
|---|---|---|---|
| `ROWS`, `RANGE` with numbers and days, `GROUPS`, named windows, `FILTER` | Yes | Yes | Yes |
| `EXCLUDE CURRENT ROW` | Yes | Yes | No |
| `QUALIFY` | No | Yes | Yes |
| `IGNORE NULLS` | No | Yes, as `lag(x IGNORE NULLS)` | Yes, as `lag(x) IGNORE NULLS` |
| `DISTINCT`, over a whole partition or a sliding frame | No | Yes | Yes |
| `median` in a sliding frame | No `median` | Yes | Yes |
| Frames whose size depends on the row | No | Yes | No |

**`row_number()` with rows that have the same key** gave another result in each of five runs in both DuckDB and DataFusion, with 3M rows in 1,000 partitions. PostgreSQL gave the same one three times, because it sorted with a single thread, but it wasn't the order of the rows in the table.

## How window functions work

### Over a whole partition

**`sum(x) OVER (PARTITION BY p)` becomes a grouping with a join:** the rows are stored, grouped by `p`, and joined with their groups, where null matches null. Without `PARTITION BY`, the groups are a single row, and it's a constant.

- **All aggregates work like that,** also `median`, `stddev` and `DISTINCT`, because it's an ordinary grouping.
- **Nothing is sorted,** and one large partition is no problem, because grouping and joins share work between threads already.
- **If the rows come from a table with few conditions,** reading the table twice could be faster than storing the rows. That has to be measured.

### With an order

1. **Rows are packed into numbers,** as for [`ORDER BY`](20261223-sorting-results.md#rows-are-large-numbers): the partition first, then the order, then everything that the query needs of the row.
2. **They are sorted by all threads.** Our sorting cuts the rows into parts of about 64K words by a sample, so a large partition is spread over many parts, and small ones share a part. That's what the paper does with hashes and a special case for large partitions, but in one step. It's also how [`median`](20261225-more-functions-plan.md#how-they-work) works.
3. **One pass over each sorted part calculates all functions** that have this partition and order. It's generated code for exactly these functions.

**A partition that goes on in the next part** is the only difficulty: the rank of its first row there depends on the parts before. So each part first says how it ends: how many rows its last partition has so far, and their sum. Going through at most 1,024 parts in order is quick, and after that, every part knows where it starts.

- **Partitions that begin in a part** don't have to wait for that. They're calculated right after sorting, while the rows are still in the cache.
- **Only the rows before the first new partition** wait until all parts before are sorted.

| Function | What the pass keeps |
|---|---|
| `row_number`, `rank`, `dense_rank` | Counters |
| `percent_rank`, `cume_dist`, `ntile` | Counters, and the size of the partition |
| `lag`, `lead`, `first_value`, `last_value`, `nth_value` | The place of another row |
| Aggregates up to the current row | The state of the aggregate, as in a group |
| Aggregates over a sliding frame | See below |

### Sliding frames

For example, `avg(x) OVER (ORDER BY day ROWS BETWEEN 6 PRECEDING AND CURRENT ROW)`.

- **Frames with a fixed number of rows** are cut into blocks as long as the frame. Within each block, the aggregate is calculated once from the left and once from the right. Every frame is the end of one block and the start of the next one, so it only takes one more step to put them together. That's a known method for `max` in image processing (van Herk, and Gil and Werman), from Claude's memory.
  - **It works for every aggregate** that can be merged, also `min` and `max`, and takes the same time for any size of the frame.
  - **Nothing is ever subtracted,** so floats stay as exact as in a normal sum. With 1e16 in one row, subtracting it later would ruin all rows after it.
- **Frames with a range,** such as `RANGE BETWEEN INTERVAL '7' DAY PRECEDING AND CURRENT ROW`, have a different number of rows each time. They get a segment tree, as in the paper.
- **`median` and `DISTINCT` in a sliding frame** need special trees, and aren't part of this plan.

### Only the best rows of each partition

`QUALIFY row_number() OVER (PARTITION BY user ORDER BY time DESC) = 1`, or the same as a filter around a subquery, only needs one row for each user.

- **Threads drop rows while they collect them,** as `ORDER BY` with `LIMIT` does. The same is being built for [subqueries with a `LIMIT`](20261225-subqueries-plan.md#all-other-subqueries-as-built) right now, so this mostly needs the rule that recognizes it.
- **It also works for `rank() <= 100`,** as in Q67. Then rows that are as good as the last one stay as well.
- **For a single row per partition,** a grouping that keeps the best row could be even faster, because it never stores the others. That needs an aggregate for the row with the largest value, which would also help [elsewhere](20261225-subqueries-plan.md#loose-ideas).

### Several windows in one query

- **The same partition and order:** one sort and one pass for all of them, also if their frames differ.
- **The same partition, where one order starts like the other:** the longer order is good for both, if the other one only needs ranks or default frames.
- **Different ones:** one after the other. Each adds its columns to the rows and stores them for the next one. In TPC-DS, only 44 and 49 need two sorts, as far as Claude can see.

### Where it fits into the engine

- **In a plan,** it's a new operator, after groups and `HAVING`, and before `QUALIFY`, `DISTINCT`, `ORDER BY` and `LIMIT`.
- **When it runs,** a window is a query of its own in the program of a statement, whose rows are stored, as for subqueries. The rest of the query reads these. So it can be within subqueries and joins, and everything after it works at once.
- **Later,** the rows can go straight on without being stored, for example into a sum. And if the query's `ORDER BY` starts like the window, they don't have to be sorted again.
- **With values from outside,** in a subquery that depends on the outer query, these are simply more keys of the partition.
- **Memory** counts towards the limit of the query, as for sorting.

## How `ROLLUP` works

`GROUP BY ROLLUP (a, b, c)` groups by `a, b, c`, then by `a, b`, by `a`, and by nothing.

1. **The rows are grouped by all keys,** as usual.
2. **Each other level is made from the level before,** by merging its groups. We do that already for [distinct counts](20261224-distinct-plan.md#how-it-works), where one grouping goes on into the next.
3. **All levels go into the same result.** Keys that a level doesn't have are null, and `grouping(a)` says whether that's the reason.

- **So the table is only read once,** and each level is about as expensive as it has groups.
- **`CUBE` and `GROUPING SETS`** work in the same way. Each set is made from the smallest one that has all of its keys, and if there's none, from the groups by all keys.
- **`count(DISTINCT x)` and `median`** can't be made from finished groups. For these, `x` becomes one more key of the first level, or the rows are read again for each level.
- **If the first level hardly makes the rows fewer,** as in Q67, the next ones still have most of the work. That's worth measuring first.

## Windows, as built

**All aggregates over whole partitions work** since 2026-12-25, also with `DISTINCT`, `median` and over groups, `QUALIFY`, named windows, and `FILTER (WHERE ...)` with and without a window.

- **It's a grouping that's joined with its own rows,** as planned. Tables in memory and Parquet files are read twice for that, and everything else is stored: JSON, CSV, files on S3, and the results of joins and groups.
- **A finished table with a single row becomes constants** instead of being joined, for all queries. That's what `OVER ()` needs.
- **Details that Claude chose:**
  - An alias from `SELECT` can't be used in `PARTITION BY`, as in PostgreSQL and DataFusion.
  - `QUALIFY` without any window function is an error, and so are two windows with the same name.
  - A window that no function uses isn't checked, as in DuckDB and DataFusion.
- **Not supported:** windows over the only group of a subquery that depends on the query around it.

**Everything with an order works as well** since the same evening: ranks, `lag` and the like, running totals, sliding frames with `ROWS`, `RANGE` and `GROUPS`, `EXCLUDE`, and `IGNORE NULLS`. All 99 queries of TPC-DS run, with the same results as in DuckDB.

- **Every row gets a number once it's sorted,** and so do its partition and the rows with the same place in the order. So nearly every function is a small calculation with these numbers, such as `row - start of the partition + 1`. Other rows are read by their number, as for `lag`.
- **Sums, counts and averages of whole numbers and decimals** are added up once over all rows. For any frame, they're the difference between two of these sums, however large it is. That's exact for them, unlike for floats.
- **Everything that can't be subtracted,** such as `max` or a sum of floats, is merged for each frame. All frames are cut at a row, the pivot: what's before it was added up backwards, and what's after it grows with the frame. So each row is merged about twice for any size of the frame, and also if the size changes. That's why `RANGE` with days doesn't need the segment tree that was planned.
- **A partition that's too large for one thread** is split. Each thread first finds out what its own rows add up to, and once these are put together in order, everybody knows where they start.
- **If a filter only needs the first rows of each partition,** such as with `rn = 1` or `rank() <= 10`, every thread only keeps the best ones for each, in a small heap. If that removes less than a third of the rows, it stops trying for a while. The filter can also be in `QUALIFY`, or around a subquery.
- **Filters on the partition** run before the window, because they remove whole partitions.
- **Aggregates over whole partitions** go along with a sort by the same partition, if there is one, instead of being grouped.
- **Functions share a sort** if their partition is the same and one order starts like the other.
- **With several sorts,** each one leaves the rows in another order for the next. So functions that go by the place in the table come first, starting with the ones with the fewest keys. That's right for all tied rows if the later keys include the earlier ones. If two orders have nothing to do with each other, tied rows go by the order that the first one leaves. The result is the same in every run, also with any number of threads. If the rows are joined with aggregates over whole partitions before, the join always reads the rows last, so that they stay in order.

**Faster than DuckDB and DataFusion on all 23 queries,** by 2.0 to 63 times. Best of 9 runs in ms, alone on a Graviton5 with 4 cores, for 20M rows from Parquet (5M with text, 10M floats):

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| Whole partitions, 100 | 91 | 222 | 27 | 3.4x |
| Whole partitions, 1M | 394 | 631 | 70 | 5.6x |
| Over everything | 185 | 39 | 10 | 3.8x |
| Different values in 100 partitions | 138 | 234 | 39 | 3.6x |
| `rank`, 100 partitions | 702 | 1,083 | 69 | 10.2x |
| `rank`, skewed partitions | 857 | 3,392 | 79 | 10.8x |
| `rank`, 1M partitions | 489 | 1,291 | 61 | 8.0x |
| `rank`, a single partition | 636 | 1,693 | 60 | 10.5x |
| `rank`, many ties | 572 | 2,028 | 61 | 9.4x |
| Running sum, skewed partitions | 1,079 | 4,951 | 104 | 10.4x |
| Running sum, a single partition | 1,217 | 5,532 | 70 | 17.3x |
| `lag`, 1M partitions | 513 | 1,113 | 58 | 8.8x |
| Average of 7 rows | 967 | 1,500 | 79 | 12.2x |
| Largest of 1,000 rows, with `ROWS` | 6,462 | 4,384 | 69 | 63.3x |
| Largest within 1,000, with `RANGE` | 5,085 | 3,976 | 115 | 34.7x |
| Five functions with the same order | 2,564 | 10,975 | 126 | 20.4x |
| Large rows | 1,235 | 3,934 | 156 | 7.9x |
| `row_number() = 1`, 100 partitions | 48 | 605 | 23 | 2.1x |
| `row_number() = 1`, 1M partitions | 255 | 1,036 | 125 | 2.0x |
| The best 10, skewed partitions | 760 | 3,188 | 62 | 12.2x |
| Partitions by text | 442 | 498 | 140 | 3.1x |
| Order by text | 520 | 683 | 187 | 2.8x |
| Running sum of floats | 620 | 1,078 | 52 | 11.9x |

Source: `cargo bench -p cli -- "windows, "`

- **The weakest cases** are the latest row of each partition, and text.
- **The running sum over one partition, and the largest of 1,000 rows,** go by a column that's in order in the file already, which makes them easier for us.
- **74 mistakes were put into the code on purpose.** The tests notice all but 5 of them now, and these can't give a wrong result.

**What Claude chose:**

- The value that `lag` returns if there's no such row gets a common type with the column. In DuckDB, 1.5 becomes 2 for a column of whole numbers.
- `nth_value` with a number below 1 is an error, and so is a running sum that doesn't fit into 64 bits.
- `RANGE` takes a plain number of days for dates, as in DuckDB and DataFusion.
- The best rows are looked for early if at most 1,000 are needed for each partition.

**Not supported,** with a clear error: `string_agg`, medians and `DISTINCT` in frames that aren't the whole partition, frames whose size depends on the row, `RANGE` with several keys or with text as the key, `ntile` with a number that isn't constant, `lag` with `IGNORE NULLS` and a distance that isn't constant, and `FILTER` for functions that aren't aggregates.

**Loose ideas for more speed,** from the agent that built them, and not measured:

- **`row_number() = 1` as a grouping** that keeps the best row of each group. That's where our lead is smallest.
- **Not reading the other columns** of a row that can't be among the best ones anymore.
- **Not storing the input** if it's in the right order already, and passing the rows straight on to what comes next.
- **One sort for `PARTITION BY a` and `PARTITION BY a, b`.** The kernels can do that, but the planning can't yet.

**Loose idea for several windows with different orders:** sort only the key and the place of each row, calculate the function, and write its value back to that place in a new column. All other columns stay where they are, and each sort starts from the order of the file. So ties would be right for free, and with wide rows, it could be faster than today, where each sort moves everything. (Claude)

## `ROLLUP`, as built

**The first step works** since 2026-12-25: `ROLLUP`, `CUBE`, `GROUPING SETS`, several of them in one `GROUP BY`, and `grouping()`. They can be used with everything else, such as `HAVING`, distinct counts, medians, joins and subqueries. With them, 84 of TPC-DS's 99 queries ran. The others needed [windows](#windows-as-built).

**It's fast** since the evening of the same day (steps 2 and 3):

- **The rows are read once,** and grouped by all keys. Every other set of keys gets its groups by merging those of the smallest set that has all of its keys. So in `CUBE (a, b)`, the groups by `a` and those by `b` both come from the ones by `a` and `b`, and the total from one of these two.
- **Threads pass groups on early** if there are too many for a small table, but many rows share a group. The next level can still make them much fewer.
- **Distinct counts and medians** work for every set. For distinct values, the value is one more key of each level. For medians, the rows are sorted once for each set.
- **A condition around it rules out whole sets.** With `WHERE k = 3`, only those with `k` are calculated.
- **A sum only has to fit into 64 bits** in the groups of the result, not in those that others are made from.
- **If no set has all keys,** rows are still grouped by all of them first. That may hardly make them fewer, as with `GROUPING SETS ((a), (b))` and many different pairs. The optimizer could choose something better there, and one function (`tree` in `build/sets.rs`) decides it.

CPU time in ms, for 20M rows (5M for text). Ours is the best of 4 runs. The others were partly measured on a busier machine, so the careful benchmark will replace this:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| Few groups | 292 | 765 | 82 |
| 1M groups | 1,056 | - | 155 |
| One large group | 873 | 2,195 | 168 |
| 3 keys, nearly all different | 2,624 | 5,520 | 597 |
| 8 keys, nearly all different | 7,578 | 3,595 | 2,068 |
| `CUBE`, few groups | 438 | 1,940 | 143 |
| `CUBE`, many groups | 1,859 | 4,415 | 426 |
| Two separate sets, many groups | 1,209 | 1,895 | 405 |
| Text | 357 | 535 | 145 |
| Text, nearly all different | 1,450 | 1,630 | 562 |
| Distinct values | 1,931 | 2,465 | 513 |
| Distinct values, nearly all different | 2,427 | 4,610 | 804 |
| Distinct values, many groups | 1,942 | 4,180 | 563 |
| Medians | 1,312 | 1,460 | 205 |

Source: `cargo bench -p cli -- rollup`, on the 4-core Graviton5

- **With few groups, `ROLLUP` costs nearly nothing:** 82 to 84 ms, and 83 for only the largest set. If nearly all rows are different, it takes about twice as long as that.
- **Which way groups take depends on the data.** If a thread's table is full and has fewer than 40 groups per 100 rows, they're passed on to the next level early. Otherwise, they go to partitions. The limit is `few_shared` in `GroupOptions`, and the tests force both ways. Whoever changes it has to check that they still do, because for some hours, no test reached the first one.
- **35 mistakes were put into the code on purpose.** 7 weren't noticed at first. The tests that were added for them found a real bug, a rare crash with the total of several sets, which was on `main` for two hours. Now only one isn't noticed, and no query can reach that place.

**Tried, but not built:** choosing the partitions by only some of the keys, so that the next level can stay in the same partition. Of 20 queries, one got 10% faster and another one 8%, but one with eight keys got 3% slower. Partitioning is cheap, and most of the time goes into hash tables, with 21 to 38 ns for each group and level, which stays the same. (The code is in commit `23c5a172`.)

**Loose idea:** with `GROUPING SETS ((a), (b))` and many different pairs, grouping by both keys first may be wasted. Both sets could read the rows instead. That needs an estimate of the number of groups, so it fits the optimizer. (Claude)

**More details:**

- **What Claude chose:**
  - `grouping` returns an `INTEGER`, as in PostgreSQL. In DuckDB, it's a `BIGINT`.
  - A total that doesn't fit into 64 bits is an error, as for every other group. PostgreSQL and DuckDB return a larger number.
  - A constant is only a key if it's written like one. So with `ROLLUP (k)`, where `k` is always 5, `coalesce(k, 5)` is 5 in the row for the total. That's the same in PostgreSQL.
  - There can be at most 4,096 sets, as in PostgreSQL, and at most 50 keys if there's more than one set.
  - `grouping` takes aliases, as in DuckDB. In PostgreSQL, that's an error.
- **Not supported:** `GROUPING SETS` directly within `GROUPING SETS`, because our SQL parser doesn't know it.

41 small queries were compared with PostgreSQL, DuckDB and DataFusion. (`scripts/semantics/compare.py groups`)

## Who builds what

Two agents, because the parts hardly overlap:

| | Windows | `ROLLUP` |
|---|---|---|
| **1** | The front end, whole partitions as a grouping with a join, `QUALIFY`, and named windows | `ROLLUP`, `CUBE`, `GROUPING SETS` and `grouping()`, simply as several groupings with `UNION ALL` |
| **2** | Ranks, `lag` and the like, and aggregates up to the current row, over sorted rows | Each level from the one before |
| **3** | Sliding frames | Distinct counts and medians |
| **4** | Only the best rows of each partition, and `EXCLUDE` | |

All of TPC-DS should run after the second step of windows, and the first one of `ROLLUP`.

## Testing

- **Random windows against DuckDB,** with all functions and frames, over data with ties, nulls, one huge partition, many tiny ones, and none at all. Also against PostgreSQL, now that we have it, because it's the gold standard for what queries mean.
- **With tiny parts,** so that partitions go over many of them, and every border is tested.
- **Every way against the others:** a sliding frame with a tree and with blocks, and the best rows with and without dropping the rest.
- **TPC-DS,** all 99 queries.

## Goals

- **All 99 TPC-DS queries run,** with the same results as DuckDB.
- **Faster than DuckDB and DataFusion** for each kind of window, with any number and size of partitions.
- **One large partition** isn't much slower than many small ones.
- **A `ROLLUP`** costs little more than grouping by all keys, if these make the rows much fewer.

## Not included

Frames whose size depends on the row, and `median` or `DISTINCT` in sliding frames. They'd get a clear error. None of them is in TPC-DS. Of the others, only DuckDB has the first one, and PostgreSQL has none of them.

## Choices

Kuba agreed to all of these on 2026-12-25:

1. **The scope:** all ranking functions, `lag` and the like, and aggregates over whole partitions, up to the current row, and over sliding frames with `ROWS`, `RANGE` and `GROUPS`. Also `QUALIFY`, named windows, `IGNORE NULLS`, `DISTINCT` over whole partitions, and `FILTER (WHERE ...)`, which we don't have for normal aggregates either. `EXCLUDE` comes last. With that, we have everything from the [table above](#what-they-mean) that PostgreSQL has.
2. **`row_number()` goes by the place in the file** if several rows have the same key, so that a query always returns the same. None of the others does that. It makes the sorted rows a bit larger, so it's only done if that costs less than about 10%.
   - **What came out of that on 2026-12-26:** with a single sort, it's free. But with two windows whose orders have nothing to do with each other, it took 2.0 to 2.6 times as long. So by this rule, tied rows go by the order that the first window leaves then. The result is still the same every time, and queries with several windows are as fast as before the fix on average. (Measured with 16 kinds of queries over 20M rows)
3. **A running sum that doesn't fit into 64 bits** is an error, even if a later row would fit again.
4. **Two agents** build this, one for each part.
