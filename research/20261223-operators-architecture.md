# Operators architecture

How we currently think each operator should work, collected from conversations between Kuba and Claude on 2026-12-23. No engine exists yet. Designs here are ideas to try, not decisions, and are kept apart from **Facts**. Settled decisions live in [clarifications.md](../clarifications.md).

Related notes: [prototype results](20261223-prototype-results.md) has the measurements, [file formats](20261223-file-formats.md) covers Parquet, [execution and IO](20261223-execution-and-io.md) covers scheduling and fetching data, and [compiling queries](20261223-compiling-queries.md) covers the IR and code generation.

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

## Execution shape

**Design.** A query is split into pipelines, and generated code runs a whole pipeline over one piece of input at a time. There are three sizes:

- **Morsel:** what a thread claims. Roughly 100K rows, or a Parquet row group.
- **Batch:** about 1-2K rows.
- **Step:** rows per loop iteration. The main thing is to stay within the 32 vector registers.

A pipeline is one loop by default, keeping values in registers. We split it, with a small buffer in between, where one loop would waste work:

- after a selective filter, so later SIMD work runs on dense data
- before probing a hash table that doesn't fit in the L2 cache, so that cache misses overlap

Each size has its own tradeoff:

| Size | Costs when bigger | Costs when smaller |
|---|---|---|
| Step | Registers: 16 `i64` rows take 8 of the 32 vector registers per column | Less parallelism, more loop overhead per row |
| Batch | Cache space for the buffers at each split | More loop startups, fewer overlapping cache misses |
| Morsel | Uneven finish across threads, slower reaction to `LIMIT` | More scheduling overhead |

Buffers are only needed where a pipeline is split, and each thread can reuse its own. Their size is the batch's row count times the width of the columns still needed after the split. For example, 8 columns of 8 bytes take 64 KB at 1K rows and 128 KB at 2K. Across 10 threads that is little memory, so if anything the limit is cache, not allocation.

We considered choosing the step per loop and the batch per pipeline at compile time. In the prototype neither made much difference, so fixed sizes should do for now.

Passing strings as references into the page keeps rows narrow, but the page must stay in memory while they are in use.

Generated code never waits for IO. See [execution and IO](20261223-execution-and-io.md).

**Facts.**

- The morsel paper settled on about 100,000 tuples. In its test, scheduling overhead became negligible above 10,000. ([Leis et al. 2014](https://db.in.tum.de/~leis/papers/morsels.pdf), sections 3 and 3.3)
- Relaxed operator fusion adds such staging points to compiled pipelines to allow prefetching and SIMD. It reports up to 2.2x lower execution time on OLAP queries. ([Menon et al. 2017](https://www.vldb.org/pvldb/vol11/p1-menon.pdf))
- In a comparison of the two models, compiled code was better at computation that stays in registers, and vectorized code at hiding cache misses. The join advantage grew to 40% with larger data. The authors credit the simple probe loop, which lets the CPU have more loads in flight. ([Kersten et al. 2018](https://www.vldb.org/pvldb/vol11/p2209-kersten.pdf), section 4.1)
- These papers measured x86 servers. On the M4, steps of 4 to 16 rows and batches of 256 to 4K rows were all within about 5% of each other. ([Prototype](20261223-prototype-results.md#loop-shape))

## Parquet scan

### Who does what

**Design.** Kuba's requirement is that generated code works directly on raw Parquet buffers. We don't want a type-generic Rust reader handing decoded arrays to it.

- **Rust:** footers, page headers, IO, decompression.
- **Generated code:** everything that touches values, meaning definition levels, run-length and bit-packed data, dictionary codes, plain values and the delta encodings.

A single fused loop over all columns is often impossible, because columns can differ in encoding, bit width and page boundaries. So the unit is a **kernel per column**, specialized to encoding, bit width, type, nullability *and what the query does with the column*. Kernels are generated when first needed and cached. Later kernels only decode surviving rows, where the encoding allows it.

Decompressed pages will probably be the biggest buffers, whatever the batch size. Decompress page by page and reuse the buffers, never a whole column chunk at once. Going further and decompressing in [cache-sized pieces](20261223-execution-and-io.md#decompression-as-part-of-the-scan) is the biggest known opportunity for plain Parquet.

**Facts.** The prototype's kernels, one per bit width, handle both dictionary codes and delta-packed integers. In one ClickBench row group, `Title` alone is 97 MB uncompressed over 85 pages. ([File formats](20261223-file-formats.md))

### Dictionary-encoded columns

**Design.** Work on codes and avoid producing values:

- **Filter:** evaluate the predicate once per dictionary entry, then turn codes into a row mask. A long run passes or fails as a whole.
- **Group by:** map each code to its group once per row group, so grouping becomes an array lookup. This pays off when the dictionary is much smaller than the row group, so it needs a fallback. The prototype does a simple version for `SearchPhrase`: it counts codes, then adds each entry's count to its group.
- **Expressions:** a function of one column can also be computed once per entry.

A dictionary entry may occur only in rows that another filter removes. If evaluating it fails, for example on a bad cast, the error must wait until a surviving row uses that entry.

### Numeric columns

**Design.** Integers often won't have a dictionary, so they need their own fast paths:

- **Plain:** values are already an array. Load them straight into vector registers and fuse the scan with the filter and aggregate.
- **Delta-packed:** unpack miniblocks and compute the running sum with SIMD. Each block stores its minimum delta. If that isn't negative, the block is sorted, and together with the bit widths it bounds the block's values. A range filter can then accept or reject the block without producing its values. The deltas still have to be summed, because the next block starts from the last value of this one (inference from the format, ignoring overflow).
- **Byte-stream-split floats:** re-interleave with NEON zips or table lookups.

### Plain strings

**Design.** Dictionary tricks don't help here, and in ClickBench these columns are most of the bytes. Ideas so far:

- compare length and first bytes before looking at the rest
- for a rare `LIKE '%x%'`, search the page buffer as one block (only 8% faster than per-value search in the prototype, so not a priority). A page without matches is skipped without walking its lengths. Otherwise walk them to map matches to rows, rejecting any match that isn't fully inside one value. Per-value search is better when matches are common or few rows are left to check, so we'd need both
- keep references into the page buffer instead of copying, and copy only what outlives it, such as new group keys

### Consequences of real files

Inferences from the files we [inspected](20261223-file-formats.md#what-real-parquet-files-look-like):

- Nullable columns need a fast path for when there are no nulls.
- With few large row groups, one row group per morsel may leave cores idle at the end of a scan. Splitting one means starting in the middle of a page, which run-length and delta data don't directly support.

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

**Facts.** The more work comes after the filter, the more often compacting pays off. In the prototype it won up to somewhere between 10% and 30% of rows passing with two aggregates, and between 50% and 90% with five. ([Numbers](20261223-prototype-results.md#loop-shape))

## Aggregation

**Design.** The right strategy depends on the key, and one hash table design won't cover everything:

- **No key:** accumulators stay in registers, with several per aggregate to break dependency chains.
- **Small integer range:** use `key - min` as an array index, with no hashing or key comparison. Parquet min/max statistics can give the range up front.
- **Dictionary-encoded key:** map codes to groups once per row group, as above.
- **Many groups:** each thread aggregates into a small, cache-sized table. When it fills up, its partial groups are split into partitions by hash bits. Threads then merge whole partitions, so they never contend for a group.
- **Many groups that rarely repeat:** the first table combines almost nothing, so detect this at runtime and partition rows directly.
- **Feeding the next operator:** push each finished partition onward while it's still in cache.
- **String keys:** store the hash and length inline, so most mismatches never touch the string.

Generated code handles inserting, updating *and* merging, specialized to the key layout and aggregates. Integer sums need a defined overflow behavior.

**Facts from papers** (Kuba suggested looking at HyPer's approach to merging):

- HyPer has the same two phases. Each thread pre-aggregates into a small fixed-size table to catch heavy hitters, and flushes it to overflow partitions when it's full. Threads then aggregate one partition at a time, and push its result into the next operator right away. It doesn't rely on optimizer estimates. ([Leis et al. 2014](https://db.in.tum.de/~leis/papers/morsels.pdf), section 4.4)
- A 2025 paper argues for one shared table instead. A concurrent hash table gives each group a number, its "ticket", and lookups of known keys only read. The sums live in plain arrays indexed by ticket, either shared and updated atomically, or one per thread and added up at the end. This matched or beat pre-aggregation with partitioning in most of its tests, but atomic updates scaled badly with few or very hot groups. Its main tests assumed that the number of groups is known, and it names resizing and spilling as weaknesses. It concludes that no single method is best everywhere. ([Xue and Marcus 2025](https://www.vldb.org/pvldb/vol19/p523-marcus.pdf), sections 3.2, 4.1 and 6)

**Facts from the prototype.** Pre-aggregation was best with few or hot keys, and partitioning all rows with many. Switching between them at runtime stayed within about 35% of the best on every key distribution. A shared table with atomic sums inside, so not the paper's design, collapsed with a hot key: 802 ms against 34 ms. ([Numbers](20261223-prototype-results.md#grouping-strategies))

## Hash join

**Design.** Build and probe are separate pipelines. The probe runs in stages over a batch: hash, prefetch, compare keys, then fetch the payload. When the build side fits in cache, the probe can stay fused. One way to decide is to compile the probe pipeline only after the build finishes, when the table's exact size is known.

A finished build publishes a runtime predicate to the probe-side scan.

**Facts.** When updating a hash table for grouping, prefetching only paid off from about 16 MB, the size of the L2 cache. Join probes weren't tested. ([Numbers](20261223-prototype-results.md#prefetching-in-hash-tables))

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

- How do we split a large single-page row group between threads?
- At what table size does prefetching pay off with all cores busy, and for join probes?
- Does the ticket design beat adaptive pre-aggregation, for example when groups don't fit in a small table but still repeat a lot?
- What happens when aggregation or join state doesn't fit in memory?
