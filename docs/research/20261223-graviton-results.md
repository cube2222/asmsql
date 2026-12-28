# Linux on Graviton5: results

The engine also runs on Linux on ARM64. This is about how fast it is on an AWS Graviton5, and what's different there. Everything was measured on 2026-12-23 on an `m9g.2xlarge` in `eu-north-1`, with Ubuntu 26.04. The M4 stays the [primary target](../../clarifications.md#target).

## The machine

| | Graviton5, `m9g.2xlarge` | MacBook Air, M4 |
|---|---|---|
| Cores | 8 (Neoverse V3, 3.3 GHz) | 4 performance and 6 efficiency cores |
| Memory | 32 GB | 16 GB |
| L1 data cache | 64 KB per core | 128 KB or 64 KB per core |
| L2 cache | 2 MB per core | 16 MB and 4 MB, shared |
| L3 cache | 48 MB, shared | - |
| Memory pages | 4 KB | 16 KB |

Kuba first suggested an `r9gd`, which also has a local disk, but `eu-north-1` doesn't offer any. All our data fits into memory, so the disk doesn't matter for these benchmarks.

Sources: `lscpu`, `aws ec2 describe-instance-types`

## Against DuckDB and DataFusion

**It's as fast as both or faster on all 59 queries,** compared with the better of the two: 1.0 to 3.8x without groups, and 2.0 to 5.0x with `GROUP BY`. On the M4, it's 1.2 to 3.3x and 2.1 to 5.6x.

DuckDB 2.0.1 and DataFusion 56.0.0, both with default settings. DataFusion and our engine were compiled for this CPU, and DuckDB is the official build. Best (median) of 9 runs in ms, for some of the queries:

| Query | DuckDB | DataFusion | Ours | Speedup | Ours, M4 | Speedup, M4 |
|---|---|---|---|---|---|---|
| ints, memory, 2 aggregates | 5.0 (5.0) | 4.0 (4.0) | 1.2 (1.2) | 3.3x | 2.4 (2.4) | 1.7x |
| ints, plain, 2 aggregates | 21.0 (22.0) | 24.0 (25.0) | 9.5 (9.5) | 2.2x | 9.7 (9.9) | 2.3x |
| ints, delta, 5 aggregates | 24.0 (25.0) | 20.0 (21.0) | 6.7 (6.9) | 3.0x | 7.8 (7.9) | 3.3x |
| sorted, duckdb_v1 | 22.0 (22.0) | 25.0 (26.0) | 14.1 (14.2) | 1.6x | 11.2 (11.6) | 2.0x |
| wide, duckdb_v1 | 11.0 (12.0) | 11.0 (12.0) | 3.4 (3.5) | 3.3x | 6.1 (6.3) | 3.1x |
| random, pyarrow | 31.0 (31.0) | 28.0 (31.0) | 16.3 (16.4) | 1.7x | 13.5 (13.5) | 2.0x |
| sorted, pyarrow | 31.0 (31.0) | 28.0 (32.0) | 22.9 (22.9) | 1.2x | 15.2 (15.4) | 1.7x |
| narrow, sorted, pyarrow | 9.0 (10.0) | 14.0 (14.0) | 8.9 (8.9) | 1.0x | 5.7 (5.8) | 1.4x |
| tpch lineitem, duckdb | 12.0 (12.0) | 11.0 (11.0) | 4.1 (4.2) | 2.7x | 3.7 (3.8) | 2.4x |
| tpch lineitem, pyarrow | 14.0 (14.0) | 11.0 (11.0) | 9.3 (9.4) | 1.2x | 7.0 (7.0) | 1.9x |
| clickbench, sums | 7.0 (8.0) | 6.0 (7.0) | 2.1 (2.3) | 2.8x | 2.1 (2.3) | 2.3x |
| group, few, memory | 17.0 (17.0) | 13.0 (13.0) | 5.0 (5.0) | 2.6x | 4.3 (4.4) | 2.6x |
| group, many, memory | 115.0 (116.0) | 104.0 (105.0) | 21.3 (21.4) | 4.9x | 23.8 (24.1) | 5.6x |
| group, many, delta | 139.0 (140.0) | 117.0 (118.0) | 23.3 (23.4) | 5.0x | 27.1 (28.3) | 5.6x |
| group, distinct, memory | 156.0 (157.0) | 113.0 (115.0) | 39.0 (39.2) | 2.9x | 46.2 (46.7) | 3.7x |
| group, sums that need 128 bits | 63.0 (64.0) | 54.0 (55.0) | 25.7 (25.8) | 2.1x | 34.7 (36.0) | 2.3x |
| group, clickbench, UserID | 26.0 (27.0) | 28.0 (29.0) | 10.5 (11.2) | 2.5x | 11.9 (12.6) | 2.3x |

- **Simple sums over memory are twice as fast as on the M4,** probably because the server has more memory bandwidth. We haven't measured that.
- **PyArrow's files have the smallest lead.** Their row groups are large, and one thread reads a whole one. `lineitem` has only 6 of them, so two of the 8 cores have nothing to do.
- **Sorted columns are slow.** We haven't looked into why. The Snappy variant for them is the one that uses table lookups instead of loading its own output, which was [designed for the M4](20261223-snappy-experiments.md#how-the-new-version-works).

Source: `cargo bench -p cli -- all`, on both machines

### With 25 times as many rows

Most of our benchmark queries take a few milliseconds, so Kuba asked whether that extrapolates, or whether we mostly measure setup. We ran some queries over the same 20M rows, and over 5 and 25 copies of the file. Best of 5 runs in ms, or of 3 with several copies:

| Query | Rows | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|
| Filter and sum, plain | 20M | 22 | 25 | 9.3 | 2.4x |
| | 100M | 100 | 169 | 42.9 | 2.3x |
| | 500M | 495 | 634 | 208.5 | 2.4x |
| The same, delta-packed | 20M | 14 | 11 | 4.6 | 2.4x |
| | 100M | 62 | 69 | 18.0 | 3.4x |
| | 500M | 297 | 274 | 85.0 | 3.2x |
| `GROUP BY`, 2M groups | 20M | 146 | 133 | 34.4 | 3.9x |
| | 100M | 732 | 689 | 128.6 | 5.4x |
| | 500M | 3,456 | 3,269 | 598.0 | 5.5x |
| `ORDER BY` with `LIMIT 10 OFFSET 10000` | 20M | 30 | 172 | 5.7 | 5.3x |
| | 100M | 92 | 1,235 | 19.6 | 4.7x |
| | 500M | 372 | 3,999 | 87.6 | 4.2x |

- **The lead holds with more rows,** and grows for two of the four queries. Only for the best rows, it shrinks a bit.
- **25 times the rows took us 15 to 22 times as long,** so short queries make us look slightly slower than we are, not faster.
- **Ours ran in a new process each time,** and the other two repeated the query in the same one. That's why grouping 20M rows takes longer here than in the table above.
- **This doesn't cover everything about large data.** All copies are the same file, so it's always in memory, and the number of groups stays the same.

The script for this wasn't kept.

## Getting memory took half of the time for grouping

At first, `GROUP BY` with many groups took twice as long as on the M4, and led by only 1.3 to 2.9x. Half of the time went to getting memory from the system:

- **Every fresh page has to be set up when it's first used.** With 4 KB pages, a query with 2M groups did that 91,000 times.
- **Every larger buffer was requested and returned on its own.** The same query asked for memory 4,158 times and gave it back 4,126 times while it ran (`strace`).

**So the engine's programs now change two settings of Linux's allocator when they start:** take memory in regions of at least 64 MB, and never treat a large buffer separately. As a side effect, the process keeps nearly all memory that's freed. On Ubuntu 26.04 (glibc 2.43), it then also uses pages of 2 MB without being asked, so there are 1,500 pages to set up instead of 91,000. macOS doesn't need any of this.

Source: `crates/runtime/src/process.rs`

### Compared with other ways

Kuba suggested trying another allocator, as DuckDB does. Its Linux build for ARM64 contains jemalloc, and DataFusion's command line tool [uses mimalloc](https://docs.rs/crate/datafusion-cli/53.1.0/source/src/main.rs). We also tried a pool of our own, which takes memory for groups from large regions with large pages, and keeps it.

Best runs in ms. "Whole process" is for a process that only runs this query, and includes its end, when the system takes everything back. "Kept" is what a process still holds after repeating the query:

| 20M rows with | Memory from | First query | Whole process | Repeated | Kept |
|---|---|---|---|---|---|
| 2M groups | Linux's allocator, by default | 62.7 | 67.2 | 43.7 | 101 MB |
| | **Linux's allocator, with our settings** | 29.1 | 32.1 | 23.2 | 1,017 MB |
| | mimalloc 3.7.3 | 44.6 | 48.7 | 23.5 | 1,313 MB |
| | jemalloc 5.4 | 43.5 | - | 42.0 | 77 MB |
| | jemalloc 5.4, large pages | 33.7 | - | 33.0 | 114 MB |
| | Own pool | 33.6 | 36.7 | 23.5 | 947 MB |
| 8.6M groups | Linux's allocator, by default | 99.4 | 104.5 | 90.7 | 202 MB |
| | **Linux's allocator, with our settings** | 58.4 | 62.7 | 45.8 | 2,123 MB |
| | mimalloc 3.7.3 | 87.4 | 94.0 | 46.3 | 2,337 MB |
| | jemalloc 5.4 | 86.0 | - | 85.1 | 100 MB |
| | jemalloc 5.4, large pages | 71.6 | - | 68.6 | 154 MB |
| | Own pool | 62.5 | 67.1 | 46.4 | 1,887 MB |

- **Our settings are the best for a first query, and as good as any when it's repeated.** They also take the least code.
- **mimalloc is only behind on first queries.** Settings that make it keep all memory, prepare it early, or use large pages made no clear difference.
- **jemalloc gave the memory back after each query,** also with a setting that should prevent it (`dirty_decay_ms:-1`). We don't know why. On the M4, it made grouping up to twice as slow, while mimalloc and the pool changed very little there.
- **Time the whole process, not just the query.** A pool with small pages looked nearly as good at first (34.7 ms), but most of the cost had only moved to the end of the process (57.5 ms).
- **Queries without groups** take the same time with all of them.

### What each setting does

Kuba asked how much of this comes from large pages, and how much from keeping memory. At first, there was a third setting, to keep what's freed (`M_TRIM_THRESHOLD`). Best runs in ms, for 2M groups / 8.6M groups / ClickBench by two keys:

| | Whole process, one query | Repeated |
|---|---|---|
| Default | 65 / 106 / 56 | 47 / 102 / 32 |
| All three settings, but large pages turned off in Linux | 54 / 108 / 57 | 25 / 48 / 26 |
| All three settings | 32 / 63 / 34 | 23 / 46 / 26 |
| **Without the one to keep what's freed, as it is now** | 32 / 63 / 34 | 23 / 46 / 26 |
| Only regions of 64 MB | 36 / 86 / 39 | 27 / 79 / 29 |
| Only no separate buffers | 53 / 105 / 55 | 45 / 93 / 28 |
| Only keeping what's freed | 67 / 137 / 56 | 58 / 129 / 34 |

- **The first query gets faster because of large pages.** Without them, the settings gain little or nothing there.
- **Repeated queries get faster because memory is kept.** Large pages add at most 7%.
- **The setting to keep what's freed had no effect here, so it was gone** until 2026-12-26, when we [found a case](#large-results-and-memory-in-small-pieces) where it matters. With the other two, the process keeps the same amount without it (1,017 instead of 1,061 MB with 2M groups, 2,123 instead of 2,126 MB with 8.6M). On its own, it makes things slower.
- **So these settings can't be used to get large pages, but still give memory back.** Only jemalloc did that here.

**Loose idea, from Kuba.** If we ever need to give memory back, for example in a program that runs for a long time, jemalloc with large pages is one possibility to evaluate. The downside is that repeated queries are then no faster than the first one: 33 instead of 23 ms with 2M groups. On the M4, jemalloc made grouping up to twice as slow, so it would only be for Linux.

### Large results, and memory in small pieces

**The setting to keep what's freed is back** since 2026-12-26. The queries above only have groups, whose memory comes from the worker threads. A few large results come from the main thread, and there, Linux's allocator gives back everything above 64 MB as soon as a result is freed. So each query had to get the same memory again.

**How long that takes depends on the state of the machine.** If its free memory is in many small pieces, Linux often has no large page to give, and either tries to make one, or gives 512 small ones. An agent measured both states on the 4-core Graviton5. It made the bad one on purpose, with a program that took 6 GB and gave every other page back. Median of 6 runs in ms, repeated in one process:

| 20M rows | Good state, before | Now | Bad state, before | Now |
|---|---|---|---|---|
| `string_agg`, 100 texts of 2.7 MB | 42.7 | 39.4 | 168.5 | 55.1 |
| Sorting, 2 columns in the result | 44.1 | 43.7 | 44.8 | 43.8 |
| Sorting, 8 columns | 83.6 | 83.3 | 93.5 | 85.6 |
| All rows, 4 columns | 30.1 | 29.8 | 31.5 | 31.4 |
| A window over all rows | 70.4 | 70.5 | 72.6 | 71.3 |
| 8.6M groups | 71.4 | 71.7 | 72.2 | 71.7 |
| A join that stores 3M rows | 91.5 | 91.3 | 91.5 | 91.7 |

- **For a process with a single query,** the setting makes no difference, but the state does: in the bad one, sorting with 8 columns takes 382 instead of 96 ms, `string_agg` 269 instead of 53, and the window 129 instead of 79.
- **What speaks against the setting:** a process with ten different queries, three times each, kept 3,115 instead of 2,462 MB, and still grew in the third round. And the best run of sorting 2 columns got 4% slower, though not the median.
- **The same query again also adds up.** One of SQLStorm (job/34828), with a limit of 2 GB, takes 1.6 GB of real memory if it runs once in a process, 2.0 if it runs twice, 2.7 for 3 times, 3.75 for 5, and 4.1 for 8. The query itself stays below its limit. Why freed memory isn't used again better, nobody has looked at. (An agent measured this on 2026-12-27)
- **How to see the state:** `thp_fault_fallback` and `compact_stall` in `/proc/vmstat` say how often Linux had no large page, and how often a program had to wait for one. During the measurement, they grew by 1 and 15 in the good state, and by 35,446 and 107,202 in the bad one. The careful benchmark records them for each part.

### How much memory it takes

- **The peak is about twice as high as before,** for example 1,100 instead of 521 MB with 2M groups. Our buffers are often larger than what's used of them. With small pages, the unused parts cost nothing.
- **The limit for groups still holds.** What's really used for groups is within about 10% of what we count: 914 MB instead of 921 with 2M groups, and 2.2 GB instead of 2.0 with 100M.
- **With the same queries, what's kept doesn't keep growing.** A process that ran seven different queries over and over held 4.0 GB after the first round, and the same after 60. With mimalloc it was 2.8 GB, and with the default settings 0.6 GB. It isn't counted towards the limit.
- **With new queries, it does.** (Measured on 2026-12-26) A process that ran 250 different queries of SQLStorm held 2.6 GB after 100 of them, and 4.5 GB at the end, although each one could only take 1 GB. Nothing is lost, though: if the program gives free memory back after each query, with `malloc_trim`, it stays at about 350 MB. That made the queries 2% slower. The benchmark for SQLStorm does it, because it ran out of 11 GB otherwise.

The scripts for these measurements weren't kept.

## What the port needed

- **Executable memory:** on Linux, code is written to normal memory first, which then becomes executable.
- **`mincore`** says that files are always in memory [if the user can't write to them](20261223-execution-and-io.md#mapping-files-or-reading-them).
- **Generated code** didn't need any changes. The encoder's test now also asks `clang` whether a Neoverse V3 has every instruction.

`scripts/linux_setup.sh` prepares a fresh Ubuntu machine with all tools and data, which takes about 6 minutes on this one.

## Open questions

- Which sizes, for example of the hash tables, would be best on this machine? All of them were chosen on the M4.
- Why are sorted columns slow?
