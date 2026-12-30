# Spilling to disk

Designed on 2026-12-29.

| Step | State |
|---|---|
| 1. Groups | Built, see [below](#step-1-groups-built). [How it works](../architecture/grouping-and-sorting.md#groups-on-disk) is in the architecture |
| 2. Smaller blocks | Built, see [below](#step-2-smaller-blocks-built) |
| 3. Sorts and window functions | Not started |
| 4. Joins | Not started |

**To continue,** start with [what step 1 leaves open](#what-step-1-leaves-open). `runtime/src/spill/` knows nothing about groups, so sorts and joins can use it as it is: it writes rows with their texts, reads them again, and waits for the disk.

**Goal:** groups, sorts and joins that don't fit into the memory limit still finish, and take only as much longer as the disk needs for what didn't fit. It's behind a flag that's off by default. ([Kuba](../clarifications.md#planning-and-running-queries)) Without it, nothing gets slower.

## What others do, and why

| | How it writes | What it's good at |
|---|---|---|
| [DuckDB](https://duckdb.org/2024/03/29/external-aggregation) | Groups and rows of joins are always in pages of 256 KB, split by hash. A buffer manager writes any page that nobody uses at the moment, last partitions first | No cliff: only pages that don't fit are written |
| [Umami](https://www.cs.cit.tum.de/fileadmin/w00cfj/dis/papers/umami.pdf), from TUM | Starts without partitions. Whoever needs a new page and has no memory left first splits by hash, and then writes. Compresses more if the disk is the bottleneck | As fast in memory as without it. Always splitting made TPC-H up to 5 times slower |
| [DuckDB's joins](https://www.vldb.org/pvldb/vol18/p2748-kuiper.pdf) | Joins as many partitions as fit while the other table is read. Rows for the others are written, and joined in further rounds | Most rows are never written if most of the smaller table fits |
| [DuckDB's sort](https://duckdb.org/2025/09/24/sorting-again) | Each thread sorts large runs, which are merged at the end | Any order of the input |
| [ELSAR](https://arxiv.org/abs/2305.05671) (abstract) | Splits rows by ranges of the key first, and sorts each range. Nothing is merged | Up to 1.65 times as fast as the best other sort on SSDs |

**What they agree on:** decide while the query runs, and only where memory is taken anyway. Estimates are too often wrong. And write single partitions, never everything at once.

## Where we go further

- **We group more before anything is written.** If memory gets scarce, each thread [merges its partitions](../architecture/grouping-and-sorting.md) today, and only keeps groups. Only if that doesn't free enough, it's worth writing. DuckDB and Umami write what a small table in the cache had, so the same group can be written many times.
- **Sorts split by ranges, and the footers say which ones.** That's how we [sort in memory](../architecture/grouping-and-sorting.md#how-sorting-runs) already. Ranges that fit stay in memory and are never written, nothing has to be merged, and a `LIMIT` or `OFFSET` only reads its own ranges.
- **Rows without a match are never written.** The Bloom filter of a stored table knows all of its keys, also of the partitions on disk. In DuckDB's paper, each row is written whose partition isn't there.
- **Each pair of partitions chooses its own side.** Once both are on disk, their exact sizes are known. So the smaller one is stored, whichever table it's from. We can already store either side of all joins.
- **Rows are narrow before they're compressed,** because the statistics say how many bits each value needs. [Blocks get even smaller](#step-2-smaller-blocks-built) before they're written, with our own code.

## Blocks

Everything is written in **blocks** of about 256 KB to 1 MB: some rows as they are in memory, and then their long texts.

```
address │ rows: 4,000 groups of 24 bytes │ texts │ checksum
```

**Addresses of texts** are the only thing that isn't valid anymore after reading. Texts are copied into the block as it's written, by the kernel that copies them today (`Sorter::CopyTexts`), so rows have addresses within the block. The block also says at which address it was. After reading, a small kernel adds the difference to each address, and generated code works on the rows as if nothing had happened. That's cheaper than DuckDB's way, which keeps a list of all pages with texts, and only texts that are still needed are written.

**One file for each run of a query.** On Linux, it never has a name (`O_TMPFILE`), and elsewhere it's deleted right after it's created. Only its owner could open it. It exists until we close it, so no files are ever left behind, also if the process is killed. A partition gives its space back as soon as it's read, by punching holes. If something runs a second time, such as sums that need 128 bits or joins that are planned again, the first run closes its file before that.

**Writing:** a thread that has a full block hands it to an IO task, and goes on. Blocks on their way count towards the limit. If there are too many, the thread waits for one of them, so a slow disk slows down the query and doesn't fill the memory.

**It goes through the page cache,** because our limit is half of the memory by default, so there's usually room for that. On the Linux machine, 1 GB took 0.2 s like this, and 8 s when it was written directly. So a small overflow never waits for the disk. For much more, writing directly could be better, but that wasn't measured yet.

**`--record` and `EXPLAIN ANALYZE`** say what was written, how much, and why: `3 of 256 partitions went to disk, 1,230 MB so far, because more than 6,144 of 8,192 MB were in use`, and with compression also how much that was before.

**Errors:** a full disk or a failed read is an error with the folder in it, and the query ends. The checksum makes sure that a broken disk can't give us a wrong address. It should cost far below 1%.

## When it starts

- **At three quarters of the limit,** which is a guess for now. The rest is for merging, and for blocks on their way. `QueryMemory` already knows what's used, and is asked whenever a partition needs a new chunk. That's the only place that changes, so generated code stays the same, and there's no new check for each row or batch.
- **Which partitions:** the last ones, and the same for all threads. A shared number says from which partition on they go to disk. If memory gets scarce again, it's lowered by as many as needed. So with a tenth too much, only about a tenth is written.
- **From 88% on, threads wait for the disk** before they take more memory, as long as anything is on its way there. Otherwise, one thread takes what's left while the others wait with their blocks.
- **A sixteenth of the limit is only for writing.** A block needs a copy of its texts, so without that, a thread couldn't write anymore exactly when it has to.
- **If a reservation fails while blocks are on their way,** it waits for their memory and tries again. The IO threads give that back themselves, without going through the other blocks.
- **Nobody waits in a circle.** The IO threads wait for nothing. Threads that merge a part that was only in memory only wait for the disk. Threads with a part from disk wait for these first, and a part also ends if its thread fails or a `LIMIT` has enough.
- **Nothing is written twice for lack of memory.** A thread only writes what's enough for a block of at least 64 KB, never less to get some memory back, and it doesn't wait for others to free some. If it has written all that it can, it goes on until the limit, and then the query fails as it does today. So if the reader, other tables or a window without partitions take nearly everything, there's an error and no endless writing.
- **Everything that takes memory shares one limit.** A query that groups rows, sorts and joins at once has all of them react to the same number. Nobody gets a fixed share.

## Step 1: groups (built)

1. Under pressure, a thread merges its partitions, as before. While it does, all texts are there twice, so it only starts if there's memory for that and for a table. If more than three quarters are in use, the last partitions go to disk.
2. From then on, a thread writes one of these partitions as soon as it has a block of it, which is 64 to 512 KB with its texts.
3. At the end, partitions that are only in memory are merged first, which gives back memory. Then come the others, one for each thread.
4. If a partition needs more than a thread's share of what's left, it's merged block by block. So it only needs memory for its different groups, and not for all that was written. Partitions that never were on disk go this way as well then.
5. If even these are too many, the partition is split by the next bits of the hash, and written again. All rows of a group become a single one, so that always helps, up to 20 bits.

**Texts of `min` and `max` can belong to groups of any partition,** because better ones replace others. So they're only gone after merging, or once a thread has written all of its partitions. It does that if there's too little memory for merging.

**With a small limit, there are fewer partitions,** because each thread keeps up to a block of each. Together, these may take an eighth of the limit. With 8 threads, there are 256 partitions from 1 GB on, and never fewer than 16.

**Texts of a result** are copied, because those of a block are gone after its partition. That's also why other groupings that share these texts get copies.

**Not yet:** `string_agg` and `array_agg`. Their groups have addresses of many pieces, which are only put together at the end. Until then, these have to fit. And groups that are made before a join.

**With less and less memory,** on 30M rows with 19M different comments (TPC-H at scale factor 5, 8 threads, 2026-12-30). Each number is the time in ms, and after it how many MB were written. Everything went through the page cache, so the slow disk of this machine hardly shows here.

| | Limit | Ours | DuckDB | DataFusion |
|---|---|---|---|---|
| `GROUP BY l_orderkey, l_linenumber`, each row is a group | 8,000 MB | 196, 0 | 866, 0 | 1,191, 0 |
| | 1,000 MB | 634, 132 | 1,347, 435 | 2,536, 1,201 |
| | 500 MB | 616, 602 | 1,674, 730 | 2,175, 1,208 |
| | 250 MB | 814, 1,316 | fails | 3,119, 2,191 |
| | 125 MB | 1,205, 1,779 | fails | 4,161, 2,893 |
| `GROUP BY l_orderkey`, 4 rows each | 500 MB | 165, 0 | 461, 0 | 794, 240 |
| | 125 MB | 258, 154 | 931, 202 | 851, 431 |
| `GROUP BY l_comment`, long texts | 8,000 MB | 475, 0 | 1,908, 0 | 1,620, 0 |
| | 1,000 MB | 818, 1,036 | 2,883, 1,598 | 4,206, 1,763 |
| | 500 MB | 2,824, 2,958 | 3,861, 2,020 | 13,541, 3,717 |
| | 250 MB | 3,340, 3,597 | fails | 25,037, 5,296 |

- **The first step is the largest:** with 1,000 MB, the first query takes three times as long as in memory, although only 132 MB are written. Its CPU time goes from 536 to 1,620 ms, and why wasn't looked at yet. Merging partitions early is a likely reason.
- **With texts, we write more than DuckDB** from 500 MB on.
- **Without the flag,** CPU time is the same within 1%: 1,856 and 1,871 ms for our own queries about groups, 1,716 and 1,727 for TPC-H, 5,288 and 5,287 for ClickBench. So is memory, within 2%.

### What step 1 leaves open

- **Close to the smallest limit, a query can fail in one run and work in the next.** With 3 threads, that was 2 of about 280 runs of the test `spilling::groups_that_do_not_fit` with 24 MB, 1 of 300 with 40 MB, and none of 900 with 60 MB. The blocks that threads collect take up to 6 MB alone there. Smaller blocks would help, but nobody needs that so far.
- **`string_agg`, `array_agg`, and groups before a join** have to fit.
- **When it starts** (75%), how much it frees (12%), and the shares in `on_disk.rs` are guesses. Only the whole was measured.
- **On the M4,** nothing was tried: neither the speed nor punching holes.

## Step 2: smaller blocks (built)

**The disk of the Linux machine only does 130 MB/s,** no matter how many threads write, and reads 100 to 120. That's normal for a virtual machine in AWS that doesn't pay for more. A MacBook does several GB/s, and so do machines with their own SSDs. So how much is written decides about everything on some machines, and hardly matters on others.

1. **Rows are always split into their bytes,** and those that are the same in all rows of a block are left out. All first bytes of a number come first, then all second ones, and so on. Two kernels do that, for 16 rows at a time (`compiler/src/planes.rs`).
2. **zstd comes on top if the disk is busy anyway** for at least as long as compressing takes. The threads know that from how fast both of them were in about the last second. Then it costs nothing, because the block would only wait. And if the disk is that slow, reading less helps as well. After a block that hardly got smaller, the next 30 don't try it. (`Spill::has_time`)

**What that saves,** for blocks of three queries on TPC-H, in MB:

| | As they are | Split | zstd, without splitting | Split and zstd |
|---|---|---|---|---|
| `l_orderkey, l_linenumber`, a count and a sum | 3.0 | 1.0 | 0.7 | 0.5 |
| `l_comment`, a count and a maximum | 4.8 | 4.2 | 1.9 | 1.7 |
| `l_partkey, l_suppkey, l_shipdate`, a date and two sums | 1.1 | 0.5 | 0.5 | 0.4 |

**Splitting is worth it even without a slow disk.** It goes through 10 GB of rows in a second, and writing less to the page cache makes up for that. With 250 MB for 30M rows (2026-12-30):

| | As they are | Split | zstd if busy | Always zstd |
|---|---|---|---|---|
| Numbers | 594 ms, 1,214 MB | 431 ms, 520 MB | 476 ms, 511 MB | 898 ms, 319 MB |
| Texts | 1,466 ms, 3,180 MB | 1,110 ms, 2,829 MB | 1,088 ms, 2,711 MB | 2,982 ms, 1,306 MB |
| Dates and sums | 998 ms, 2,207 MB | 605 ms, 987 MB | 618 ms, 1,004 MB | 984 ms, 932 MB |

**With a slower disk,** simulated by waiting for each block, also when it's read, with the same limit of 250 MB:

| Speed of the disk | | As they are | Split | zstd if busy | Always zstd |
|---|---|---|---|---|---|
| 130 MB/s | Numbers | 22.1 s | 9.3 s | 6.7 s | 6.3 s |
| | Texts | 60.6 s | 52.4 s | 26.9 s | 24.4 s |
| | Dates and sums | 38.8 s | 19.1 s | 19.4 s | 19.5 s |
| 500 MB/s | Numbers | 7.4 s | 3.9 s | 3.7 s | 3.7 s |
| | Texts | 19.0 s | 19.1 s | 11.1 s | 9.9 s |
| | Dates and sums | 11.4 s | 5.9 s | 6.1 s | 5.9 s |

**Left out:** packing numbers into bits, which would save a third more than splitting for the first query, but then zstd finds hardly anything. And Snappy, because both others are better.

## Step 3: sorts

1. Once memory is scarce, a sample of the rows so far and the bounds in the footers give splitters for up to 256 ranges. Rows are moved to their range, and the last ranges are written.
2. All rows after that go to their range right away.
3. At the end, one range after the other is read, sorted by all threads as today, and passed on.

**Many rows with the same key** get a range of their own, which doesn't have to be sorted, so it's passed on block by block, however large it is.

**If later rows are different,** for example in a table that's sorted by time, a range can get far too large. Then it gets more splitters while the query runs. What's already on disk stays there, and is split when it's read. So each row is written once, or twice in the worst case.

**The result has to go somewhere while it's made.** `COPY ... TO` already takes rows part by part, so it gets them in order, and printing should work in the same way. Otherwise, a sorted table wouldn't fit into memory at the end.

**Window functions** sort by the keys of their partitions first. So ranges only end between two of these, and each range is calculated on its own. A single window partition still has to fit, and so does everything in windows without `PARTITION BY`.

## Step 4: joins

1. A table that's stored and doesn't fit is split by the hash of the key by which others find it. The first partitions stay in memory.
2. The next table is read as usual. If a row's partition isn't there, but the Bloom filter has its key, the row is written with everything that's still needed of it, also with the numbers of its matches in other tables, which stay in memory. If the filter doesn't have the key, there's certainly no match, so the row is left out, or goes on without one in a `LEFT JOIN`.
3. Then come further rounds, each with as many partitions as fit. For groups and everything else after the join, they're like further tables of a `UNION ALL`, which works today.

**Only one table of a stage is split.** All others stay in memory, so their row numbers stay valid. If two don't fit, the planner runs the first join on its own, and stores its result on disk, split by the key of the second one. It already plans again after each part, with exact sizes.

**If a single key has too many rows,** splitting by more bits never helps. So if a partition doesn't get smaller, the other side is stored. If that one doesn't fit either, it's an error. That isn't worth more work: with 1 GB and rows of 16 bytes, both sides have over 60M rows with this key, which is 4 quadrillion pairs. `EXISTS` and `IN` only store each key once, so they don't have the problem unless there's another condition.

**That works for all joins with an equality,** also outer ones, `EXISTS`, and joins by time, because everything about a key is in one partition. Without an equality, tables still have to fit.

**Later:** results that are stored between the parts of a statement, such as a `WITH` that's used twice. They'd be blocks as well.

## Tests

- **An option says from how much memory on it spills.** With 0, every full chunk is written. The whole end-to-end suite runs like that, and all random tests about groups, sorts, joins and subqueries get it as one more way to run a query.
- **Tiny limits:** each query of the suite with the smallest limit that it can have, also with tiny blocks and few partitions, so that partitions are split again.
- **A fake disk** that's full after some bytes, fails at any read or write, takes long, or returns broken bytes. Each of these has to end with a clear error.
- **After each test,** also a cancelled one: no memory counts anymore, the folder is empty, and no file is open. The space of partitions that were read has to be free before the query is done.
- **On the M4:** punching holes is another call there (`F_PUNCHHOLE`), only for whole blocks of 4 KB. All of ours are aligned to that, but it was never tried.

## Measuring

- **How time grows as memory shrinks:** the same query with 100, 75, 50, 25 and 10% of the memory that it needs, next to DuckDB and DataFusion with the same limit. The goal is that there's no step: the time in memory, plus what the disk needs for the bytes that didn't fit.
- **On this machine, the disk is so slow that it hides everything else.** So CPU time and bytes on disk count as well, and a folder in memory stands for a very fast disk.
- **TPC-H at scale factor 10,** which takes 4 GB. Only about 30 are free, and others need some of it, so all files for tests are small. `GROUP BY l_orderkey` has 15M groups, `ORDER BY l_extendedprice` 60M rows, and Q9, Q18 and Q21 have the largest joins.
- **Without the flag,** all benchmarks have to take as long as before. With it, and enough memory, too.

## Agreed

- **The flag takes a folder,** as in `sqlasm --spill /mnt/fast "..."`, and has no default. `/tmp` is in memory on many Linux systems, so writing there would do the opposite. If a query fails for lack of memory, the message mentions the flag.
- **There's no limit for how much of the disk a query takes,** because it's all given back at the end. DuckDB takes up to 90% of what's free.
