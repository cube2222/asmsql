# Operators architecture

How we currently think each operator should work, collected from conversations between Kuba and Claude on 2026-12-23. No engine exists yet, but some ideas have been tried in a hand-written prototype (see below). Each section keeps **Design** apart from **Facts** (things with a source or a measurement). Designs here are ideas to try, not decisions, and may well change once we measure them. Settled decisions live in [clarifications.md](../clarifications.md).

## Workloads

Kuba's direction: ClickBench is a useful standard benchmark, but the engine must not be great on ClickBench and mediocre elsewhere. Integer workloads in particular matter as well.

**Facts.** ClickBench has 43 queries over one table. None has a join, 29 group, 32 have a `LIMIT`, and 7 filter on the same `CounterID = 62`. Its authors describe the dataset as intentionally "dirty", for example with no proper logical types in the Parquet files.

**Design.** An operator idea should be justified by more than one kind of workload. The set we have in mind:

| Workload | What it stresses |
|---|---|
| ClickBench subset | Strings, high-cardinality grouping, distinct counts, top-N |
| TPC-H queries | Joins, decimal and date arithmetic, subqueries |
| Integer and float columns, from memory and Parquet | Expressions, filters at varying selectivity, integer decoding, integer-key grouping and joins |
| `range()`-style sources | Pure operator loops. Too predictable for branches and caches to be used alone |

Sources: [ClickBench README](https://github.com/ClickHouse/ClickBench/blob/main/README.md), [query list](https://github.com/ClickHouse/ClickBench/blob/main/duckdb-parquet/queries.sql) (counts are ours)

## Prototype results

**Facts.** The [prototype](../poc/README.md) has hand-written Rust and NEON versions of four queries. All results were checked against DuckDB. Times are the best of 7 warm runs with 10 threads on this M4, against DuckDB 2.0.1 (Homebrew) and DataFusion 56.0.0 (built for the local CPU), both with default settings. Their timers only have 1 ms resolution.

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

The prototype uses one fixed variant per query, but it's still an upper bound, not a prediction. It doesn't check for overflow, only supports null-free data and can't spill to disk. "Memory" means plain arrays for the prototype, DuckDB's own compressed table, and DataFusion's in-memory table.

**Measuring on this machine.** It's a MacBook Air without a fan. Under sustained load, unchanged code ran up to 40% slower. The table comes from a benchmark that pauses between measurements, and whose control query took the same time at the start and the end.

The findings below come from the first runs of the prototype:

- **Decompression is most of the plain Parquet time.** Snappy alone takes 12 of the 16 ms in the first query, and 36 of the 48 ms for `URL`. It uses the Rust `snap` crate; other implementations weren't tried.
- **The simple filter is limited by memory bandwidth.** It reads 240 MB in 2.2 ms, or about 110 GB/s. One thread already manages 73 GB/s.
- **Delta-packed data is cheap to read.** The two columns take 115 MB instead of 240 MB, and this random data barely compresses further, so Snappy has little to do.
- **Opening the file for each run added 2-4 ms** compared with keeping it mapped. Page faults are the likely cause, but this wasn't checked.

## Execution shape

**Design.** A query is split into pipelines, and generated code runs a whole pipeline over one piece of input at a time. There are three sizes:

- **Morsel:** what a thread claims. Roughly 100K rows, or a Parquet row group.
- **Batch:** about 1-2K rows by default, so that its columns fit in L1. See below for choosing it per pipeline.
- **Step:** rows per loop iteration. Chosen per loop at compile time: start from the lane count of the narrowest hot column, and reduce it if the loop would run out of vector registers.

A pipeline is one loop by default, keeping values in registers. We split it, with a small buffer in between, where one loop would waste work:

- after a selective filter, so later SIMD work runs on dense data
- before probing a large hash table, so that cache misses overlap

Each size has its own tradeoff:

| Size | Costs when bigger | Costs when smaller |
|---|---|---|
| Step | Registers: 16 `i64` rows take 8 of the 32 vector registers per column | Less parallelism, more loop overhead per row |
| Batch | Cache space for the buffers at each split | More loop startups, fewer overlapping cache misses |
| Morsel | Uneven finish across threads, slower reaction to `LIMIT` | More scheduling overhead |

Buffers are only needed where a pipeline is split, and each thread can reuse its own. Their size is the batch's row count times the width of the columns still needed after the split. For example, 8 columns of 8 bytes take 64 KB at 1K rows and 128 KB at 2K. Across 10 threads that is little memory, so the limit is cache, not allocation.

Batch size could therefore be chosen per pipeline at compile time: take a cache budget and divide it by the row width at the widest split. A narrow integer pipeline might get 4K rows and a wide one 512. Passing strings as references into the page keeps rows narrow, but the page must stay in memory while they are in use.

Generated code never waits for IO. IO tasks fill a bounded buffer, and CPU threads take ready morsels from it.

**Facts.**

- The morsel paper settled on about 100,000 tuples. In its test, scheduling overhead became negligible above 10,000. ([Leis et al. 2014](https://db.in.tum.de/~leis/papers/morsels.pdf), sections 3 and 3.3)
- Relaxed operator fusion adds such staging points to compiled pipelines to allow prefetching and SIMD. It reports up to 2.2x lower execution time on OLAP queries. ([Menon et al. 2017](https://www.vldb.org/pvldb/vol11/p1-menon.pdf))
- In a comparison of the two models, compiled code was better at computation that stays in registers, and vectorized code at hiding cache misses. The join advantage grew to 40% with larger data. The authors credit the simple probe loop, which lets the CPU have more loads in flight. ([Kersten et al. 2018](https://www.vldb.org/pvldb/vol11/p2209-kersten.pdf), section 4.1)

These were measured on x86 servers, not on Apple Silicon. In the prototype on the M4:

- **Step size hardly matters.** Steps of 4, 8 and 16 rows were within 3% with two aggregates, even on cached data. With five, 16 was about 5% slower, and it's the only kernel that runs out of vector registers and spills to the stack.
- **Batch size hardly matters either.** From 256 to 4K rows, single-threaded times differed by about 5%. 16K rows was up to 9% slower than the best. So choosing it per pipeline looks like a low priority.

This M4 has 128 KB of L1 data cache per performance core and 64 KB per efficiency core (from `sysctl hw.perflevel0.l1dcachesize` and `hw.perflevel1.l1dcachesize`).

## Parquet scan

### Who does what

**Design.** Kuba's requirement is that generated code works directly on raw Parquet buffers. We don't want a type-generic Rust reader handing decoded arrays to it.

- **Rust:** footers, page headers, IO, decompression.
- **Generated code:** everything that touches values, meaning definition levels, run-length and bit-packed data, dictionary codes, plain values and the delta encodings.

A single fused loop over all columns is often impossible, because columns can differ in encoding, bit width and page boundaries. So the unit is a **kernel per column**, specialized to encoding, bit width, type, nullability *and what the query does with the column*. Kernels are generated when first needed and cached. Later kernels only decode surviving rows, where the encoding allows it.

Decompressed pages will probably be the biggest buffers, whatever the batch size. Decompress page by page and reuse the buffers, never a whole column chunk at once.

**Facts.**

- In the prototype, a kernel per bit width handled both dictionary codes and delta-packed integers.
- A dictionary-encoded data page stores its code bit width in its first value byte, so the width isn't known when the query is planned. If a dictionary grows too big, the writer falls back to plain encoding partway through a column chunk. ([Encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md))
- Nulls aren't stored among the values. They exist only in the definition levels, so a nullable column's values don't line up with row numbers. ([Parquet README](https://github.com/apache/parquet-format/blob/master/README.md#nulls))

### Dictionary-encoded columns

**Design.** Work on codes and avoid producing values:

- **Filter:** evaluate the predicate once per dictionary entry, then turn codes into a row mask. A long run passes or fails as a whole.
- **Group by:** map each code to its group once per row group, so grouping becomes an array lookup. This pays off when the dictionary is much smaller than the row group, so it needs a fallback.
- **Expressions:** a function of one column can also be computed once per entry.

A dictionary entry may occur only in rows that another filter removes. If evaluating it fails, for example on a bad cast, the error must wait until a surviving row uses that entry.

### Numeric columns

**Design.** Integers often won't have a dictionary, so they need their own fast paths:

- **Plain:** values are already an array. Load them straight into vector registers and fuse the scan with the filter and aggregate.
- **Delta-packed:** unpack miniblocks and compute the running sum with SIMD. Each block stores its minimum delta. If that isn't negative, the block is sorted, and together with the bit widths it bounds the block's values. A range filter can then accept or reject the block without producing its values. The deltas still have to be summed, because the next block starts from the last value of this one (inference from the format, ignoring overflow).
- **Byte-stream-split floats:** re-interleave with NEON zips or table lookups.

### Plain strings

**Design.** Each value is a 4-byte length followed by its bytes, so finding row N means walking all lengths before it. Dictionary tricks don't help here. Ideas so far:

- compare length and first bytes before looking at the rest
- for a rare `LIKE '%x%'`, search the page buffer as one block (only 8% faster than per-value search in the prototype, so not a priority). A page without matches is skipped without walking its lengths. Otherwise walk them to map matches to rows, rejecting any match that isn't fully inside one value. Per-value search is better when matches are common or few rows are left to check, so we'd need both
- keep references into the page buffer instead of copying, and copy only what outlives it, such as new group keys

### What real files look like

**Facts.** We inspected ClickBench partitions 0 and 50 (1M rows each) with DuckDB's `parquet_metadata` and a small page-header parser, and two synthetic files written by DuckDB 1.5.6.

| | ClickBench, 2 partitions | DuckDB, default | DuckDB, `parquet_version v2` |
|---|---|---|---|
| Rows per row group | 102K-549K | up to 123K | up to 123K |
| High-cardinality integers | Dictionary, some falling back to plain | Plain | Delta-packed |
| High-cardinality doubles | (no float columns) | Plain | Byte-stream-split |
| High-cardinality strings | Dictionary, then plain | Plain | Delta-length |

More on the ClickBench files:

- **Dictionary codes cover 96% of values, but plain data is 92-95% of the uncompressed data page bytes.** Almost all of that is `URL`, `Title`, `Referer` and `OriginalURL`. Dictionary tricks therefore help most columns, but not the biggest ones.
- **Dictionaries can be large.** `UserID` has up to 124K entries for 385K rows, while `RegionID` has 347-1,582.
- **Bit width never changed within a column chunk** in any of the 630 chunks, although the format allows it.
- **Pages can be huge.** Most column chunks are a single page, up to 549K rows. `Title` in one row group is 97 MB uncompressed over 85 pages, about 1.1 MB each. In every row group at least 90 of 105 columns share the same page boundaries.
- **All columns are nullable, but there isn't a single null.**
- All data pages are V1 and Snappy-compressed.

This is a small sample, and says little about files from Spark, Arrow or pandas.

**What follows for the design** (inference):

- A null-free fast path is needed for nullable columns.
- With few large row groups, one row group per morsel may leave cores idle at the end of a scan. Splitting one means starting in the middle of a page, which run-length and delta data don't directly support.

Sources: [ClickBench partitions](https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet) (`hits_0`, `hits_50`), [Encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md)

### Where the time goes

**Facts.** One filter plus a 6-group aggregation over 20M synthetic rows, DuckDB 1.5.6, this M4, warm page cache:

| Source | Time |
|---|---|
| DuckDB native table | 41 ms |
| Parquet, Snappy | 78 ms |
| Parquet, zstd | 87 ms |

Grouping the same rows by a key with about 2M distinct values took 130 ms from the table and 156 ms from zstd Parquet. So decoding is about half the time in the first query and a small part of the second. JIT doesn't speed up decompression itself.

## Scan predicates that change at runtime

**Design.** Several operators learn something mid-query that lets the scan skip data. The scan should take one kind of runtime-updatable predicate, used by all of them:

- **top-N:** the current nth-best value
- **hash join:** min/max or a Bloom filter over the build keys
- **`LIMIT`:** "nothing more is needed" as the extreme case

They can apply at several levels: file, row group, page, dictionary, then row.

**Facts.** This is proven elsewhere. DataFusion uses one "dynamic filter" mechanism for both top-N and hash joins. DuckDB added join filter pushdown in 1.1. ([DataFusion blog](https://datafusion.apache.org/blog/2025/09/10/dynamic-filters/), [DuckDB 1.1 announcement](https://duckdb.org/2024/09/09/announcing-duckdb-110))

## Filter

**Design.** A filter produces a mask. What happens next depends on how many rows survive:

- **Most survive:** keep the mask and compute on all lanes.
- **Few survive:** compact into dense buffers or row indexes and continue in a new loop. NEON has no compress instruction, so this needs table lookups or a scalar path.
- **None survive in a batch:** skip decoding the remaining columns.

With several predicates, first run the ones that drop the most rows per unit of cost. Estimates for raw files are often poor, so workers could measure this and reorder between morsels. With a kernel per column, that mostly means calling them in a different order. Only predicates that can't raise errors are safe to reorder: swapping `x <> 0 AND 10 / x > 2` could make a working query fail.

**Facts.** In the prototype, on cached data with one thread, compacting to row indexes beat masking up to somewhere between 10% and 30% of rows passing with two aggregates, and between 50% and 90% with five. So the more work comes after the filter, the more often compacting pays off.

## Aggregation

**Design.** The right strategy depends on the key, and one hash table design won't cover everything:

- **No key:** accumulators stay in registers, with several per aggregate to break dependency chains.
- **Small integer range:** use `key - min` as an array index, with no hashing or key comparison. Parquet min/max statistics can give the range up front.
- **Dictionary-encoded key:** map codes to groups once per row group, as above.
- **Many groups:** each thread aggregates into a small, cache-sized table. When it fills up, its partial groups are split into partitions by hash bits. Threads then merge whole partitions, so they never contend for a group. Hash, prefetch, then update, in batches.
- **Nearly unique keys:** the first table combines almost nothing, so detect this and partition rows directly.
- **Feeding the next operator:** push each finished partition onward while it's still in cache.
- **String keys:** store the hash and length inline, so most mismatches never touch the string.

Generated code handles inserting, updating *and* merging, specialized to the key layout and aggregates. Integer sums need a defined overflow behavior.

**Facts from papers** (Kuba suggested looking at HyPer's approach to merging):

- HyPer has the same two phases. Each thread pre-aggregates into a small fixed-size table to catch heavy hitters, and flushes it to overflow partitions when it's full. Threads then aggregate one partition at a time, and push its result into the next operator right away. It doesn't rely on optimizer estimates. ([Leis et al. 2014](https://db.in.tum.de/~leis/papers/morsels.pdf), section 4.4)
- A 2025 paper argues for one shared table instead. It gives each group a number through a concurrent hash table, then updates aggregates either atomically or per thread. This matched or beat pre-aggregation with partitioning in most of its tests, but atomic updates scaled badly with few or very hot groups. Its main tests assumed that the number of groups is known, and it names resizing and spilling as weaknesses. It concludes that no single method is best everywhere. ([Xue and Marcus 2025](https://www.vldb.org/pvldb/vol19/p523-marcus.pdf), sections 3.2, 4.1 and 6)

**Facts from the prototype.** 20M in-memory rows, 10 threads, best of 7 runs in ms:

| Keys | DuckDB | DataFusion | Partition all rows | Pre-aggregate (HyPer) | Adaptive | Shared, atomic |
|---|---|---|---|---|---|---|
| 1,000 groups | 15 | 11 | 16 | 4.5 | 4.7 | 110 |
| 2M groups | 134 | 136 | 22 | 47 | 29 | 38 |
| Half the rows in one group | 97 | 141 | 38 | 34 | 34 | 802 |
| All distinct | 189 | 157 | 45 | 71 | 53 | 71 |

- The two engines were measured in a separate run from our strategies.
- Partitioning uses 256 partitions here, and the per-thread table has 64K slots.
- **Adaptive** starts with pre-aggregation. If a thread's first full table has more than 7 groups per 10 rows, that thread sends its remaining rows straight to the partitions. It stayed within about 35% of the best on every key distribution, without knowing anything up front.
- The shared table is not the paper's design. It keeps the sums inside the table and updates them atomically, so all threads fight over a hot group. The paper keeps them in separate arrays, optionally one per thread, which avoids that. Ours was also told the number of groups.

## Hash tables: when to prefetch

**Facts.** The prototype updated existing groups in one table from a single performance core. A fused loop was as good as any until the table outgrew the 16 MB L2 cache:

| Table size | Fused | Split, no prefetch | Split with prefetch |
|---|---|---|---|
| 128 KB | 2.5 ns/row | 2.3 | 2.5 |
| 8 MB | 3.5 | 3.3 | 3.6 |
| 16 MB | 4.3 | 4.2 | 3.3 |
| 64 MB | 7.4 | 7.8 | 5.0 |

Splitting the loop without prefetching gained at most about 10%, and nothing on large tables. With all cores busy the L2 is shared, and efficiency cores only have 4 MB, so the cutoff is probably lower there (not measured). Joins weren't tested.

## Hash join

**Design.** Build and probe are separate pipelines. The probe runs in stages over a batch: hash, prefetch, compare keys, then fetch the payload. When the build side fits in cache, staging isn't worth it and the probe can stay fused. One way to decide is to compile the probe pipeline only after the build finishes, when the table's exact size is known.

A finished build publishes a runtime predicate to the probe-side scan.

## Sort and top-N

**Design.** `ORDER BY x LIMIT n` keeps the best n rows per thread. The scan can't simply stop, but the shared nth-best value becomes a runtime predicate that tightens over time and can skip whole row groups using min/max statistics. Payload columns are fetched only for the final rows.

This doesn't help when ordering by an aggregate such as `COUNT(*)`, because its value isn't known until the scan is done. A full sort hasn't been discussed yet.

## LIMIT

Kuba raised the question of how a `LIMIT` stops the nodes underneath it.

**Design.** Each `LIMIT` has a shared row counter and a "done" flag. Workers reserve output rows from the counter and check the flag between batches, so the hot loop pays nothing and each worker overshoots by at most a batch. When it's set, no more morsels are handed out and pending IO is cancelled.

- **Start small.** `LIMIT 10` shouldn't fetch ten row groups from S3, so morsel size and prefetching ramp up.
- **Scope.** Only pipelines feeding that `LIMIT` stop. A hash join still has to finish its build side before probing.
- **Grouping without ordering.** For `GROUP BY k LIMIT n`, once all workers agree on n groups, rows of other groups can be dropped. The scan must still finish.
- **Laterals.** State is per outer row and has to be reset.
- **`EXISTS`** behaves like `LIMIT 1`.

**Facts.** Morsel-driven engines already cancel queries this way, by checking a marker whenever a morsel finishes ([Leis et al. 2014](https://db.in.tum.de/~leis/papers/morsels.pdf), section 3.2). Checking per batch is finer-grained. A page still has to be decompressed as a whole before its first row can be read, and we saw pages of up to 549K rows.

## Subqueries and lateral joins

**Design.** Decorrelate by default, but keep the lateral join as a physical operator. Kuba wants it for cases such as joining with an external database that is too large or slow to scan, where point lookups work better. For those, outer rows should be sent in batches.

**Facts.** Neumann and Kemper describe a generic approach to unnesting arbitrary correlated queries. We have only read the abstract. ([Unnesting Arbitrary Queries, BTW 2015](https://dl.gi.de/items/137d6917-d8fe-43aa-940b-e27da7c01625))

## Open questions

- What do Parquet files from Spark, Arrow and pandas look like in terms of encodings, page sizes and nulls?
- How do we split a large single-page row group between threads?
- Can Snappy be decompressed faster on the M4 than by the Rust `snap` crate, and how does zstd compare?
- At what table size does prefetching pay off with all cores busy, and for join probes?
- How long does generating one column kernel take, and how many distinct ones does a typical query need?
- What happens when aggregation or join state doesn't fit in memory?
