# Spilling to disk

Designed on 2026-12-29. Not built yet.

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
- **Rows are narrow before they're compressed,** because the statistics say how many bits each value needs. On slow disks, [blocks are compressed as well](#step-2-compressing-blocks), with our own code.

## Blocks

Everything is written in **blocks** of about 256 KB to 1 MB: some rows as they are in memory, and then their long texts.

```
address │ rows: 4,000 groups of 24 bytes │ texts │ checksum
```

**Addresses of texts** are the only thing that isn't valid anymore after reading. Texts are copied into the block as it's written, by the kernel that copies them today (`Sorter::CopyTexts`), so rows have addresses within the block. The block also says at which address it was. After reading, a small kernel adds the difference to each address, and generated code works on the rows as if nothing had happened. That's cheaper than DuckDB's way, which keeps a list of all pages with texts, and only texts that are still needed are written.

**One file for each query,** which is deleted right after it's created. It exists until we close it, also if the process is killed, so no files are ever left behind, and nobody else can change it. Space is given back as soon as a partition is read, by punching holes.

**Writing:** a thread that has a full block hands it to an IO task, and goes on. Blocks on their way count towards the limit. If there are too many, the thread waits for one of them, so a slow disk slows down the query and doesn't fill the memory.

**It goes through the page cache,** because our limit is half of the memory by default, so there's usually room for that. On the Linux machine, 1 GB took 0.2 s like this, and 8 s when it was written directly. So a small overflow never waits for the disk. For much more, writing directly could be better, which step 1 measures.

**Errors:** a full disk or a failed read is an error with the folder in it, and the query ends. The checksum makes sure that a broken disk can't give us a wrong address. It should cost far below 1%.

## When it starts

- **At three quarters of the limit,** which is a guess for now. The rest is for merging, and for blocks on their way. `QueryMemory` already knows what's used, and is asked whenever a new chunk is needed. That's the only place that changes, so generated code stays the same, and there's no new check for each row or batch.
- **Which partitions:** the last ones, and the same for all threads. A shared number says from which partition on they go to disk. If memory gets scarce again, it's lowered by as many as needed. So with a tenth too much, only about a tenth is written.
- **Everything that takes memory shares one limit.** A query that groups rows, sorts and joins at once has all of them react to the same number. Nobody gets a fixed share.

## Step 1: groups

1. Under pressure, a thread merges its partitions, as today. If that leaves more than a quarter, the last partitions go to disk.
2. From then on, full chunks of these partitions are written right away.
3. At the end, partitions in memory are merged first, which gives back memory. The others are read ahead while that happens, so threads rarely wait.
4. A partition on disk is merged piece by piece. So it only needs memory for its different groups, and not for all that was written.
5. If even these are too many for a thread's share, the partition is split by the next bits of the hash, and written again. With 256 partitions, 8 threads and 1 GB, that takes more than about 16 GB of groups.

**With a small limit, there are fewer partitions,** because each thread needs room for a batch in each of them. That's 256 × 100 KB for groups of 24 bytes, so 200 MB for 8 threads.

**Texts of a result** are copied, because those of a block are gone after its partition. `Results` can do that already.

**Not at first:** `string_agg` and `array_agg`. Their groups have addresses of many pieces, which are only put together at the end. Until then, these have to fit.

## Step 2: compressing blocks

**The disk of the Linux machine only does 130 MB/s,** no matter how many threads write, and reads 100 to 120. That's normal for a virtual machine in AWS that doesn't pay for more. A MacBook does several GB/s, and so do machines with their own SSDs. So how much is written decides about everything on some machines, and hardly matters on others.

- **Each block is compressed as much as pays off at the moment.** Threads measure how long they wait for writes, and how long compressing takes. That goes from nothing to packed bits, Snappy, and zstd, as in Umami.
- **We have all of these already,** for `COPY TO`. Our zstd makes about 200 MB/s for each core, and CSV files a third as large. So on this machine, eight cores could write as much as with a disk of 400 MB/s.
- **Rows are turned into columns within a block first,** with a kernel for exactly their fields. Then equal bytes are next to each other, and numbers can be packed by the smallest and largest one of the block. Umami compresses rows as they are.

## Step 3: sorts

1. Once memory is scarce, a sample of the rows so far and the bounds in the footers give splitters for up to 256 ranges. Rows are moved to their range, and the last ranges are written.
2. All rows after that go to their range right away.
3. At the end, one range after the other is read, sorted by all threads as today, and passed on.

**If later rows are different,** for example in a table that's sorted by time, a range can get far too large. Then it gets more splitters while the query runs. What's already on disk stays there, and is split when it's read. So each row is written once, or twice in the worst case.

**The result has to go somewhere while it's made.** `COPY ... TO` already takes rows part by part, so it gets them in order, and printing should work in the same way. Otherwise, a sorted table wouldn't fit into memory at the end.

**Window functions** sort by the keys of their partitions first. So ranges only end between two of these, and each range is calculated on its own. A single window partition still has to fit, and so does everything in windows without `PARTITION BY`.

## Step 4: joins

1. A table that's stored and doesn't fit is split by the hash of the key by which others find it. The first partitions stay in memory.
2. The next table is read as usual. If a row's partition isn't there, but the Bloom filter has its key, the row is written with everything that's still needed of it, also with the numbers of its matches in other tables, which stay in memory. If the filter doesn't have the key, there's certainly no match, so the row is left out, or goes on without one in a `LEFT JOIN`.
3. Then come further rounds, each with as many partitions as fit. For groups and everything else after the join, they're like further tables of a `UNION ALL`, which works today.

**Only one table of a stage is split.** All others stay in memory, so their row numbers stay valid. If two don't fit, the planner runs the first join on its own, and stores its result on disk, split by the key of the second one. It already plans again after each part, with exact sizes.

**That works for all joins with an equality,** also outer ones, `EXISTS`, and joins by time, because everything about a key is in one partition. Without an equality, tables still have to fit.

**Later:** results that are stored between the parts of a statement, such as a `WITH` that's used twice. They'd be blocks as well.

## Tests

- **An option says from how much memory on it spills.** With 0, every full chunk is written. The whole end-to-end suite runs like that, and all random tests about groups, sorts, joins and subqueries get it as one more way to run a query.
- **Tiny limits:** each query of the suite with the smallest limit that it can have, also with tiny blocks and few partitions, so that partitions are split again.
- **A fake disk** that's full after some bytes, fails at any read or write, takes long, or returns broken bytes. Each of these has to end with a clear error.
- **After each test,** also a cancelled one: no memory counts anymore, the folder is empty, and no file is open.

## Measuring

- **How time grows as memory shrinks:** the same query with 100, 75, 50, 25 and 10% of the memory that it needs, next to DuckDB and DataFusion with the same limit. The goal is that there's no step: the time in memory, plus what the disk needs for the bytes that didn't fit.
- **On this machine, the disk is so slow that it hides everything else.** So CPU time and bytes on disk count as well, and a folder in memory stands for a very fast disk.
- **TPC-H at scale factor 10,** which takes 4 GB of the 37 that are free. `GROUP BY l_orderkey` has 15M groups, `ORDER BY l_extendedprice` 60M rows, and Q9, Q18 and Q21 have the largest joins.
- **Without the flag,** all benchmarks have to take as long as before. With it, and enough memory, too.

## Open questions

- **Where to?** I'd ask for a folder, as in `sqlasm --spill /mnt/fast "..."`. `/tmp` is in memory on many Linux systems, so a default there would do the opposite. If a query fails for lack of memory, the message mentions the flag.
- **How much of the disk?** DuckDB takes up to 90% of what's free. I'd have no limit at first, because the file is gone when the query ends.
