# Grouping and sorting

How `GROUP BY`, distinct counts, `ORDER BY`, `LIMIT` and window functions run. The [overview](overview.md) explains morsels and batches.

## The main idea

- **Groups and sorted rows are plain numbers,** as narrow as the statistics allow. Generated code makes, compares and merges them.
- **Each thread groups rows on its own first,** and then partitions are merged, as in [HyPer](https://db.in.tum.de/~leis/papers/morsels.pdf). But threads measure whether the first step is worth it.
- **Rows are split by key before sorting,** as in [samplesort](https://arxiv.org/abs/1705.02257). DuckDB [sorts first and then merges](https://duckdb.org/2025/09/24/sorting-again).

## How grouping runs

```sql
SELECT l_partkey, count(*) AS n, sum(l_quantity) AS q FROM lineitem
WHERE l_shipdate >= DATE '1995-01-01'
GROUP BY l_partkey ORDER BY q DESC
```

```
each thread:     filter, hash    → 3,426,687 rows in total
                 its own table   → full after about 34,000 rows
                 256 partitions  → its groups so far, then all other rows
each partition:  merge           → 200,000 groups in total, packed for sorting
all threads:     split by q      → 8 parts
each part:       sort            → rows of the result
```

That's with 4 threads and [TPC-H](../development.md#data-and-tools) at scale factor 1.

1. **Grouping in a small table.** Each thread has a hash table of up to 1 MB. With few groups, that's all until the last row is read. In a join, rows can be [grouped before the lookups](joins-and-subqueries.md).
2. **Partitioning.** A full table is emptied into 256 partitions, chosen by the first bits of the hash. Their memory comes in chunks, which are as large as what each of them probably still gets, going by how many rows are left. If it had at least 40 groups per 100 rows, 32 times as many rows go straight there, each as a group of its own. Then the thread tries its table again.
3. **Merging.** One thread merges all groups of a partition. Tables are in the order of the hashes, so what's still in them is read in place. A partition that needs more than 512 KB is split again, to stay in the cache.
4. **Going on.** The same thread applies `HAVING`, and makes rows of the result, rows to sort, or rows for another grouping.

**A group takes 16 bytes here:** 8 for the sum, 4 for the key and 4 for the count. The key has 8 in the file, but the footer says that it's at most 200,000.

- **Sums take 64 bits** if the statistics prove that they fit. Otherwise, the low and the high halves of the values have a sum each, so only the final total [can overflow](../clarifications.md#numbers). For decimals, that total has [128 bits](../../crates/compiler/src/large.rs) unless it's proven that 64 are enough. The planner decides that right before a query runs (`optimizer/large_decimals.rs`), and a join [before its last step](joins-and-subqueries.md#how-many-bits-sums-have).
- **Text keys have a hash next to them,** which is compared first. They're copied when a group is added, and then only their address moves.
- **UUIDs are two numbers,** both as keys of groups and for sorting. They become UUIDs again after the `LIMIT`. ([`optimizer/uuid_keys.rs`](../../crates/compiler/src/optimizer/uuid_keys.rs))

**If the keys have dictionaries,** rows find their group by their codes, before all of this. ([`groups/by_code.rs`](../../crates/runtime/src/groups/by_code.rs))

- **The code is the place of a group in an array,** which only has what groups keep, and nothing about their keys. Nothing is hashed or compared. Several keys share one array, with a place for each combination of codes.
- **At the end of the dictionaries,** which is usually the end of a row group, each place with rows becomes a single row, with its entries as the key. It goes to the table of the thread or its partitions, like any other row. So keys can also be calculated from such columns, and that only happens once for each place.
- **It's used if at least 1.25 rows come for each combination of entries.** The first time, a thread waits until it has seen as many rows as combinations. After that, it goes by how many rows the dictionaries before had. An array has at most 1 MB.
- **It isn't used** for numbers that a filter or an aggregate needs as well, because they can only be read once, as values or as codes. The same goes for the largest text, `string_agg`, the best row of each group, and rows of a join.

**Some queries need more:**

- **`count(DISTINCT x)`** groups by the keys and `x`, and then these groups by the keys.
- **`approx_count_distinct(x)`** is the same, and exact. Only over many rows without groups, each thread has a sketch, which is a few numbers about the hashes that it has seen. (`compiler/src/sketch.rs`) In a `SUMMARIZE`, that's always so, and quantiles are from a random sample. (`runtime/src/quantiles.rs`)
- **`ROLLUP`** groups the rows once, by all keys. Smaller sets of keys merge the groups of a larger one.
- **`string_agg` and `array_agg`** collect pieces in each thread, which are put together in the order of the table. With `ORDER BY` inside, rows are sorted. If only the first few are needed, as for `max(x, 3)`, each thread only keeps [the best ones](#the-best-row-of-each-group).
- **Medians and other quantiles** sort the rows by the keys and the value. All quantiles of a column share that, and leave one row for each group, with the value at each place. Parts without any of these places are only counted, not sorted. With few groups, a sample tells which values are close to them, and nothing else is sorted. (`runtime/src/sort/ranks.rs`)
- **`mode(x)`** groups by the keys and `x`, and counts. Then it's the best row of each group by that count.
- **`arg_max`, `first` and similar ones** keep the [best row](#the-best-row-of-each-group) of each group.

## Groups on disk

**With `--spill <folder>`,** groups can take more memory than a query may have. Without it, such a query fails. (`runtime/src/groups/on_disk.rs`, `runtime/src/spill/`)

**`--spill-limit <megabytes>`** is the most that may be on the disk at the same time, over all parts of a query, and with the temporary tables that are there. Without it, that's as much as there is. A block counts until it was read. Its space is used again after that, but each file gives it back to the system only once that's 64 MB. So the files can be that much larger.

1. **At three quarters of the limit,** some partitions are chosen, the last ones first, and the same for all threads. Only as many as needed go to disk. All others stay in memory.
2. **Threads write blocks** of 64 to 512 KB in memory: the groups of one partition, their texts, and a checksum. Groups are split into their bytes, and those that are the same in all of them are left out. If the disk is busy for longer than that takes, zstd makes blocks even smaller. IO tasks do the writing, and generated code doesn't know about it. If the disk can't keep up, threads wait for it. A sixteenth of the limit is only for that. Whoever needs more memory than what's left waits for blocks on their way, and for threads that are just about to write one. The query only fails if there are none.
3. **Partitions in memory are merged first,** which makes room. Then each thread takes one from disk, all at once if it fits into its share of the memory.
4. **Otherwise it's merged block by block,** so only its different groups need memory. If even these are too many, they're split by more bits of the hash, and written again.

**Addresses of texts change** when a block is read into other memory. All of them move by the same distance, so one number is added to each.

**`string_agg` and `array_agg` collect pieces, which can't go to disk.** If they need too much memory, they run again with [sorted rows](#sorted-groups-on-disk) instead. How it works for other sorted rows is [below](#sorted-rows-on-disk), and for joins [on their page](joins-and-subqueries.md#stored-tables-on-disk).

## The best row of each group

```sql
SELECT * FROM orders QUALIFY row_number() OVER (PARTITION BY o_custkey ORDER BY o_orderdate DESC) = 1
```

**That's a grouping, and nothing is sorted.** The same goes for `DISTINCT ON`, and for `arg_max`, `first`, `last` and `any_value`, also with an `ORDER BY` inside. (`optimizer/best_rows.rs`)

1. **A group keeps one row,** packed like the ones [that are sorted](#how-sorting-runs): the keys, then the place in the table, then the other values. Only the bits are turned around, so that larger rows are better, and a group without any row has zeros.
2. **A row is compared with that one,** usually by a single word. Only if it's better, its other values are calculated and stored. Expressions over them wait until the group is complete.
3. **Large rows aren't kept at all.** From 128 bits of other values on, a group only has the key and the place. Then the table is read again for the rows at these places, with a bit for each row. So parts of a file without any of them are never touched. (`chosen.rs`)

**Rows of a join, or from a slow source, can't be read again.** Groups keep up to 1,024 bits of them. Larger ones are sorted, as for other window functions, because that needs less memory.

**Without groups,** `SELECT arg_max(y, x)` first looks for the largest `x` as `max(x)` does, and then for the rows that have it. Both skip most row groups, going by the footers.

**If several rows have the same key,** the first one in the table wins, because the place is a part of the key. Rows of groups have no place, so there it can be any.

## How sorting runs

1. **Packing.** Each row becomes one or more 64-bit words, two here, with the keys first. Then comparing rows is comparing numbers:

   ```
   largest - q   l_partkey - 1     n        unused
   ├─ 35 bits ──┼─── 18 bits ───┼─ 23 bits ─┼────┤
   ```

2. **Splitting.** Keys from a sample cut the rows into parts of about 512 KB, and all threads move rows to their part. A very common key gets its own part, which needs no sorting. If the table is in order already, nothing moves.
3. **Sorting a part,** by a single thread. It scatters the rows by the first bits that differ, up to 20 of them. The few that are still out of place are moved one by one. If there are more, the next bits follow. For rows of more than two words, only pairs of their first word and address are moved. Then all rows are unpacked.

**Text** fills up a word with its first bytes. If these are the same, the next 7 are compared, starting where the texts differ.

**Window functions** sort by the partition and the order, and then calculate with row numbers. A sum of whole numbers over any frame is the difference of two running sums. For quantiles, a frame is a bitmap over the sorted values of its partition, and each quantile a pointer in there that moves along. (`sort/frame_values.rs`) Aggregates over whole partitions are usually a grouping that's joined with its own rows. So are texts and lists over any frame: each row has a part of the one of its partition, and two running sums say where that starts and ends. They're joined last, so that no sort copies the whole text for each row. (`front_end/running_texts.rs`)

## How `LIMIT`, `min` and `max` avoid work

- **With `ORDER BY`,** each thread only keeps the best rows. Once it has twice as many as needed, it drops the worse half. The worst one left is the **bound**, and generated code skips all rows that aren't better. If at most 1,000 rows are needed and the first key is a number, threads put their best ones together after each batch, so the bound is as good as if there was only one. Otherwise, they share the best bound that one of them has.
- **All other columns are read last,** once it's known which rows these are. `SELECT * FROM t WHERE a LIKE '%x%' ORDER BY b LIMIT 10` has two parts: the first one returns the places of the ten rows, and only reads `a` and `b`. The second one reads the rest there. That takes a part more, and the pages of `a` and `b` in these rows are read twice. So it's only done if it probably saves 32 MB, and if the table can find single rows again: Parquet and Vortex files, also on S3. (`optimizer/read_late.rs`, `runtime/src/late_columns.rs`)
- **Row groups with the best values come first,** going by the [footers](reading-files.md), and those that can't beat the bound aren't read. That needs a column as the first key, and nothing that can fail.
- **`min` and `max` do the same** if a query without groups asks for nothing else. Each of them has a bound of its own, and a row group is only skipped if none of them needs it.
- **The first groups by their keys** are found in the same way, as in `GROUP BY day ORDER BY day DESC LIMIT 7`. Adding rows to groups stays as it is, but now and then, a thread looks at the groups in its table. The 7th best of them is a bound for all rows. Threads put theirs together, because in a sorted table, each of them only has a few. No row of a group in the result is ever skipped, so these groups are complete. All others may not be. So once everything is read, those after the last bound are left out before their sums are checked or anything is calculated with them, because that could fail for only some of their rows. Without an order, it's as if there were one by the keys, starting with a number. (`build/first.rs`, `groups/first.rs`)
- **The bound of groups is a filter of its own,** which runs before other columns are read, and only once there's a bound. If it removes fewer than one in 8 rows, it pauses for a while. Up to half of them, threads measure now and then whether it's faster with or without it.
- **`LIMIT` alone** returns the [first rows](../clarifications.md#order-of-rows). A morsel stops once it has enough together with those before it. For groups, any are right.
- **`rank() <= 3`** and similar conditions only keep the best rows for each `PARTITION BY` key. For just the first one, there's [a faster way](#the-best-row-of-each-group).

## Sorted rows on disk

With `--spill <folder>`, they can also take more memory than a query may have. (`runtime/src/sort/on_disk.rs`)

1. **At three quarters of the limit,** a sample of a thread's rows gives splitters for 16 to 256 ranges of keys. From then on, threads move their rows to these ranges whenever a chunk is full. As with groups, the last ranges go to disk, and only as many as needed.
2. **At the end,** ranges come in their order. If each thread has room for one, it reads and sorts it alone. Otherwise, all threads work on the same one, as if it was the whole table. Nothing is merged, and ranges that a `LIMIT` or `OFFSET` leaves out aren't even read. Ranges in memory are the first ones, and the texts that threads have collected are gone with them. That's why all rows of the others are on disk by then, also those that don't fill a block.
3. **A range that's too large,** because later rows were different, gets splitters of its own, and is written once more. If all of its rows have the same key, it goes block by block, and nothing is sorted.

**With a `LIMIT`,** each thread usually [only keeps the best rows](#how-limit-min-and-max-avoid-work). If these could take more than a quarter of the memory limit, threads collect all rows instead, because only these can go to disk.

**The result has to fit into memory,** unless it goes [to a file](writing-files.md#how-it-runs). The same goes for window functions without `PARTITION BY`.

<a id="sorted-groups-on-disk"></a>
## Window functions, medians and texts on disk

These sort rows only to have those of each group next to each other. So with `--spill`, rows are split by the hash of their group, and not by ranges. (`runtime/src/sort/by_hash.rs`)

1. **Once memory gets scarce,** threads move their rows to 16 to 256 parts, whenever a chunk is full. All rows of a group are in the same part. As with groups, the last parts go to disk, and only as many as needed.
2. **At the end, each part is calculated as if it was all there is,** with the same code as in memory. If the parts are small, each thread takes one. Otherwise, all threads work on the same one.
3. **A part that's too large** is split again, by other bits of the hash. A single group has to fit.

**What's calculated goes on right away:** to a stored result or a file for window functions, and to another grouping for all others. Both can go to disk themselves.

## What's decided while the query runs, and from what

- **By code or by value:** how many rows there are for each combination of entries
- **Own table, or straight to the partitions:** groups per 100 rows, and whether one partition gets over a third of the rows
- **Merging partitions early:** whether over half of the memory limit is used
- **What goes to disk:** whether over three quarters of it are used, and how large each partition or range is
- **Who sorts a range from disk,** one thread or all of them: how much memory is left
- **Early filtering for `rank() <= 3`:** how many rows it removes

## What's compiled at runtime

**Pipelines are compiled for one query,** by the first thread that needs them. All threads share them, and they're dropped with the query. With few groups, nothing is compiled for partitioning.

| Pipeline | What it does |
|---|---|
| `aggregate` | Adds rows to a thread's table |
| `aggregate_new` | The same, once a table was full. Always stores the key, as the CPU can't predict if it's new |
| `partition_rows` | Appends rows to partitions |
| `by_code.rows` | Adds rows to the places for their codes |
| `by_code.places` | Adds what's at each place to the thread's table, or its partitions |
| `partition_groups` | Moves groups to partitions |
| `merge` | Adds groups to the table of a partition |
| `next` | Adds complete groups to another grouping |
| `rows` | Turns them into results, or rows to sort |
| `words` | Packs the start of each group's keys, to find the bound for the first groups |
| `output` | Unpacks sorted rows |

- **They're specialized for** the place and width of each field, which keys to compare, how each number is merged, and all constants.
- **The first three have two loops.** One filters and hashes a batch with SIMD, and the other one goes through the rows that are left. There are versions with and without nulls.
- **Without keys,** sums stay in registers.
- **Packing is code for exactly these bits.** By the footers, `q` is at most 50.00 for each of 6,001,215 rows:

  ```
  word 0 = (30006075000 - q) << 29 | (l_partkey - 1) << 11 | n >> 12
  word 1 = n << 52
  ```

**Kernels for sorting only depend on the shape of a row:** how many words it has, and how many are compared. All queries share them, until the process ends.

**Also compiled for each query:** finding where window partitions start, running sums, sliding frames, keeping their best rows, and putting texts together.

**Plain Rust** chooses the splits, and drops the worse half for `LIMIT`.

## What must never break

Mistakes here silently give wrong results, or worse:

- **Bounds are certain.** They decide how many bits a value gets. A larger one would run into its neighbor.
- **An empty slot is all zeros.** So every group has a number that's never 0.
- **Generated code doesn't check for room** in tables and in the output. The runtime makes sure that any batch fits. Only partitions can be full: then the loop stops and says for which one and at which row, the runtime adds a chunk, and the same call goes on from there. So whatever comes before that in the loop may happen twice for this row.
- **Texts stay as long as any group has their address.** Groups that were passed on to a smaller grouping set still have the ones of the larger set.
- **Nobody waits in a circle.** Threads with a partition from disk may wait until those in memory are merged. The threads that merge these only wait for the disk, and IO tasks for nothing.
- **Readers say before the entries of a dictionary go away.** Until then, groups at the places of their codes don't have their keys.
- **Places are exact,** also after filtering. Otherwise, other rows would be read for the best ones.
- **Both versions of the hash agree,** with and without SIMD. Otherwise, a group ends up in two partitions.
- **Every grouping has [hashes of its own](../../crates/compiler/src/hash.rs).** Groups come in the order of their hashes. A second grouping with the same hashes would then fill neighboring slots of its table one after the other, and need quadratic time: 27 s instead of 0.1 for 6 million groups. So a grouping gets its seed from its number, and the types don't allow anything else.
- **Equal keys have equal bits,** also `NaN`s, and 0 and -0.
- **Sorting is stable,** for window functions.

## What it can't do well

- **Everything has to fit into the memory limit,** by default half of what the machine has. Groups, sorted rows and stored tables can go to disk, but only with `--spill`.
- **Slightly too many groups for a thread's table** fill it again and again.
- **Windows with different orders** each sort and store all rows.

## Where things are

- `crates/compiler/src/build/`: `groups.rs`, `groups/by_code.rs`, `states.rs`, `best.rs`, `order.rs`, `windows.rs`
- `crates/compiler/src/`: `sort.rs`, `windows.rs`, `best.rs`, `pieces.rs`
- `crates/runtime/src/`: `groups.rs`, `groups/`, `spill/`, `sort/`, `totals.rs`, `rows.rs` (`LIMIT`)
- `crates/runtime/tests/queries/`: `grouping_sets.rs`, `windows.rs`, `string_agg.rs`, `best_rows.rs`, `spilling.rs`, `slow_storage.rs`
