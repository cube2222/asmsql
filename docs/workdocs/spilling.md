# Spilling to disk

Designed on 2026-12-29.

| Step | State |
|---|---|
| 1. Groups | Built, see [below](#step-1-groups-built). [How it works](../architecture/grouping-and-sorting.md#groups-on-disk) is in the architecture |
| 2. Smaller blocks | Built, see [below](#step-2-smaller-blocks-built) |
| 3. Sorts | Built, see [below](#step-3-sorts-built). [How it works](../architecture/grouping-and-sorting.md#sorted-rows-on-disk) is in the architecture |
| 4. Joins | Inner, left and full joins, `EXISTS`, `NOT EXISTS` and `IN` are built, see [below](#step-4-joins). [How it works](../architecture/joins-and-subqueries.md#stored-tables-on-disk) is in the architecture |
| 5. Results between parts | Built, see [below](#results-between-parts) |
| 6. Window functions, medians, and texts and lists of groups | Built, apart from windows without `PARTITION BY`, see [below](#step-6-rows-that-are-sorted-by-group). [How it works](../architecture/grouping-and-sorting.md#sorted-groups-on-disk) is in the architecture |

**To continue,** start with what's left open in [step 1](#what-step-1-leaves-open) and [step 3](#what-step-3-leaves-open). `runtime/src/spill/` knows nothing about groups or sorting, so joins can use it as it is: it writes rows with their texts, reads them again, waits for the disk, and chooses what goes there (`Chosen`).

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
- **Several tables on disk don't mean that rows are written several times.** Rows can be sorted by the partitions of all tables at once, if that moves fewer bytes.
- **Rows are narrow before they're compressed,** because the statistics say how many bits each value needs. [Blocks get even smaller](#step-2-smaller-blocks-built) before they're written, with our own code.

## What's left to do

Everything is built. What's missing are the last measurements, and then notes in place of this page.

**All kinds of queries, with the same disk for both.** 30M rows (TPC-H at scale factor 5, 8 threads, 2027-01-01 and 2027-01-02). Times are in ms, from a single run on the real disk, while other jobs ran. Ours are from `2a6379a5`. An empty cell hasn't been measured.

| | Ours, 100 MB | 400 MB | 1,000 MB | DuckDB, 100 MB | 400 MB | 1,000 MB |
|---|---|---|---|---|---|---|
| groups | 848 | 322 | 129 |  |  |  |
| string_agg | 11,136 | 2,013 | 2,429 | 31,794 | 8,266 | 5,704 |
| string_agg ordered | 4,837 | 2,666 | 2,209 | fails | fails | fails |
| array_agg | 2,116 | 1,498 | 1,663 | fails | 1,317 | 742 |
| count distinct | 635 | 501 | 233 |  |  |  |
| median | 849 | 514 | 359 | fails | fails | fails |
| median of all | fails | fails | 118 | fails | fails | 660 |
| mode | 759 | 628 | 311 |  |  |  |
| arg_max | 323 | 252 | 188 |  |  |  |
| max of 3 | 1,708 | 1,145 | 1,024 | fails | fails | 753 |
| latest row | 440 | 361 | 309 |  |  |  |
| latest 3 rows | 5,398 | 1,523 | 1,483 | fails | 18,859 | 7,122 |
| rollup | 662 | 481 | 467 |  |  |  |
| sort to result | 19,594 | 10,414 | 5,139 |  |  |  |
| sort, large offset | 1,491 | 812 | 1,047 |  |  |  |
| all rows | 4,112 | 3,634 | 3,355 |  |  |  |
| window by key | 3,395 | 394 | 446 |  |  |  |
| window without keys | 9,717 | 5,092 | 2,324 | fails | 17,673 | 12,577 |
| window, few large parts | fails | fails | fails | fails | 26,672 | 11,684 |
| sum of all | 306 | 20 | 20 |  |  |  |
| temporary table | 971 | 881 | 647 | 1,935 | 1,513 | 1,117 |
| summarize | 5,609 | 916 | 1,005 |  |  |  |
| join | 7,866 | 13,577 | 12,484 |  |  |  |
| anti join | 2,196 | 1,812 | 1,572 |  |  |  |
| full join | 2,692 | 1,755 | 2,187 |  |  |  |
| one very large key | 268 | 118 | 107 |  |  |  |
| one very large key, left | fails | fails | 756 | fails | fails | 1,376 |
| inequality | 3,468 | 1,502 | 1,699 |  |  |  |
| period | 432 | 266 | 233 |  |  |  |
| asof | fails | fails | fails | fails | 9,181 | 6,291 |
| recursion | fails | fails | 73 | 2,078 | 1,605 | 655 |
| distinct recursion | fails | fails | 714 | fails | fails | fails |
| groups of a join | fails | 309 | 176 | fails | 2,109 | 805 |
| groups before a join | 1,343 | 969 | 506 |  |  |  |
| intersect | 23,971 | 20,334 | 2,411 |  |  |  |
| result used twice | 5,451 | 2,654 | 3,798 |  |  |  |
| result sorted and used twice | 3,390 | 2,827 | 2,200 | fails | 5,463 | 4,998 |

**Still to measure:**

- **The 21 empty rows for DuckDB,** each kind in a job of its own or a few together: `scripts/heavy.sh python3 local/experiments/spilling/s87.py duckdb 'groups;mode' 100,400,1000`. The names are the ones in the table. `s87r.py asmsql-2a6379a5 '<names>' 100,400,1000` does the same for our program in that folder, with our files on the real disk. Both write to `duck-spill` and `our-spill` there, which can be deleted afterwards.
- **How many queries of TPC-H and TPC-DS fail,** because the table in the [notes](../research/20261231-spilling.md) is from before window functions could use the disk. Q51 and Q67 of TPC-DS are the interesting ones: `nd=1 LIMITS=100,400 TOOL=<program> scripts/heavy.sh python3 local/experiments/spilling/fails.py tpcds 1 25`, in four parts, and `tpch 1 22` with `LIMITS=50,100`. `nd=1` leaves out DuckDB, whose numbers are in the notes already.
- **All queries with everything on disk** once more, because sorting and windows have changed: `scripts/on_disk.py`. Of SQLStorm, these parts never finished for lack of memory: 27 of `storm-tpch`, and 7, 10, 15, 17, 19, 29, 30 and 31 of `storm-job`. `AT_ONCE=1` may help.
- **A few of ours again,** because single runs differ a lot: `one very large key` with 400 MB took 118 ms in the table, and 1,575 ms when it was repeated. Maybe the file wasn't in the cache of the system then, but that wasn't checked.
- **Is `join` really slower with more memory?** It took 7.9 s with 100 MB and 12 to 14 s with more. That's from one run each, so it may just be the disk.

**For the notes,** `local/experiments/spilling/more.md` has what we learned, and ideas. `notes.py <more.md> <result>` puts the page together from that and from here, once `more.md` has the missing pieces `which`, `fits`, `windows` and `results`. When this page goes, these links have to change: in `references.md`, in the notes about [reading files](../research/20261228-reading-files.md) and [spilling](../research/20261231-spilling.md), and in the [choices](choices-to-review.md).

### What still has to fit into memory

With `--spill`, most of these say what it is (`MustFit` in `limit.rs`):

| | What the error says |
|---|---|
| Window functions without `PARTITION BY` that can need any other row, such as `nth_value` or `sum(x) OVER ()`, or that have different orders | All rows have to fit |
| A single partition or group with too many rows. DuckDB can do that: two partitions of 15M rows each work there with 400 MB, and fail with 1,000 MB here | How many rows it has |
| Rows with the same place in an order, for `rank` and others | How many they are |
| `median`, `string_agg` and the like without `GROUP BY` | All values have to fit |
| All rows of a recursion. DuckDB needs less for `UNION ALL` | All rows have to fit |
| Joined tables of an `ASOF JOIN`, and of other joins that can't use the disk | The name of the table |
| A single key with very many rows in a `LEFT JOIN` | Nothing yet, only that it needs more memory |
| Groups before a join, and groups of a join with 100 MB | The same |
| Results that are read by the places of their rows, as for `DISTINCT ON`, and constants | The same |

**An idea for large partitions:** the ranges for windows without `PARTITION BY` would work for them as well, with the keys of the partition as the first ones to sort by.

### One run failed, and we don't know why

On 2027-01-01, 1 of 224 runs failed: `CREATE TEMP TABLE w AS SELECT v, t FROM t ORDER BY v DESC; SELECT count(*) FROM w`, with 1.5M rows, 50 MB and 3 threads. The script counted everything that didn't end well and lost the message, so it may not even have been the memory. After that, 2,376 more runs of this and similar queries worked, with 3 and 8 threads, most of them with eight at once, and 354 of them were this same query with 50 MB. Whoever sees it again: it isn't the first time. `s99b.py <program> <runs> <cores> <limits>` in the same folder repeats it, and keeps the message.

## Blocks

Everything is written in **blocks** of about 256 KB to 1 MB: some rows as they are in memory, and then their long texts.

```
address │ rows: 4,000 groups of 24 bytes │ texts │ checksum
```

**Addresses of texts** are the only thing that isn't valid anymore after reading. Texts are copied into the block as it's written, by the kernel that copies them today (`Sorter::CopyTexts`), so rows have addresses within the block. The block also says at which address it was. After reading, a small kernel adds the difference to each address, and generated code works on the rows as if nothing had happened. That's cheaper than DuckDB's way, which keeps a list of all pages with texts, and only texts that are still needed are written.

**One file for each run of a query.** On Linux, it never has a name (`O_TMPFILE`), and elsewhere it's deleted right after it's created. Only its owner could open it. It exists until we close it, so no files are ever left behind, also if the process is killed. As soon as a block is read, others can use its space. And for every 64 MB that nobody needs anymore, the system is told, by punching holes in the background. If something runs a second time, such as sums that need 128 bits or joins that are planned again, the first run closes its file before that.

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

**Not yet:** groups that are made before a join. `string_agg` and `array_agg` [sort their rows](#step-6-rows-that-are-sorted-by-group) instead.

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
- **Groups before a join** have to fit.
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

**The table for merging a partition block by block has to be large from the start.** It used to begin small and grow. But blocks are pieces of a partition in the order of their hashes, so in a small table, all of their groups go to the same corner, and each one walks past many others. With `GROUP BY l_comment` and 500 MB, that took 9.1 to 11.0 s of CPU time, and 5.2 to 8.0 with a table that's as large as it may get. Generated code went from 8,900 samples in a profile to 1,700. (Other jobs ran meanwhile)

**Left out:** packing numbers into bits, which would save a third more than splitting for the first query, but then zstd finds hardly anything. And Snappy, because both others are better.

### On the real disk of the Linux machine

This is ext4 on EBS, which does 130 MB/s. Measured on 2026-12-30 and 31, with 30M rows (TPC-H at scale factor 5). All three programs wrote to this disk, in all runs. Each number is the time in ms for a single run, while other jobs used the same disk, so they differ a lot.

| | Limit | Ours | DuckDB | DataFusion |
|---|---|---|---|---|
| Groups by two numbers | 500 MB | 757 | 1,571 | 3,315 |
| | 250 MB | 677 | 2,800 | 2,326 |
| Groups by comments | 500 MB | 4,506 | 4,395 | 8,307 |
| | 250 MB | 3,063 | fails | 10,272 |
| 5 numbers sorted by date, into a file | 500 MB | 5,867 | 7,558 | 9,838 |
| | 250 MB | 2,574 | 9,679 | 10,771 |
| Sorted comments, into a file | 500 MB | 6,358 | 11,513 | fails |
| | 250 MB | 3,883 | fails | fails |

- **Threads hardly wait for what they write,** because it fits into the page cache, and most of it is read again before the system has written it. They wait more for the files that the query reads.
- **Punching a hole waits** if something is just being written to the file. Up to 3 of 8 threads did that at once if the disk was busy, and as many waited for the same lock with a new block. Each block had a hole of its own.
- **Using the same space again** needs no such call. But then pages stay in the cache that nobody needs, and the system writes them to the disk at some time. So with holes alone, groups are slow on a busy disk, and with used space alone, sorts are. Both together are as good as the better one for each. That's how it works now:

  | With 250 MB, while something else writes all the time | A hole for each block | Only use space again | Both, with holes in the background |
  |---|---|---|---|
  | Groups by comments, median of 8 runs | 3,440 | 1,972 | 1,762 |
  | Sorted comments, median of 4 runs | 8,712 | 11,072 | 8,166 |

- **There are no tiny blocks.** Before compressing, all but the last ones of a thread have at least 64 KB, also with 256 partitions and little memory, because there are fewer partitions then. After that, most have 20 to 140 KB. But the checksum of each block was written by a call of its own, so half of all writes had 8 bytes. Now it's a single call for each block.

## Step 3: sorts (built)

1. Once three quarters of the limit are in use, one thread takes a sample of its rows, which gives splitters for 16 to 256 ranges. All threads use the same ones. Rows are moved to their range whenever a chunk is full, and the last ranges are written.
2. At the end, ranges are passed on in their order. As long as each thread has room for a whole range, it reads and sorts one alone. Otherwise, all threads read and sort a single range together, as in memory.
3. A range that's too large gets splitters of its own, and its rows are written again, up to three times. If one of the new ranges still has more than three quarters of the rows, that isn't tried again, and it just has to fit.

**Many rows with the same key** get a range of their own, which doesn't have to be sorted, so it's passed on block by block, however large it is.

**`COPY ... TO` gets each part as soon as it's sorted,** so the result never has to be in memory. That's useful without the flag as well. All other results [become tables](#built-whole-statements), which can go to disk themselves.

**Long texts** stay where they are while their rows are in memory. If a thread has too many of them, it writes all of its ranges, also those that would fit. It does the same if there's no room left for moving rows, because there's always some memory for writing. So 3 threads can sort 1.5M rows with 90 MB in 20 MB of memory.

**With a `LIMIT`,** threads usually only keep the best rows, twice as many as needed. If all of them could take more than a quarter of the limit, they collect all rows instead, so that these can go to disk.

**With less and less memory,** 30M rows into a Parquet file (TPC-H at scale factor 5, 8 threads, 2026-12-30). Each number is the time in ms and how many MB we wrote. The folder was in memory, because the slow disk of this machine hides everything else. The better one of two runs, while other jobs ran.

| | Limit | Ours | DuckDB | DataFusion |
|---|---|---|---|---|
| 5 numbers, by date and order | 8,000 MB | 495, 0 | 1,203 | 2,679 |
| | 1,000 MB | 744, 0 | 2,519 | 4,073 |
| | 500 MB | 1,095, 309 | 2,692 | 4,319 |
| | 250 MB | 1,667, 328 | 3,518 | fails |
| `ORDER BY l_comment`, long texts | 8,000 MB | 2,232, 0 | 3,883 | 8,513 |
| | 2,000 MB | 3,086, 1,084 | 5,088 | fails |
| | 1,000 MB | 2,604, 1,013 | 5,126 | fails |
| | 500 MB | 3,264, 1,198 | 8,866 | fails |
| | 250 MB | 5,441, 1,284 | fails | fails |

CPU time grows from 2.5 to 3.0 s for the numbers, and from 7.7 to 10.0 s for the texts. In DuckDB, it's 5.7 to 10.1 s, and 16.0 to 25.3 s.

### What step 3 leaves open

- **Window functions** still have to fit. That's [step 6](#step-6-rows-that-are-sorted-by-group).
- **Writing Parquet needs more than sorting.** The same 1.5M rows need 60 MB if they go to a Parquet file, because its row groups are put together in memory. Without sorting, it's 25.
- **Sorted CSV and JSON files:** their lines are made before sorting, so the lines go to disk, and not the narrow rows.
- **The splitters come from the rows of a single thread.** If those are different from what comes later, such as in a table that's sorted already, a range is split again, and its rows are written twice. The bounds in the footers could help, but aren't used.

## Step 4: joins

**Inner, left and full joins, `EXISTS`, `NOT EXISTS` and `IN` are built,** if there's an equality, with any number of tables on disk. Still missing are:

- `ASOF`, periods and tables that are sorted for an inequality, if there's an equality as well,
- keys with too many rows, and inner joins without an equality.

**Large joins with less and less memory** (TPC-H at scale factor 5, 8 threads, 2026-12-31). Each number is the time in ms, and after it how many MB were written. The better one of two runs, while other jobs ran, with the folder in memory.

| | Limit | Ours | DuckDB | DataFusion |
|---|---|---|---|---|
| 30M rows with 7.5M orders, numbers | 1,000 MB | 132, 0 | 445 | 783 |
| | 500 MB | 181, 0 | 424 | fails |
| | 250 MB | 363, 30 | 1,197 | fails |
| | 125 MB | 481, 43 | 1,597 | fails |
| The same with both comments | 1,000 MB | 1,221, 418 | 1,592 | fails |
| | 500 MB | 1,653, 419 | 4,918 | fails |
| | 250 MB | 1,911, 412 | fails | fails |
| | 125 MB | 2,257, 419 | fails | fails |
| 30M rows with themselves | 1,000 MB | 1,493, 116 | 2,445 | fails |
| | 500 MB | 2,223, 140 | 2,917 | fails |
| | 250 MB | 2,256, 152 | 3,561 | fails |
| | 125 MB | 2,478, 160 | fails | fails |
| Customers, orders and items, in a chain | 1,000 MB | 351, 0 | 1,050 | fails |
| | 500 MB | 658, 46 | 1,444 | fails |
| | 250 MB | 2,468, 776 | 2,450 | fails |
| | 125 MB | 2,685, 752 | fails | fails |
| Items with orders and suppliers of parts, with long texts | 1,000 MB | 3,662, 919 | 5,683 | fails |
| | 500 MB | 3,583, 898 | fails | fails |
| Orders `LEFT JOIN` their items by air | 1,000 MB | 173, 0 | 416 | 461 |
| | 250 MB | 332, 16 | 1,318 | fails |
| | 125 MB | 537, 21 | fails | fails |
| | 60 MB | 838, 27 | fails | fails |
| Orders where a large item `EXISTS` | 250 MB | 118, 0 | fails | 394 |
| | 125 MB | 130, 0 | fails | 627 |
| | 60 MB | 385, 10 | fails | fails |
| Orders where `NOT EXISTS` an item by air | 250 MB | 170, 0 | fails | 492 |
| | 125 MB | 148, 0 | fails | fails |
| | 60 MB | 492, 14 | fails | fails |

- **CPU time is lower as well,** except for the one with both comments and 1,000 MB, where it's the same as in DuckDB.
- **The one with both comments works with 125 MB,** and the one with orders and suppliers with 500 MB, in 20 of 20 runs each. With 250 MB, the latter always fails, in all three. With so many combinations of parts, the blocks for waiting rows alone take half of the memory. One table after the other would help there.
- **Between 500 and 250 MB, the chain writes 17 times as much.** Orders carry the comments of their customers once these are on disk, so everything after that is larger.

**What fails** (TPC-H and TPC-DS at scale factor 5, with `--spill`, one run each on 2026-12-31). The first column of ours is without any joins on disk, on 2026-12-30, and the second one without [results on disk](#results-between-parts).

| | Limit | Ours, before joins | Ours, before results | Ours | DuckDB |
|---|---|---|---|---|---|
| TPC-H | 200 MB | Q10 | None | Not tried again | Q10 and Q13 |
| | 100 MB | Q9 and Q10 | None | None | 10 or 11 of 22, among them both of these |
| | 50 MB | Q9, Q10 and Q21 | None | None | All but Q1 and Q6 |
| TPC-DS | 400 MB | Q78 | Q78 | None | Q78, and Q74 in one of two runs |
| | 100 MB | Q4, Q11, Q14, Q51, Q64, Q67, Q74, Q75, Q78, Q87, Q95 and Q97 | The same without Q64, Q74 and Q95. But Q74 and Q23 did once in 10 runs each | Q51 and Q67 | 28 to 31 of 99, among them all of these but Q97 |

- **Q51** fails because of its window functions, and Q67 in a grouping. All others that failed had large [results between parts](#results-between-parts).

**Without the flag, nothing got measurably slower:** 1,798 and 1,794 ms of CPU time for TPC-H, 5,964 and 5,994 for TPC-DS, 5,423 and 5,281 for ClickBench, and 1,912 and 1,914 for our own queries about groups. Memory is within 2%.

### Choices

- **Which tables go to disk, and when:** while a table is stored, once all stored tables together take half of the limit. (`JoinOptions::most_stored`) The other half is for groups, sorts and writing. 40, 50 and 65% are still to be compared.
- **Several tables on disk: combinations of their parts.** Rows are written once, sorted by the parts of all tables. The parts of the second table are read again for each one of the first. At most 256 combinations are possible. (`MOST_COMBINATIONS`) The alternative is one table after the other: rows are written again for each table, and each part is only read once. All sizes are known by then, so it could be calculated which one moves fewer bytes. That isn't built, because no query that we tried needed it.
- **If the key for one table comes from a match in another one,** both of them happen: rows wait for the first table, and then again for the second one.
- **Partitions stay in memory only if they really fit there.** Three mistakes about that made TPC-H Q10 fail with 100 MB, and sometimes with 200:
  - A thread with too many long texts writes all of its rows, also of partitions that could stay. These blocks weren't counted, although they're read again right after that. In Q10, that was far more than fits, because each order carries the texts of its customer.
  - The texts of rows that went to disk were only gone together with those of the rows that stay. Now the latter get copies of theirs.
  - Threads only looked at the memory once a chunk was full, which was about the size of its rows without their texts. With short rows and long texts, each thread could have several MB by then.
- **The most matches of a key** come from counters by hash, so they're an upper limit. If that's too coarse, sums have 128 bits.
- **What's turned off once a table is on disk:** grouping by row numbers, and grouping before the lookups.

### What's planned for the rest

**If a single key has too many rows:**

- **In the table that looks up,** that's no problem, because its rows are read block by block.
- **In the stored table,** a partition that's too large is already split by more bits. If that doesn't help, it's loaded in pieces, and the rows of the other table are read again for each piece. All of these pairs have to be made anyway, so that hardly matters. It only works for inner joins.

**If there are far too many pairs,** a query [starts again](../architecture/joins-and-subqueries.md), and groups some tables before they're joined. In memory, that's once there are 33 million pairs and far more than rows, and what's left would take four times as long as everything so far. With tables on disk:

| | What's known | What can still be done |
|---|---|---|
| While the last table is read | The pairs of the partitions in memory. For rows that wait, only an upper limit from the counters, where about eight keys share one | Start again. All rows that were passed on are in groups or sums, because only then there's another way |
| During the rounds | The pairs of all rounds so far, for how many rows, and how many rows still wait. A few rounds say little about the rest if some keys are very frequent, because each round has other keys | The same. The waiting rows and the partitions on disk are thrown away |
| If nothing can be grouped first, or it was tried already | The same | Only go on |

- **It's the same rule in both,** so nothing starts again that wouldn't in memory. In the rounds, the rows that wait count instead of those of the table.
- **A table that carries the matches of another one** is stored with a row for each of these. In memory, it only has the number of the key, and the pairs are made at the end. So with a disk, far too many of them can also be stored, and that's counted as well. Storing takes far longer, so it already looks after 2 million.
- **Rows are counted one by one now,** also in memory. Before, a batch of 2,048 rows counted as a whole once a thread started with it. In the query with 1.6 trillion pairs, each row has 40 million, and with a disk, only some thousand rows are left at the end. So nearly all of them counted as done after the first batch of each thread, and nothing ever stopped. Nothing stops before there are 64 rows, because one with many pairs says nothing about the others. But after 300 ms, it doesn't wait for them any longer.
- **How many different keys a table has** is an estimate then, from the partitions that were in memory by then. The planner knows that. So the query that groups a table first has a limit, and if there are more groups, its table is joined as it is. If less than a 20th of the rows were in memory, the planner goes by what it knew before.
- **Not done:** using the counters before the first round. With eight keys for each, they're too coarse to give up a query because of them. A note in the record if a join has over a billion pairs and can't change course is missing as well.

**The other kinds of joins** can do the same, because everything about a key is in one partition. Inner joins without an equality are loaded in pieces.

**What can't go to disk:** other joins without an equality, totals over ranges without pairs, recursions, and queries where the order of the last table matters, such as `string_agg` without `ORDER BY`. The error says which table has to fit.

<a id="results-between-parts"></a>
## Step 5: results between parts (built)

A result that another part reads, such as a subquery with groups or a `WITH`, has to fit into memory today.

**Large results in TPC-DS,** at scale factor 5:

| | Its largest results | Read how often |
|---|---|---|
| Q97 | 2.7M and 1.4M rows with two numbers | once |
| Q78 | 2.4M, 1.3M and 0.7M rows with groups and sums | once |
| Q51 | 2.3M and 0.7M rows. Its window functions also need all rows at once, which is [step 6](#step-6-rows-that-are-sorted-by-group) | once |
| Q87 | 1.4M and 0.7M rows with names, for `EXCEPT` | once, and smaller ones twice |
| Q75 | 0.5M, 0.3M and 0.1M rows with seven columns | once |
| Q14 | lists of items, for a `WITH` | twice |

### Built: threads make the columns themselves

Before, each thread collected rows, with 8 bytes for each number. Once the part was done, all threads turned them into columns, and only then the rows were gone. So for a moment, both were there.

**Now each batch of rows becomes columns right away,** while it's still in the cache. ([`made.rs`](../../crates/runtime/src/made.rs)) That's for everybody, with or without `--spill`.

- **It's a `Target`, like a file for `COPY`.** So the kernels are the same, and each piece says which part of the table it's from.
- **Each thread has chunks of its own,** so they have different lengths. The table has a list of stretches: which rows of which chunk come next. They're sorted by the number of the morsel, so the order of rows is the same as before. Each stretch starts at a multiple of 64 rows, for whole words of bits, and is a morsel for whoever reads it.
- **With up to 128K rows, everything is copied into one chunk at the end,** so that nobody has to go through many short stretches again and again.
- **Rows still come first** if something else happens with all of them: window functions, a `LIMIT`, and what a recursion adds.

**Nothing got slower** (8 threads, 2026-12-31, medians of 3 to 15 runs in turns, while other jobs ran). The second build of the old version says how much is only chance:

| | CPU time | Old version, built again | Memory |
|---|---|---|---|
| TPC-H | +0.2% | +0.1% | -0.4% |
| TPC-DS | -0.8% | -0.1% | -1.5% |
| Join Order Benchmark | -1.2% | -0.7% | -1.0% |
| 21 queries over 20M rows, most of them with a stored result | -0.1% | -0.2% | +0.1% |
| Ten queries of TPC-DS with large results, scale factor 5 | -1.0% | +0.1% | -7.9% |

**Only a few queries need much less memory:** Q14 took 470 MB instead of 703, and six others 7 to 14% less. In most, the grouping before that needs the most memory, and not its result.

### Built: chunks on disk

**If there's too little memory, a thread writes its full chunks to disk, the oldest ones first,** with a block for each column. ([`made.rs`](../../crates/runtime/src/made.rs), [`memory.rs`](../../crates/runtime/src/memory.rs)) Blocks are the same as everywhere else, with their own texts.

- **When:** once 75% of the limit are in use, as for groups and joins. Or once the full chunks of all stored results together have more than a third of the limit.
- **Why a third:** joined tables may have half of the limit, together with everything that's there already. When results had half of it as well, nothing was left for the tables, and all of them went to disk, although one of both would have been enough. With 60 MB, only 1 to 3 of 10 runs of an `INTERSECT` and an `EXCEPT` had enough memory. With a third, all 10 had.
- **What that costs:** a result between a third and half of the limit goes to disk in part, although it might have fitted. TPC-DS Q14 at scale factor 5 with 400 MB takes 338 ms instead of 319. **An idea for that:** only write chunks right before a part that needs their memory. Then each chunk needs its own texts, and it has to be known how much memory the part needs.
- **A chunk is also full by the bytes of its texts,** because 128K rows with texts of 1 KB would be 128 MB for each thread. With `--spill`, all threads together fill at most a 32nd of the limit at the same time. With a limit of a few GB, that's the usual 128K rows.
- **Reading:** a chunk is loaded for the first morsel that needs it, and only the columns that the part needs. It's gone after the last morsel. Each scan loads its own, so several can read the same result, also at the same time. If a `LIMIT` has enough, the other chunks are never loaded.
- **The order of rows** comes from the list of stretches, which is the same with and without a disk.
- **What the planner knows stays the same:** how many rows there are, the smallest and largest value of each column, and whether it has nulls. That's collected while the columns are made.
- **Texts are copied** if they are in a chunk that goes to disk. Otherwise, chunks have the addresses of texts that others have made, as before.

**What always stays in memory:** a single row, because it can become a constant, the places of rows that are read again, and everything that threads don't make themselves, such as the results of window functions.

**TPC-DS with little memory,** at scale factor 5, with a folder in memory as the disk. Times are in ms, medians of 5 runs, and all 5 had enough memory unless it says otherwise. The number after each is how many chunks went to disk:

| | 100 MB | 200 MB | 400 MB |
|---|---|---|---|
| Q14 | 354, 345 | 321, 133 | 263, 26 |
| Q74 | 137, 98 | 135, 17 | 189, 0 |
| Q75 | 262, 42 | 151, 0 | 177, 0 |
| Q78 | 516, 440 | 399, 172 | 342, 45 |
| Q87 | 153, 66 | 135, 0 | 127, 0 |
| Q97 | 161, 76 | 147, 0 | 105, 0 |
| Q51 | fails, because of its window functions | 166, 0 | 165, 0 |
| Q67 | fails | fails | 596, 0 |

**Sums that might need 128 bits** are why Q78 failed with 300 MB before. Whether they do is only known once all tables of the join are stored, so these results were made from all rows at the end. Now the threads get the types right before the first row.

**Nothing got slower if everything fits,** without `--spill` and with it (8 threads, 2026-12-31, CPU time against the version before that without `--spill`, medians of 3 to 5 runs in turns, while other jobs ran):

| | The same version, built again | Now | Before, with `--spill` | Now, with `--spill` |
|---|---|---|---|---|
| TPC-H | 0.0% | -0.1% | 0.0% | -0.6% |
| TPC-DS | 0.0% | -0.8% | -0.2% | -0.8% |
| 21 queries over 20M rows, most of them with a stored result | -0.6% | -0.5% | -0.6% | -0.4% |
| Ten queries of TPC-DS with large results, scale factor 5 | 0.0% | -0.3% | +0.7% | +0.8% |

### Is that the same as passing results on without storing them?

No, but both start in the same place. [That plan](stored-results.md) would add a third target, which gives the rows straight to whoever reads them. Then nothing is known about them before the next part is planned, so it can't replace a table everywhere.

### What stays in memory

- **What a recursion passes on,** and all of its rows so far. They get new rows at the end after each round, and are read by row numbers.
- **Constants,** and results that only have a few rows.

### Steps

1. Chunks of different lengths in tables in memory: built.
2. Threads make the columns: built.
3. Chunks on disk, where only the columns that are needed are read: built.
4. Chunks are gone once they were read for the last time: left out. It can't save more than the third of the limit that results may have in memory. It also isn't possible if the part that reads them may run again in another way, for example because it needed too much memory. Today, a result is only gone before the next part starts. (`Planner::is_needed`)

**Tests:** `uneven_joins` gets a `WITH` that's used once or twice, `UNION ALL`, `INTERSECT` and `EXCEPT`, and groups whose result is joined. The end-to-end suite runs with everything on disk already.

**A small query to measure with:** a `FULL JOIN` with many pairs, and a `NOT EXISTS` above it that runs as a part of its own. It needs over 6,000 MB, although its files only have 29. Its large result is only read once, so it also shows whether passing results on without storing them would be better. `t0` has 100,000 rows and `t1` 150,000, and 30% of their keys are one of 40 numbers.

```sql
SELECT count(*), sum(t1.id), min(t0.s), max(t1.t) FROM t1 FULL JOIN t0 ON t0.k = t1.k
WHERE NOT EXISTS (SELECT * FROM t0 AS e WHERE e.j->'t' = t1.j->'t')
```

### Built: whole statements

**A result that's printed and a temporary table are made in the same way,** if there's a folder for it. Printing reads one chunk after the other (`Rows::in_parts`), and whoever asks for all rows at once (`Rows::iter`) gets them in memory. Temporary tables stay for all later statements of a call, so they count towards the third of the limit that stored results may take together.

**Two mistakes in sorting came out with that.** Both were there before, for results between parts:

- **A table that's already in the order that somebody sorts by** needed more memory than any other. Ranges are chosen from the rows that are there once memory runs out, so all later ones belonged to a single range, and its first blocks said nothing about how to split it. Now up to 64 blocks from everywhere in a range say that.
- **Each range had writers of its own,** which left chunks that weren't full in memory. Now threads go on with the writers from before (`InTurns`).

With 1.5M rows and 3 threads, `ORDER BY v DESC` with five columns, lists among them, failed in 27 of 28 runs with 40 to 130 MB before that. Ranges also leave room for the result now, and take up to 40% of the limit.

## Step 6: rows that are sorted by group

**Window functions, medians, `string_agg`, `array_agg`, `max(x, 3)` and `rank() <= 3`** all sort rows only to have those of each group next to each other. So they share one way to go to disk: rows are split by the hash of their group, and each part is calculated alone. ([`by_hash.rs`](../../crates/runtime/src/sort/by_hash.rs))

**30M rows with little memory** (TPC-H at scale factor 5, 8 threads, 2027-01-01). Times are in ms, from a single run, while other jobs ran. Our folder was in memory, and DuckDB's on the real disk.

| | Ours, 100 MB | 400 MB | 1,000 MB | DuckDB, 100 MB | 400 MB | 1,000 MB |
|---|---|---|---|---|---|---|
| `row_number() ... <= 3` | 1,740 | 1,043 | 942 | fails | 18,859 | 7,122 |
| `string_agg` | 4,651 | 1,450 | 1,244 | 31,794 | 8,266 | 5,704 |
| `array_agg` | 1,603 | 1,096 | 1,203 | fails | 1,317 | 742 |
| `max(x, 3)` | 1,501 | 753 | 696 | fails | fails | 753 |
| `median` with 7.5M groups | 2,244 | 469 | 254 | fails | fails | fails |

**Without an `ORDER BY`, `string_agg` and `array_agg` don't sort in memory.** They collect pieces, which is faster, but can't go to disk. So if there's too little memory, the part runs again and sorts.

**What becomes of these groups needs memory at the same time,** because it's usually another grouping. With 1.5M rows, 500,000 groups and 3 threads, 12 of 120 runs with 40 to 250 MB failed because of that at first, and then none of 160. What helped:

- **Sorted rows only take up to half of the limit,** and not three quarters. Their parts are also smaller, so that all threads together leave a quarter of what's left to others.
- **Groups are only merged early if there's really memory for that.** The share of a thread has a lower limit, and was taken for granted.
- **If others have taken the rest, a thread writes what it has,** and then goes on. Before, that was an error.
- **A failed attempt gives everything back.** The pieces of texts that it had collected stayed until the end of the query, and took up to half of the memory from the second attempt.

**Without `PARTITION BY`,** rows are sorted in ranges, and one range after the other goes to its place among all rows. Only what's still needed there has memory. ([`ranges.rs`](../../crates/runtime/src/sort/windows/ranges.rs)) That works for functions that only need a few other rows, or a sum up to a row (`Windows::reach`), if all of them have the same order.

**Without any order, as in `row_number() OVER ()`,** rows keep the one of their table. In memory, they just stay like that. If there's too little of it, the part runs again and sorts by the place of each row (`Plan::sort_by_place`).

What follows is the design from before.

### The design for window functions

**What happens today:** all rows are collected, sorted by the keys of `PARTITION BY` and then of `ORDER BY`, and a few passes over neighboring rows give the values. ([`windows.rs`](../../crates/runtime/src/sort/windows.rs)) The rows are there twice for that. Then the whole result is there as rows, and becomes columns if another part reads it. Q51 of TPC-DS fails with 100 MB because of that.

**What others do:** DuckDB [splits rows by the hash of their partition](https://duckdb.org/2021/10/13/windowing.html) into 1,024 pieces, and sorts each of them. That article says that this also works for partitions that are larger than memory, but not how.

**The plan:**

1. **Rows are split by the hash of the keys in `PARTITION BY`,** with what groups and joins on disk use already (`RowsOnDisk`). So all rows of a window partition are in the same part. Ranges, as for sorts, would need another kind of splitter that never ends within a partition, and texts would make that hard. The order between partitions doesn't matter, because we don't promise any.
2. **As always, only once memory gets scarce,** and the last parts go first. If everything fits, nothing changes.
3. **At the end, one part after the other** is loaded, and calculated as if it was all there is. If several parts are small enough, each thread takes one.
4. **What's calculated goes to a stored result right away,** so that it becomes columns, and can go to disk itself. Today, that isn't possible with window functions. For everybody, this saves having the result twice.
5. **What's still too large then:** a part with several partitions is split again by more bits of the hash. A single partition has to fit.

**Without `PARTITION BY`,** it's built as described above.

**Tests:** `windows.rs` has random queries already, and gets engines that put everything on disk, as groups and sorts have. Rows with the same place in the order can come in another order from disk, so `row_number` can differ there. That's open in SQL, but a comparison has to know it.

**Measured with:** Q51 and Q67 of TPC-DS at scale factor 5, and window functions over 30M rows with less and less memory, next to DuckDB.

## Tests

- **An option says from how much memory on it spills.** With 0, every full chunk is written. The whole end-to-end suite runs like that, and all random tests about groups, sorts, joins and subqueries get it as one more way to run a query.
- **All queries that we have,** with everything on disk, and twice with only about half of the joined tables: `scripts/on_disk.py`. On 2026-12-31, none of the 234 queries of the Join Order Benchmark, TPC-DS and TPC-H returned anything else, in 702 comparisons.

  **They aren't enough, though.** That day, left joins returned wrong values if a table on disk had found rows of another one in memory, and the row that looked it up had no match. That takes a join of at least three tables on the right side of a left join. Without the fix, TPC-DS, TPC-H and half of the Join Order Benchmark returned the same as well. `uneven_joins` has nested joins of up to four tables for that since then.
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

- **The flag takes a folder,** as in `asmsql --spill /mnt/fast "..."`, and has no default. `/tmp` is in memory on many Linux systems, so writing there would do the opposite. If a query fails for lack of memory, the message mentions the flag.
- **By default, there's no limit for how much of the disk a query takes,** because it's all given back at the end. DuckDB takes up to 90% of what's free. `--spill-limit <megabytes>` sets one.
