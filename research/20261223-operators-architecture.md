# Operators architecture

How we currently think each operator should work, collected from conversations between Kuba and Claude on 2026-12-23. So far the engine has scans, filters, calculations, aggregates with or without groups, sorting, limits, all kinds of [joins](20261224-joins-plan.md), and [subqueries](20261225-subqueries-plan.md). See the results of the [first slice](20261223-first-slice-results.md), of [grouping](20261223-grouping-results.md), of [sorting](20261223-sorting-results.md), and of [expressions](20261224-expressions-results.md).

**How to read this:** *Plan* is what we agreed to build, and *Loose idea* is something we might try, with no commitment. *Facts* have a source or a measurement. Most of this note is loose ideas. Decisions live in [clarifications.md](../clarifications.md).

Related notes: [prototype results](20261223-prototype-results.md) has the measurements, [file formats](20261223-file-formats.md) covers Parquet, [execution and IO](20261223-execution-and-io.md) covers scheduling and fetching data, and [compiling queries](20261223-compiling-queries.md) covers the IR and code generation.

## Workloads

Kuba's direction: the engine should be fast on general and diverse workloads. ClickBench and TPC-H are useful as indicators, but it must not be great on those and mediocre elsewhere. Integer workloads in particular matter as well. The [rules that follow from this](../clarifications.md#benchmarks-and-correctness) are in the decisions.

**Facts.** ClickBench has 43 queries over one table. None has a join, 29 group, 32 have a `LIMIT`, and 7 filter on the same `CounterID = 62`. Its authors describe the dataset as intentionally "dirty", for example with no proper logical types in the Parquet files.

**Plan.** An operator idea should be justified by more than one kind of workload. The set we have in mind:

| Workload | What it stresses |
|---|---|
| ClickBench subset | Strings, high-cardinality grouping, distinct counts, top-N |
| TPC-H queries | Joins, decimal and date arithmetic, subqueries |
| Integer and float columns, from memory and Parquet | Expressions, filters at varying selectivity, integer decoding, integer-key grouping and joins |
| `range()`-style sources | Pure operator loops. Too predictable for branches and caches to be used alone |

Sources: [ClickBench README](https://github.com/ClickHouse/ClickBench/blob/main/README.md), [query list](https://github.com/ClickHouse/ClickBench/blob/main/duckdb-parquet/queries.sql) (counts are ours)

## Execution shape

**Plan.** A query is split into pipelines, and generated code runs a whole pipeline over one piece of input at a time. There are three sizes:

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

Step and batch sizes are fixed for now.

Generated code never waits for IO. See [execution and IO](20261223-execution-and-io.md).

**Loose ideas.**

- Choose the step per loop and the batch per pipeline at compile time. In the prototype neither made much difference.

**Facts.**

- The morsel paper settled on about 100,000 tuples. In its test, scheduling overhead became negligible above 10,000. ([Leis et al. 2014](https://db.in.tum.de/~leis/papers/morsels.pdf), sections 3 and 3.3)
- Relaxed operator fusion adds such staging points to compiled pipelines to allow prefetching and SIMD. It reports up to 2.2x lower execution time on OLAP queries. ([Menon et al. 2017](https://www.vldb.org/pvldb/vol11/p1-menon.pdf))
- In a comparison of the two models, compiled code was better at computation that stays in registers, and vectorized code at hiding cache misses. The join advantage grew to 40% with larger data. The authors credit the simple probe loop, which lets the CPU have more loads in flight. ([Kersten et al. 2018](https://www.vldb.org/pvldb/vol11/p2209-kersten.pdf), section 4.1)
- These papers measured x86 servers. On the M4, steps of 4 to 16 rows and batches of 256 to 4K rows were all within about 5% of each other. ([Prototype](20261223-prototype-results.md#loop-shape))

## Parquet scan

### Who does what

**Plan.** Kuba's requirement is that generated code works directly on raw Parquet buffers. We don't want a type-generic Rust reader handing decoded arrays to it.

- **Rust:** footers, page headers, IO, decompression.
- **Generated code:** everything that touches values, meaning definition levels, run-length and bit-packed data, dictionary codes, plain values and the delta encodings.

A single fused loop over all columns is often impossible, because columns can differ in encoding, bit width and page boundaries. So the unit is a **kernel per column**, specialized to encoding, bit width, type, nullability *and what the query does with the column*. Kernels are generated when first needed and cached.

Decompressed pages will probably be the biggest buffers, whatever the batch size. Decompress one page of a column at a time, and reuse the buffer. Never decompress a whole column chunk at once.

**Plan, partly built.** After a filter, later kernels only decode the surviving rows, where the encoding allows it. So far, [pages without any](20261224-strings-and-floats-plan.md#how-it-works) are skipped, and functions of text only run on those rows. How that works together with `LIMIT` is under [sorting](#sort-and-top-n).

**Tried, without success.** Decompressing in cache-sized pieces [didn't make queries faster](20261223-snappy-experiments.md#3-decompressing-in-cache-sized-pieces).

**Facts.** The prototype's kernels, one per bit width, handle both dictionary codes and delta-packed integers. In one ClickBench row group, `Title` alone is 97 MB uncompressed over 85 pages. ([File formats](20261223-file-formats.md))

### Dictionary-encoded columns

**Plan.** A function of a single string column is calculated once per dictionary entry, and codes then look up the result. That includes filters such as `LIKE`, and the hash for `GROUP BY`. It's part of [strings](#strings), but the same would work for other types.

**Loose ideas.** Go further, and avoid producing values at all:

- **Filter:** a long run of the same code passes or fails as a whole.
- **Group by:** map each code to its group once per row group, so grouping becomes an array lookup. This pays off when the dictionary is much smaller than the row group, so it needs a fallback. The prototype does a simple version for `SearchPhrase`: it counts codes, then adds each entry's count to its group.

A dictionary entry may occur only in rows that another filter removes. If evaluating it fails, for example on a bad cast, the error must wait until a surviving row uses that entry.

### Numeric columns

**Plan, built.** Integers often won't have a dictionary, so they need their own fast paths:

- **Plain:** values are already an array. Load them straight into vector registers and fuse the scan with the filter and aggregate.
- **Delta-packed:** unpack miniblocks and compute the running sum with SIMD.
- **Floats with split bytes** (`BYTE_STREAM_SPLIT`): put the bytes of each value together again with NEON's zips.

**Loose idea.**

- **Skip sorted delta blocks.** Each block stores its minimum delta. If that isn't negative, the block is sorted, and together with the bit widths it bounds the block's values. A range filter can then accept or reject the block without producing its values. The deltas still have to be summed, because the next block starts from the last value of this one (inference from the format, ignoring overflow).

### Strings

**Plan.** Kuba agreed to this on 2026-12-23. The short version is in [current_status.md](../current_status.md#strings), and what's built already in the [detailed plan](20261224-strings-and-floats-plan.md).

**16 bytes per string.** The length comes first. Strings of up to 12 bytes follow right after it, and longer ones have their first 4 bytes and an address there.

- **The first bytes help where the length doesn't:** for strings of the same length, such as country codes, and for `<`, sorting, `min` and `max`.
- **Short strings gain the most.** There's no address to follow, and no key to copy.
- **It costs almost nothing.** An address and a length take 16 bytes as well, with 4 of them unused.
- **Claude first suggested leaving the first bytes out,** because they hardly help with ClickBench's URLs. Kuba pointed out that this was overfitting, and that other engines have them for a reason.

**Hash tables also store the hash,** in 32 bits. It tells different strings apart whatever the data looks like. Without it, growing a table or merging would have to read all strings again.

**Functions run while the column is read.** `LIKE`, comparisons with constants, the length and the hash only need one column. So they can run on a dictionary's entries instead of its rows, and later loops only get numbers.

**Which rows an expensive function looks at** depends on how many are left, and on how expensive it is. (Kuba)

- **How many are left is known exactly** after the first filter has run on a batch. So each batch can either process all of its strings, or only those of the rows that are left.
- **Skipping needs no branch per row.** The surviving row numbers go into a small buffer, as for `GROUP BY`, and the function loops over those.
- **Where to switch** has to be measured on synthetic data, with different survival rates, lengths, and with and without dictionaries. It shouldn't come from one benchmark query.
- **With a large dictionary and few rows left,** once per entry can be more work than once per row. That has to be part of the decision.

**The order of filters** changes while a query runs, based on the time that each one takes and the rows that it removes. Filters that can fail keep their place.

**Built** on 2026-12-24, in `crates/runtime/src/order.rs`. The code doesn't depend on types, but it only matters for text so far, because all conditions on numbers count as a single filter.

- **The best filter to start with** takes the least time per row that it removes. That's only known for a filter that gets all rows, so threads sometimes try another one first, for up to 3% of the time.
- **All threads share what they measured,** and sort the filters again after every 8 batches. Only the last 200,000 rows count, so that the order can follow the data.

**Loose idea: merge the filters into one kernel.** (Kuba, 2026-12-24) Today, each filter that can move has a kernel of its own, and a new order only means calling them in another one. Instead, a single kernel could have all of them, count how many rows each one removes, and be compiled again if another order looks better. Compiling takes about 0.1 ms, and the code could be swapped between morsels.

What we expect, before trying it:

- **It could help with several cheap filters,** such as lookups in small tables that fit in the cache. They could share one loop without branches. Then all of them run for every row, so there's no order to choose either.
- **It could hurt with expensive ones.** Skipping the others after the first filter that fails needs a branch for each, and the CPU can't predict those. Separate kernels avoid that, and can prefetch for a whole batch.
- **There's little to save:** a call and a list of row numbers for each filter and batch of 2,048 rows.
- **Counting inside of a kernel has a blind spot:** later filters only see the rows that the earlier ones left. So now and then, another order has to be tried anyway.

The first experiment was small lookups in one loop, on 2026-12-25. It was [up to twice as fast](20261224-joins-plan.md#tried-but-not-built) as separate kernels if most rows pass, but not all of them, and up to twice as slow if few do. So it isn't built.

**Loose ideas.** For plain strings, which are most of the bytes in ClickBench:

- for a rare `LIKE '%x%'`, search the page buffer as one block (only 8% faster than per-value search in the prototype, so not a priority). A page without matches is skipped without walking its lengths. Otherwise walk them to map matches to rows, rejecting any match that isn't fully inside one value. Per-value search is better when matches are common or few rows are left to check, so we'd need both

**Facts.**

- DuckDB and DataFusion both use this layout. DuckDB calls it [`string_t`](https://github.com/duckdb/duckdb/blob/main/src/include/duckdb/common/types/string_type.hpp). DataFusion uses [Arrow's views](https://arrow.apache.org/docs/format/Columnar.html#variable-size-binary-view-layout), which have the number of a buffer and an offset in place of the address.
- In a random sample of 1M rows from our 10 ClickBench files:

| Column | Empty | Average length of the others | Up to 12 bytes, of the others | Different values | Different first 8 bytes |
|---|---|---|---|---|---|
| `URL` | 0% | 88 | 0% | 391,919 | 43 |
| `Referer` | 19% | 79 | 0% | 358,664 | 42 |
| `Title` | 17% | 115 | 2% | 248,013 | 41,414 |
| `SearchPhrase` | 87% | 58 | 2% | 93,474 | 37,666 |
| `MobilePhoneModel` | 93% | 4 | 99% | 73 | 63 |

- In TPC-H's `lineitem`, `l_shipmode` and `l_returnflag` always fit into 12 bytes, while `l_comment` has 26.5 on average.

The query for these numbers wasn't kept.

### Regular expressions

**Plan, built** for patterns that are constants in the query, which nearly all real queries have. They become a kernel for a column, like other functions of text. How that works, and how fast it is, is in the [plan for functions](20261224-functions-plan.md#regular-expressions).

**Loose ideas** for other patterns. The cache is from Kuba.

- **Dynamic patterns,** from a column or an expression, become separate kernels. Each one is generated when it's first seen, and kept in a cache with a maximum size. Decode kernels already work like this.
- **Looking them up happens before the loop,** once per batch, because generated code never compiles or allocates. If a pattern is missing, Rust compiles it between two calls.
- **If nearly every row has its own pattern,** compiling all of them would take too long, as a kernel takes about 15 to 100 µs. A simple matcher could handle new patterns, and only those that are seen several times would be compiled.

### Consequences of real files

Inferences from the files we [inspected](20261223-file-formats.md#what-real-parquet-files-look-like):

- Nullable columns need a fast path for when there are no nulls.
- With few large row groups, one row group per morsel may leave cores idle at the end of a scan. Splitting one means starting in the middle of a page, which run-length and delta data don't directly support.

## Scan predicates that change at runtime

**Loose idea.** Several operators learn something mid-query that lets the scan skip data. The scan could take one kind of runtime-updatable predicate, used by all of them:

- **top-N:** the current nth-best value
- **hash join:** min/max or a Bloom filter over the build keys
- **`LIMIT`:** "nothing more is needed" as the extreme case

They can apply at several levels: file, row group, page, dictionary, then row.

**Facts.** This is proven elsewhere. DataFusion uses one "dynamic filter" mechanism for both top-N and hash joins. DuckDB added join filter pushdown in 1.1. ([DataFusion blog](https://datafusion.apache.org/blog/2025/09/10/dynamic-filters/), [DuckDB 1.1 announcement](https://duckdb.org/2024/09/09/announcing-duckdb-110))

## Filter

**Plan.** A filter produces a mask. What happens next depends on how many rows survive:

- **Most survive:** keep the mask and compute on all lanes.
- **Few survive:** compact into dense buffers or row indexes and continue in a new loop. NEON has no compress instruction, so this needs table lookups or a scalar path.

Within a loop, a step whose rows all fail skips straight to the next step.

**Plan,** starting with [strings](#strings). With several predicates, first run the ones that drop the most rows per unit of cost. Estimates for raw files are often poor, so workers measure this and reorder between morsels. With a kernel per column, that mostly means calling them in a different order. Only predicates that can't raise errors are safe to reorder: swapping `x <> 0 AND 10 / x > 2` could make a working query fail.

**Facts.** The more work comes after the filter, the more often compacting pays off. In the prototype it won up to somewhere between 10% and 30% of rows passing with two aggregates, and between 50% and 90% with five. ([Numbers](20261223-prototype-results.md#loop-shape))

## Aggregation

**Loose ideas.** The right strategy depends on the key, and one hash table design won't cover everything:

- **No key:** accumulators stay in registers, with several per aggregate to break dependency chains.
- **Small integer range:** use `key - min` as an array index, with no hashing or key comparison. Parquet min/max statistics can give the range up front.
- **Dictionary-encoded key:** map codes to groups once per row group, as above.
- **Many groups:** each thread aggregates into a small, cache-sized table. When it fills up, its partial groups are split into partitions by hash bits. Threads then merge whole partitions, so they never contend for a group.
- **Many groups that rarely repeat:** the first table combines almost nothing, so detect this at runtime and partition rows directly.
- **Feeding the next operator:** push each finished partition onward while it's still in cache.
- **String keys:** store the hash and length inline, so most mismatches never touch the string.

**Plan, built.** Generated code handles inserting, updating *and* merging, as [idea.md](../idea.md) asks for. The engine has the two for many groups from the list above: pre-aggregation in a small table per thread, and switching to partitioning rows directly. How that works and what we learned is in the [grouping results](20261223-grouping-results.md). The other strategies stay loose ideas. A sum of integers that doesn't fit in 64 bits is an error. Only the final total decides, not the partial sums of threads or SIMD lanes.

**Overflowing sums and averages** work differently in other engines. The [note on semantics](20261223-sql-semantics.md) has the details.

**Facts from papers** (Kuba suggested looking at HyPer's approach to merging):

- HyPer has the same two phases. Each thread pre-aggregates into a small fixed-size table to catch heavy hitters, and flushes it to overflow partitions when it's full. Threads then aggregate one partition at a time, and push its result into the next operator right away. It doesn't rely on optimizer estimates. ([Leis et al. 2014](https://db.in.tum.de/~leis/papers/morsels.pdf), section 4.4)
- A 2025 paper argues for one shared table instead. A concurrent hash table gives each group a number, its "ticket", and lookups of known keys only read. The sums live in plain arrays indexed by ticket, either shared and updated atomically, or one per thread and added up at the end. This matched or beat pre-aggregation with partitioning in most of its tests, but atomic updates scaled badly with few or very hot groups. Its main tests assumed that the number of groups is known, and it names resizing and spilling as weaknesses. It concludes that no single method is best everywhere. ([Xue and Marcus 2025](https://www.vldb.org/pvldb/vol19/p523-marcus.pdf), sections 3.2, 4.1 and 6)

**Facts from the prototype.** Pre-aggregation was best with few or hot keys, and partitioning all rows with many. Switching between them at runtime stayed within about 35% of the best on every key distribution. A shared table with atomic sums inside, so not the paper's design, collapsed with a hot key: 802 ms against 34 ms. ([Numbers](20261223-prototype-results.md#grouping-strategies))

## Hash join

There's a [detailed plan](20261224-joins-plan.md) since 2026-12-24, which Kuba agreed to. Where the two disagree, that one counts.

**Plan.** Build and probe are separate pipelines. For tables too large for the L2 cache, the probe runs in stages over a batch: hash, prefetch, compare keys, then fetch the payload. Otherwise it stays fused with the rest of its pipeline.

If a row can have several matches, the probe goes in rounds. Each round follows every chain by one entry, so it never produces more than a batch. The steps after the join run in the same round. This worked in the [loop experiment](20261223-compiling-queries.md#lists-of-loops), which only checked correctness, not speed.

**Built** with the [base for joins](20261224-joins-plan.md#the-base): the code for the last table is only generated once all others are finished, when their exact sizes are known. That finished tables also filter the scans of others is part of the plan for joins.

**Facts.** When updating a hash table for grouping, prefetching only paid off from about 16 MB, the size of the L2 cache. In the engine, where all cores are busy, it hardly helped with tables of 4 MB per thread, and keeping them small [worked much better](20261223-grouping-results.md#what-didnt-help). Join probes weren't tested there, but in a later [experiment](20261224-joins-plan.md#the-strategy), which compares different tables. ([Numbers](20261223-prototype-results.md#prefetching-in-hash-tables))

## Sort and top-N

**Plan, built.** Rows are packed into large numbers, so that sorting only compares numbers. For all rows, a sample splits them into parts, which are sorted on their own. `ORDER BY x LIMIT n` keeps the best n rows per thread, and generated code skips rows that can't be among them anymore. How that works in detail is in the [sorting results](20261223-sorting-results.md).

**Plan,** for `ORDER BY` with `LIMIT`. Kuba agreed to both on 2026-12-23. DataFusion skips row groups and values as well, and was faster than us because of it:

- **Start with the best row groups, and skip the others. Built.** The shared nth-best value becomes a [runtime predicate](#scan-predicates-that-change-at-runtime) that tightens over time, and is compared with min/max statistics. For a file that's sorted already, a query now takes [0.6 instead of 4.6 ms](20261223-sorting-results.md#the-best-rows-and-limits). The order matters as well: if a file is in time order and a query wants the latest rows, every row group is better than those before it, so skipping alone wouldn't help.
- **Only decode the other columns where a row is good enough. Built,** as part of [strings](#strings), because filters need the same. Batches without such a row skip the other columns. In all others, strings, dictionary codes and plain numbers are only read where they're needed, if few rows are left. Delta-packed numbers are still decoded for every row. Before that, with 8 columns in the result, a query that reads all row groups took 14.8 ms, and 3.3 with only the key.

**Filters and `LIMIT` need the same change,** although they look different. (Kuba asked about this.) Comparing a key with the nth-best value is a filter whose constant changes between batches. Until 2026-12-24, all columns of a batch were decoded first, each in its own loop, and only then did generated code look for the rows that are left. Now it can be the other way around for both: decode the columns that decide, find the rows that are left, and then ask for the others. Dictionary codes, plain numbers and strings can [skip rows](20261224-strings-and-floats-plan.md#1-reading-strings) by now. Delta-packed numbers can't, because all differences have to be added up.

It's not the same as sorting only the key and a row number, and fetching all other columns for the final rows at the very end. Here, they are fetched within the same batch, and some of them are thrown away later.

Neither helps when ordering by an aggregate such as `COUNT(*)`, because its value isn't known until the scan is done.

## LIMIT

Kuba raised the question of how a `LIMIT` stops the nodes underneath it.

**Plan, built.** A `LIMIT` has a "done" flag, next to the general [cancel signal](20261223-execution-and-io.md#plan). Workers say how many rows they found once per batch, after filtering, and check the flag between batches, so the hot loop pays nothing. When it's set, no more morsels are handed out and pending IO is dropped. For rows of a table, it's set once the first rows are known, and for groups, once there are enough of any.

It also starts small. Without a filter, the footers say how many row groups are needed, and with one, reading starts with one row group per thread. ([Results](20261223-sorting-results.md#only-limit))

**Loose ideas.** For parts of SQL that we don't have yet, or haven't optimized:

- **Scope.** Only pipelines feeding that `LIMIT` stop. A hash join still has to finish its build side before probing.
- **Grouping without ordering.** For `GROUP BY k LIMIT n`, once all workers agree on n groups, rows of other groups can be dropped. The scan must still finish.
- **Laterals.** State is per outer row and has to be reset.
- **`EXISTS`** behaves like `LIMIT 1`.

**Facts.** Morsel-driven engines already cancel queries this way, by checking a marker whenever a morsel finishes ([Leis et al. 2014](https://db.in.tum.de/~leis/papers/morsels.pdf), section 3.2). Checking per batch is finer-grained. Unless we decompress in pieces, a whole page has to be decompressed before its first row can be read, and we saw pages of up to 549K rows.

## Subqueries and lateral joins

**Plan.** A lookup in an external database splits the pipeline, see [execution and IO](20261223-execution-and-io.md#plan).

**Loose ideas.** Decorrelate by default, but keep the lateral join as a physical operator. Kuba wants it for cases such as joining with an external database that is too large or slow to scan, where point lookups work better. For those, outer rows should be sent in batches.

**Facts.** Neumann and Kemper describe a generic approach to unnesting arbitrary correlated queries. ([Unnesting Arbitrary Queries, BTW 2015](https://dl.gi.de/items/137d6917-d8fe-43aa-940b-e27da7c01625)) What it says, and what we could do with it, is in the [plan for subqueries](20261225-subqueries-plan.md), which Kuba agreed to.

## Open questions

- How do we split a large single-page row group between threads?
- At what table size does prefetching pay off with all cores busy, and for join probes?
- Does the ticket design beat adaptive pre-aggregation, for example when groups don't fit in a small table but still repeat a lot?
