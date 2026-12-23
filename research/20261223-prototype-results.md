# Hand-written prototype: results

Before building a compiler, we wrote a few queries by hand in Rust and NEON, to see how fast generated code could be. The code and setup steps are in [poc/](../poc/README.md). Everything here was measured on 2026-12-23 on Kuba's MacBook Air, and all prototype results were checked against DuckDB.

## Against DuckDB and DataFusion

Best of 7 warm runs, 10 threads. DuckDB 2.0.1 from Homebrew and DataFusion 56.0.0 built for the local CPU, both with default settings. Their timers only have 1 ms resolution.

| Query | Source | DuckDB | DataFusion | Prototype |
|---|---|---|---|---|
| Integer filter (50% pass), sum and count, 20M rows | memory | 7 ms | 4 ms | 2.2 ms |
| | Parquet, plain + Snappy | 23 ms | 23 ms | 16 ms |
| | Parquet, delta + Snappy | 15 ms | 12 ms | 5.4 ms |
| Same filter, five aggregates | memory | 17 ms | 9 ms | 3.7 ms |
| | Parquet, plain + Snappy | 37 ms | 40 ms | 20 ms |
| | Parquet, delta + Snappy | 31 ms | 27 ms | 8.7 ms |
| `GROUP BY` integer, 2M groups, 20M rows | memory | 134 ms | 136 ms | 28 ms |
| | Parquet, plain + Snappy | 162 ms | 165 ms | 41 ms |
| | Parquet, delta + Snappy | 155 ms | 150 ms | 32 ms |
| `URL LIKE '%google%'`, 10M ClickBench rows | memory | 46 ms | 16 ms | 8.3 ms |
| | Parquet | 109 ms | 93 ms | 47 ms |
| Top 10 `SearchPhrase`, 10M ClickBench rows | memory | 22 ms | 23 ms | 15 ms |
| | Parquet | 45 ms | 36 ms | 22 ms |

Each query uses one fixed prototype variant, but treat the numbers as an upper bound:

- The prototype has no overflow checks, no null support beyond checking that there are none, and no spilling to disk.
- "Memory" isn't the same thing for everyone: plain arrays for the prototype, DuckDB's own compressed table, and DataFusion's in-memory table.
- Planning and compiling a query aren't included for the prototype, as it does neither.

DuckDB 1.5.6 performed about the same as 2.0.1 on these queries.

Source: `cargo run --release -- compare` in `poc/`

## Where the time goes

- **Decompression dominates plain Parquet.** Snappy alone takes 12 of the 16 ms in the two-aggregate filter, and 36 of the 47 ms for `URL`. This is the Rust `snap` crate; nothing else was tried.
- **The simple filter is limited by memory bandwidth.** It reads 240 MB in 2.2 ms, or about 110 GB/s. A single thread already reaches 73 GB/s.
- **Delta-packed integers are cheap.** The same two columns take 115 MB instead of 240 MB, and Snappy has little left to compress, so it takes only 1.3 ms.
- **Opening the file for each run adds 2-4 ms** compared with keeping it mapped. Page faults are the likely cause (not checked).

Source: `decompress` and `filter` benchmarks

## Loop shape

**Step size (rows per iteration) hardly matters.** Steps of 4, 8 and 16 rows were within 3% with two aggregates, even on cached data. With five aggregates, 16 was about 5% slower. That is also the only kernel that runs out of vector registers and spills to the stack (seen in the disassembly).

**Batch size hardly matters either.** From 256 to 4K rows, times differed by about 5%. 16K rows was up to 9% slower than the best.

**Compacting after a filter pays off when the work after it is expensive.** Cached data, one thread, ns per 100 rows:

| Rows passing | 2 aggregates, mask | 2 aggregates, compact | 5 aggregates, mask | 5 aggregates, compact |
|---|---|---|---|---|
| 1% | 12.9 | 10.6 | 34.7 | 10.6 |
| 10% | 12.7 | 11.8 | 34.7 | 13.4 |
| 30% | 12.7 | 15.5 | 34.7 | 21.1 |
| 50% | 12.7 | 18.7 | 34.7 | 28.2 |
| 90% | 12.7 | 25.4 | 34.7 | 42.3 |

"Mask" computes on all rows in one loop and ignores the ones that fail. "Compact" first collects the indexes of passing rows, then handles only those in a second, scalar loop.

Source: `filter-kernels` benchmark

## Grouping strategies

20M in-memory rows, 10 threads, ms:

| Keys | Partition all rows | Pre-aggregate (HyPer) | Adaptive | Shared, atomic | DuckDB | DataFusion |
|---|---|---|---|---|---|---|
| 1,000 groups | 16 | 4.5 | 4.7 | 110 | 15 | 11 |
| 2M groups | 22 | 47 | 29 | 38 | 134 | 136 |
| Half the rows in one group | 38 | 34 | 34 | 802 | 97 | 141 |
| All distinct | 45 | 71 | 53 | 71 | 189 | 157 |

- **Partition:** each thread splits its rows into 256 partitions by hash, then each partition is aggregated by one thread.
- **Pre-aggregate:** each thread first aggregates into a 64K-slot table, and flushes it to the partitions when it's full.
- **Adaptive:** starts with pre-aggregation. If a thread's first full table has more than 7 groups per 10 rows, that thread partitions its remaining rows directly. It stayed within about 35% of the best strategy each time, without knowing anything up front.
- **Shared:** one table with the sums inside, updated atomically, and told the number of groups. All threads fight over a hot group. This is *not* the design from the [2025 paper on shared tables](https://www.vldb.org/pvldb/vol19/p523-marcus.pdf), which we haven't tried.

The two engines were measured in a separate run from the strategies.

Source: `group` and `compare` benchmarks

## Prefetching in hash tables

Updating existing groups in one table, one performance core, ns per row:

| Table size | Fused loop | Split, no prefetch | Split with prefetch |
|---|---|---|---|
| 128 KB | 2.5 | 2.3 | 2.5 |
| 8 MB | 3.5 | 3.3 | 3.6 |
| 16 MB | 4.3 | 4.2 | 3.3 |
| 64 MB | 7.4 | 7.8 | 5.0 |

Prefetching only helps once the table reaches the size of the 16 MB L2 cache. Splitting the loop without prefetching never gained more than about 10%. With all cores busy the L2 is shared, so the cutoff is probably lower (not measured). Join probes weren't tested.

Source: `probe` benchmark

## Strings

- **Searching a whole page at once** for `LIKE '%google%'` was only about 8% faster than searching each value, from memory.
- **Working on dictionary codes** is what the Parquet version of the `SearchPhrase` query does: it counts codes, and touches each string once per dictionary entry. We have no version without this to compare it with.

Source: `strings` benchmark

## The machine, and how to measure on it

- Apple M4, 4 performance and 6 efficiency cores, 16 GB of memory.
- L1 data cache: 128 KB per performance core, 64 KB per efficiency core. L2: 16 MB and 4 MB. (`sysctl hw.perflevel0`, `hw.perflevel1`)
- **It has no fan and slows down under sustained load.** In one long session, unchanged code ran up to 40% slower. The `compare` benchmark pauses between measurements, and repeats a control query at the end to detect this.
