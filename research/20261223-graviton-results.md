# Linux on Graviton5: results

The engine also runs on Linux on ARM64. This is about how fast it is on an AWS Graviton5, and what's different there. Everything was measured on 2026-12-23 on an `m9g.2xlarge` in `eu-north-1`, with Ubuntu 26.04. The M4 stays the [primary target](../clarifications.md#target).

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

**It's faster than both on all 59 queries here as well,** compared with the better of the two: 1.1 to 3.8x without groups, and 1.3 to 2.9x with `GROUP BY`. On the M4, it's 1.2 to 3.3x and 2.1 to 5.6x.

DuckDB 2.0.1 and DataFusion 56.0.0, both with default settings. DataFusion and our engine were compiled for this CPU, and DuckDB is the official build. Best (median) of 9 runs in ms, for some of the queries:

| Query | DuckDB | DataFusion | Ours | Speedup | Ours, M4 | Speedup, M4 |
|---|---|---|---|---|---|---|
| ints, memory, 2 aggregates | 5.0 (5.0) | 4.0 (4.0) | 1.2 (1.3) | 3.2x | 2.4 (2.4) | 1.7x |
| ints, plain, 2 aggregates | 22.0 (22.0) | 25.0 (26.0) | 9.7 (9.8) | 2.3x | 9.7 (9.9) | 2.3x |
| ints, delta, 5 aggregates | 24.0 (25.0) | 20.0 (22.0) | 7.4 (7.5) | 2.7x | 7.8 (7.9) | 3.3x |
| sorted, duckdb_v1 | 22.0 (22.0) | 25.0 (26.0) | 14.4 (14.6) | 1.5x | 11.2 (11.6) | 2.0x |
| wide, duckdb_v1 | 12.0 (12.0) | 11.0 (11.0) | 3.6 (3.7) | 3.0x | 6.1 (6.3) | 3.1x |
| random, pyarrow | 30.0 (32.0) | 30.0 (31.0) | 17.9 (17.9) | 1.7x | 13.5 (13.5) | 2.0x |
| sorted, pyarrow | 32.0 (32.0) | 29.0 (32.0) | 24.3 (24.3) | 1.2x | 15.2 (15.4) | 1.7x |
| tpch lineitem, duckdb | 12.0 (12.0) | 11.0 (12.0) | 4.3 (4.3) | 2.6x | 3.7 (3.8) | 2.4x |
| tpch lineitem, pyarrow | 14.0 (14.0) | 11.0 (11.0) | 9.8 (9.9) | 1.1x | 7.0 (7.0) | 1.9x |
| clickbench, sums | 7.0 (8.0) | 6.0 (7.0) | 2.3 (2.5) | 2.6x | 2.1 (2.3) | 2.3x |
| group, few, memory | 17.0 (17.0) | 13.0 (13.0) | 4.9 (4.9) | 2.6x | 4.3 (4.4) | 2.6x |
| group, many, memory | 114.0 (115.0) | 105.0 (105.0) | 47.4 (48.9) | 2.2x | 23.8 (24.1) | 5.6x |
| group, many, delta | 139.0 (141.0) | 116.0 (118.0) | 51.3 (56.6) | 2.3x | 27.1 (28.3) | 5.6x |
| group, distinct, memory | 154.0 (156.0) | 114.0 (115.0) | 65.0 (68.4) | 1.8x | 46.2 (46.7) | 3.7x |
| group, sums that need 128 bits | 63.0 (64.0) | 55.0 (57.0) | 43.1 (46.2) | 1.3x | 34.7 (36.0) | 2.3x |
| group, clickbench, UserID | 26.0 (26.0) | 28.0 (30.0) | 12.9 (14.1) | 2.0x | 11.9 (12.6) | 2.3x |

- **Simple sums over memory are twice as fast as on the M4,** probably because the server has more memory bandwidth. We haven't measured that.
- **PyArrow's files have the smallest lead.** `lineitem` has only 6 row groups there, and one thread reads a whole one, so two of the 8 cores have nothing to do.
- **Sorted columns are slow.** We haven't looked into why. The Snappy variant for them is the one that uses table lookups instead of loading its own output, which was [designed for the M4](20261223-snappy-experiments.md#how-the-new-version-works).

Source: `cargo bench -p cli -- all`, on both machines

## Half of the time for grouping goes to getting memory

`GROUP BY` with many groups takes twice as long as on the M4. We tried what happens if freed memory stays in the process instead of going back to the system, using settings of the C library:

| Query | Default | Large pages | Freed memory stays |
|---|---|---|---|
| 20M rows, 2M groups | 46.6 ms | 30.3 ms | 23.4 ms |
| 20M rows, 8.6M groups | 96.5 ms | 60.9 ms | 46.5 ms |

A fresh page of memory has to be set up by the system when it's first used, and with 4 KB pages, there are very many. The engine allocates all memory for groups again for every query. If it doesn't have to be set up again, the first query is as fast as on the M4. These are best runs of a query that's repeated for 2 seconds, so the first run in a new process would still have to pay for it.

"Large pages" means that Linux uses pages of 2 MB wherever possible (`transparent_hugepage=always`). By default, Ubuntu only does that where a program asks for it.

The scripts for this weren't kept.

### Other allocators, or a pool of our own

Kuba suggested trying another memory allocator, as DuckDB does. DuckDB's Linux build for ARM64 contains jemalloc, and DataFusion's command line tool [uses mimalloc](https://docs.rs/crate/datafusion-cli/53.1.0/source/src/main.rs). We compared both with a simple pool: it takes memory for groups from regions of 32 MB, asks Linux for large pages, and keeps everything for the next query.

Times in ms, for the first query in a new process (best of 5 or 7) and for the best run when it's repeated. Memory is what the process still holds afterwards:

| Query | Allocator | First | Repeated | Memory |
|---|---|---|---|---|
| 20M rows, 2M groups | The system's | 64.3 | 47.0 | 77 MB |
| | mimalloc 3.7.3 | 49.4 | 23.8 | 1,313 MB |
| | jemalloc 5.4 | 43.5 | 42.0 | 77 MB |
| | jemalloc, large pages | 33.7 | 33.0 | 114 MB |
| | Own pool | 32.9 | 23.5 | 947 MB |
| | Own pool, small pages | 34.8 | 24.7 | 507 MB |
| 20M rows, 8.6M groups | The system's | 106.1 | 100.6 | 135 MB |
| | mimalloc 3.7.3 | 83.6 | 47.0 | 2,305 MB |
| | jemalloc 5.4 | 86.0 | 85.1 | 100 MB |
| | jemalloc, large pages | 71.6 | 68.6 | 154 MB |
| | Own pool | 62.1 | 46.4 | 1,887 MB |
| | Own pool, small pages | 69.3 | 49.1 | 1,238 MB |

- **For repeated queries, mimalloc is as good as a pool.** Both keep the memory.
- **For the first query, the pool is much better,** at 1.7 to 2x as fast as today. Why is explained [below](#why-the-first-query-gets-faster-as-well).
- **jemalloc gave the memory back after each query,** also with settings that should make it keep it (`dirty_decay_ms:-1`). We don't know why.
- **Queries without groups don't care.** They were equally fast with all of them, and so was the pool with mimalloc added.
- **On the M4, only jemalloc makes a difference,** and a bad one: grouping got up to twice as slow. All others were within a few percent.

The scripts for this weren't kept either.

### Why the first query gets faster as well

Kuba asked why keeping memory for later would help the first query. It doesn't, but two other things do. These are first queries in a new process, best of 9 in ms. "Whole process" includes its end, when the system takes all memory back:

| Query | Memory | Query | Whole process | Page faults |
|---|---|---|---|---|
| 20M rows, 2M groups | The system's allocator | 63.8 | 67.6 | 90,818 |
| | Own pool, small pages | 34.7 | 57.5 | 93,338 |
| | Own pool, large pages | 33.6 | 36.7 | 2,148 |
| | The system's allocator, with three settings | 29.2 | 32.1 | 1,499 |
| 20M rows, 8.6M groups | The system's allocator | 103.0 | 105.6 | 177,308 |
| | Own pool, small pages | 69.6 | 115.3 | 186,063 |
| | Own pool, large pages | 62.5 | 67.1 | 3,438 |
| | The system's allocator, with three settings | 58.2 | 62.6 | 2,404 |

- **Large pages are the main reason.** There are 40 to 50 times fewer pages to set up.
- **Not giving memory back during the query** looks just as good if only the query is timed, but most of that cost just moves to the end of the process. Today, the smaller query asks the system for memory 4,158 times and gives it back 4,126 times (`strace`), as every larger buffer is handled on its own.
- **The system's allocator can do all of this by itself.** The settings tell it to take memory in regions of at least 64 MB, to never treat a large buffer separately, and to keep what's freed (`MALLOC_TOP_PAD_`, `MALLOC_MMAP_THRESHOLD_`, `MALLOC_TRIM_THRESHOLD_`). Ubuntu 26.04 then uses large pages without being asked. It's the fastest of all versions here, also when [queries are repeated](#half-of-the-time-for-grouping-goes-to-getting-memory).

We haven't measured how much memory these settings keep in use.

## What the port needed

- **Executable memory:** on Linux, code is written to normal memory first, which then becomes executable.
- **`mincore`** says that files are always in memory [if the user can't write to them](20261223-execution-and-io.md#mapping-files-or-reading-them).
- **Generated code** didn't need any changes. The encoder's test now also asks `clang` whether a Neoverse V3 has every instruction.

`scripts/linux_setup.sh` prepares a fresh Ubuntu machine with all tools and data, which takes about 6 minutes on this one.

## Open questions

- Which sizes, for example of the hash tables, would be best on this machine? All of them were chosen on the M4.
- Why are sorted columns slow?
