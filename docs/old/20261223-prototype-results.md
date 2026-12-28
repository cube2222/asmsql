# Hand-written prototype: results

Before building a compiler, we wrote a few queries by hand in Rust and NEON, to see how fast generated code could be. The code was in `poc/`, and is still in the history, such as with `jj file show -r 45a22871 poc/README.md`. Everything here was measured on 2026-12-23 on Kuba's MacBook Air, and all prototype results were checked against DuckDB.

## Against DuckDB and DataFusion

Best of 7 warm runs, 10 threads. DuckDB 2.0.1 from Homebrew and DataFusion 56.0.0 built for the local CPU, both with default settings. Their timers only have 1 ms resolution.

| Query | Source | DuckDB | DataFusion | Prototype | Before our own Snappy |
|---|---|---|---|---|---|
| Integer filter (50% pass), sum and count, 20M rows | memory | 7 ms | 4 ms | 2.2 ms | |
| | Parquet, plain + Snappy | 23 ms | 24 ms | 14 ms | 16 ms |
| | Parquet, delta + Snappy | 15 ms | 12 ms | 6.1 ms | 5.4 ms |
| Same filter, five aggregates | memory | 17 ms | 9 ms | 3.7 ms | |
| | Parquet, plain + Snappy | 37 ms | 41 ms | 19 ms | 20 ms |
| | Parquet, delta + Snappy | 31 ms | 26 ms | 10 ms | 8.7 ms |
| `GROUP BY` integer, 2M groups, 20M rows | memory | 137 ms | 135 ms | 28 ms | |
| | Parquet, plain + Snappy | 163 ms | 164 ms | 41 ms | 41 ms |
| | Parquet, delta + Snappy | 151 ms | 150 ms | 32 ms | 32 ms |
| `URL LIKE '%google%'`, 10M ClickBench rows | memory | 47 ms | 17 ms | 8.2 ms | |
| | Parquet | 110 ms | 94 ms | 27 ms | 47 ms |
| Top 10 `SearchPhrase`, 10M ClickBench rows | memory | 23 ms | 23 ms | 15 ms | |
| | Parquet | 44 ms | 36 ms | 20 ms | 22 ms |

The last column is an earlier version that used the Rust `snap` crate, see [Snappy](#snappy).

Each query uses one fixed prototype variant, but treat the numbers as an upper bound:

- The prototype has no overflow checks, no null support beyond checking that there are none, and no spilling to disk.
- "Memory" isn't the same thing for everyone: plain arrays for the prototype, DuckDB's own compressed table, and DataFusion's in-memory table.
- Planning and compiling a query aren't included for the prototype, as it does neither.

DuckDB 1.5.6 performed about the same as 2.0.1 on these queries.

Source: `cargo run --release -- compare` in `poc/`

## Where the time goes

- **Decompression dominated plain Parquet.** With the Rust `snap` crate, Snappy alone took 12 of the 16 ms in the two-aggregate filter, and 36 of the 47 ms for `URL`. Our own version, described below, made it faster, but it's still the largest part of both.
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

The engine now has its own version of the adaptive strategy, which is [faster in most of these cases](20261223-grouping-results.md).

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

## Snappy

This is about our first version. The engine now has a [faster one](20261223-snappy-experiments.md#1-a-faster-loop), which only needs a single page.

We compared the Rust `snap` crate 1.1.2, Google's C++ library 1.3.1 from Homebrew, and our own decompressor. One performance core, GB/s of output:

| Column | Output per element | Rust | C++ | Ours, 1 page | Ours, 3 pages at once |
|---|---|---|---|---|---|
| `v`, random 8-byte integers | 4 bytes | 1.9 | 2.0 | 1.5 | 3.6 |
| `URL`, ClickBench `hits_0` | 21 bytes | 3.8 | 8.4 | 7.3 | 15.9 |
| `URL`, ClickBench `hits_50` | 14 bytes | 2.7 | 6.0 | 4.8 | 11.0 |
| `Title`, ClickBench `hits_0` | 15 bytes | 3.8 | 6.8 | 5.3 | 12.5 |
| `SearchPhrase`, ClickBench `hits_50` | 6 bytes | 1.7 | 2.8 | 2.1 | 4.7 |
| `UserID`, ClickBench `hits_0` | 23 bytes | 7.5 | 9.7 | 7.4 | 8.5 |
| `l_orderkey`, TPC-H from DuckDB | 12 bytes | 3.1 | 4.5 | 3.8 | 7.8 |
| `l_extendedprice`, TPC-H from DuckDB | 4 bytes | 1.8 | 2.0 | 1.5 | 3.6 |
| `l_comment`, TPC-H from DuckDB | 6 bytes | 2.0 | 2.9 | 2.1 | 5.3 |
| `l_orderkey`, TPC-H from PyArrow | 8 bytes | 2.7 | 3.5 | 2.7 | 5.6 |
| `l_comment`, TPC-H from PyArrow | 6 bytes | 2.0 | 2.9 | 2.1 | 5.2 |

With 10 threads, in ms:

| Columns | Rust | C++ | Ours, 3 pages at once |
|---|---|---|---|
| `a` and `v`, plain | 14.0 | 12.5 | 9.6 |
| `URL`, 10 partitions | 37 | 19 | 15 |
| `SearchPhrase`, 10 partitions | 6.5 | 3.9 | 3.7 |
| `l_orderkey`, `l_partkey`, `l_extendedprice` | 10.0 | 8.4 | 6.4 |
| `l_comment` | 15.2 | 11.4 | 7.9 |

- **It holds up beyond ClickBench, but only after a fix.** Kuba asked whether we were tuning for one dataset. TPC-H showed that we partly were: the first version ran `l_orderkey` at 2.5 GB/s, slower than both libraries. Sorted columns with repeated values become copies that overlap their own output, which are rare in ClickBench and used to take the slow path. Handling them directly also made `UserID` and `SearchPhrase` faster.
- **Working on several pages at once is what makes it fast.** An element's position depends on the one before, which costs C++ about 9-11 cycles per element on `v` and `URL`, whatever its length. Pages are independent, so one core can interleave their steps. Three pages were best. For a single page, C++ is faster than ours.
- **Avoiding unpredictable branches matters.** Always copying 64 bytes was much faster on strings than copying 16 or 32 and branching for more.
- **What the compiler does matters.** In our first version, it kept the positions in memory instead of registers, and turned a conditional select into a branch. Restructuring the code around both made a single page about 1.5x faster on `v`.
- **Pages decompressed together should be from the same column.** Mixing `a`, which finishes almost at once, with `v` left single pages running alone, and was slower than the Rust crate (16.8 against 13.1 ms).
- **The gain shrinks with 10 threads:** over C++, from about 1.9x to 1.25x on `URL`, and to 1.3-1.45x on the TPC-H columns. We haven't looked into why.
- **Long literals are still a weak spot.** They're about 5% of the elements in `UserID`, where we remain slightly behind C++.

In whole queries, measured before that fix, `URL LIKE` went from 47 to 27 ms. The filters on plain data gained 7-13%. Those on delta-packed data got slightly slower, possibly because each thread now works on three row groups at once and so needs bigger buffers.

Not tried: files from Spark, decompressing in cache-sized pieces, writing the loop directly in assembly, and zstd.

Source: `snappy` and `decompress` benchmarks, `src/snappy.rs`

## The machine, and how to measure on it

- Apple M4, 4 performance and 6 efficiency cores, 16 GB of memory.
- L1 data cache: 128 KB per performance core, 64 KB per efficiency core. L2: 16 MB and 4 MB. (`sysctl hw.perflevel0`, `hw.perflevel1`)
- **It has no fan and slows down under sustained load.** In one long session, unchanged code ran up to 40% slower. The `compare` benchmark pauses between measurements, and repeats a control query at the end to detect this.
