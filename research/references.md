# References

Papers, articles and documentation that we read and that influenced our thinking, with what we took from each. "Abstract" or "parts" says how much of it was read, so it's clear what's worth another look.

## Papers

### Generating code for queries

- [Bringing Compiling Databases to RISC Architectures](https://www.vldb.org/pvldb/vol16/p1222-gruber.pdf) (Gruber et al., 2023, [local copy](papers/bringing-compiling-databases-to-risc-architectures.pdf)). Umbra's ARM backend, FireARM. Emitting ARM64 directly works and compiles in milliseconds, but a generic IR hides useful instructions. That's why our IR consists of ARM64 instructions.
- [Tidy Tuples and Flying Start](https://doi.org/10.1007/s00778-020-00643-4) (Kersten et al., 2021, parts, [local copy](papers/tidy-tuples-and-flying-start.pdf)). Umbra's direct x86 backend. Its main gain is compile time, and register allocation matters most. A simple allocator is nearly as good as linear scan, so we built a simple one.
- [How to Architect a Query Compiler, Revisited](https://doi.org/10.1145/3183713.3196893) (Tahboub et al., 2018, parts, [local copy](papers/how-to-architect-a-query-compiler-revisited.pdf)). LB2, a query compiler written like an interpreter. We kept its symbolic values, but describe pipelines as lists of loops instead of using callbacks.
- [TPDE: A Fast Adaptable Compiler Back-End Framework](https://arxiv.org/abs/2505.22610) (Schwarz et al., 2025). A framework for fast single-pass back-ends, also used for Umbra. Like our allocator, it keeps values that live throughout a loop in fixed registers, and decides the rest locally. It confirms our approach, but has no support for vectors so far. It derives most instruction sequences from C code, which made porting to ARM64 much cheaper for them. Kuba suggested it.

### Executing queries

- [Morsel-Driven Parallelism](https://db.in.tum.de/~leis/papers/morsels.pdf) (Leis et al., 2014, parts). Threads take small pieces of work from a queue. We use this for scheduling and cancelling. Its two-phase `GROUP BY` is one of the strategies in the prototype. Kuba suggested reading HyPer's papers on merging aggregates.
- [Everything You Always Wanted to Know About Compiled and Vectorized Queries But Were Afraid to Ask](https://www.vldb.org/pvldb/vol11/p2209-kersten.pdf) (Kersten et al., 2018, parts). Compiled code is better at computation, and vectorized code at hiding cache misses. One reason why we work in batches and can split a pipeline into several loops.
- [Relaxed Operator Fusion for In-Memory Databases](https://www.vldb.org/pvldb/vol11/p1-menon.pdf) (Menon et al., 2017, parts). Splits compiled pipelines into stages with small buffers in between, for prefetching and SIMD. The other reason for splitting pipelines.
- [Global Hash Tables Strike Back!](https://www.vldb.org/pvldb/vol19/p523-marcus.pdf) (Xue and Marcus, 2025, most of it). A single shared table with "tickets" can match partitioning in `GROUP BY`. It's a loose idea for us, and the paper's conclusion that no method is always best fits what the prototype showed.
- [Micro Adaptivity in Vectorwise](https://ir.cwi.nl/pub/21351) (Răducanu et al., 2013, abstract). Keeps several versions of a function and learns which one is fastest. Behind our loose idea of racing compiled variants.
- [Exploiting Cloud Object Storage for High-Performance Analytics](https://vldb.org/pvldb/vol16/p2769-durner.pdf) (Durner, Leis and Neumann, 2023, sections 2 to 4). How Umbra reads from S3. Many requests at once, whose number follows from their size, a second one if the first takes long, and no encryption within AWS. We found it after building ours, and its measurements and its formula for the number of requests [confirm our own](20261223-files-on-s3.md#too-many-requests-are-as-bad-as-too-few).

### Joins

All of these were read on 2026-12-24 for the [plan for joins](20261224-joins-plan.md).

- [Debunking the Myth of Join Ordering](https://arxiv.org/abs/2502.15181) (Zhao et al., 2025, introduction and evaluation). If all tables are first filtered by each other with Bloom filters, the join order hardly matters anymore, as long as there are no cycles. We want the same guarantee, but get it by building tables from the outside in and looking up everything before copying rows.
- [Robust Predicate Transfer with Dynamic Execution](https://www.vldb.org/pvldb/vol19/p1278-qiao.pdf) (Qiao, Boncz and Zhang, 2026, parts). The follow-up, about what these filters cost: many queries got slower, until filters that don't help were given up while the query runs. Why ours will switch themselves off.
- [Robust Join Processing with Diamond Hardened Joins](https://db.in.tum.de/~birler/papers/diamond.pdf) (Birler, Kemper and Neumann, 2024, parts). Splits a join into looking up the first match and copying the others, and does all lookups first. A central part of our plan. They still search for the order with a classical optimizer, but keep the search small on purpose: if estimates are bad, more plans to choose from make it worse. It also has an operator for cycles, which we haven't looked at.
- [Simple, Efficient, and Robust Hash Tables for Join Processing](https://db.in.tum.de/~birler/papers/hashtable.pdf) (Birler et al., 2024, nearly all of it). Umbra's table: rows in the order of their hash, with a tiny Bloom filter in each slot. We tried a version of it by hand. Ours was faster if most keys match, or with a separate filter. Its hash combines two CRCs of the same kind, which only differ by a constant when we tried it.
- [To Partition, or Not to Partition](https://db.in.tum.de/~bandle/papers/bandle-partitionVsNonPartition.pdf) (Bandle, Giceva and Neumann, 2021, parts). Splitting both sides of a join into partitions only pays off in rare cases. Our own measurement agrees, so we don't plan it.
- [How Good Are Query Optimizers, Really?](https://www.vldb.org/pvldb/vol9/p204-leis.pdf) (Leis et al., 2015, parts). Where the Join Order Benchmark comes from, which we [used](20261224-joins-plan.md#tried-on-real-data) to test our plan. Estimates are often far off, and matter more than the formula for costs. Counting rows is enough for that.
- [Index-Based Join Sampling](https://www.cidrdb.org/cidr2017/papers/p9-leis-cidr17.pdf) (Leis et al., 2017, abstract and introduction). Looks up a sample of one table in an index of the other one, which gives good estimates for little work. We plan the same with tables that are finished already.

### Sorting

- [In-place Parallel Super Scalar Samplesort (IPS4o)](https://arxiv.org/abs/1705.02257) (Axtmann et al., 2017, sections 3 and 4). A sample gives the splitters, a tree of them finds the part of a row without branches, and values that occur often get a part of their own. Our sort splits rows in this way, but not in place, and only needs the tree for very uneven keys. Within a part, we go by digits instead of splitting it further.

### Optimizing queries

- [Unnesting Arbitrary Queries](https://dl.gi.de/items/137d6917-d8fe-43aa-940b-e27da7c01625) (Neumann and Kemper, 2015, abstract). A general way to decorrelate subqueries. To be read properly before we work on subqueries.
- [egg: Fast and Extensible Equality Saturation](https://arxiv.org/abs/2004.03082) (Willsey et al., 2021, abstract). The e-graph library that `idea.md` mentions.
- [Better Together: Unifying Datalog and Equality Saturation](https://arxiv.org/abs/2304.04332) (Zhang et al., 2023, abstract). egglog, the other one.

## Articles and talks

- [Write a SQL Optimizer using Egg](https://rustmagazine.org/issue-2/write-a-sql-optimizer-using-egg) (RisingLight, parts). An e-graph optimizer for SQL takes little code, but queries with many joins easily explode, and optimizing took about 100 ms. Supports starting with rules.
- [Building an SQL Optimizer with Egg](https://pldi23.sigplan.org/details/egraphs-2023-papers/13/Building-an-SQL-Optimizer-with-Egg) (RisingLight, 2023, abstract of a talk). The same optimizer later, at "tens of milliseconds" for TPC-H queries.
- [Dynamic Filters](https://datafusion.apache.org/blog/2025/09/10/dynamic-filters/) (DataFusion, 2025, parts). One mechanism lets both top-N and hash joins skip data in the scan. Behind our loose idea of predicates that change at runtime.
- [Redesigning DuckDB's Sort, Again](https://duckdb.org/2025/09/24/sorting-again) (DuckDB, 2025, excerpts). Each thread sorts large runs, with algorithms that notice data that's sorted already, and then all of them are merged in parallel. Keys become bytes that can be compared as a whole, and are decoded again if the result needs them. We do the same with bits, but split rows by their keys before sorting instead of merging afterwards. It also shows that sorted input is worth its own benchmark.
- [Announcing DuckDB 1.1.0](https://duckdb.org/2024/09/09/announcing-duckdb-110) (2024, parts). DuckDB's version of the same for joins.

## Documentation and specifications

- [Parquet encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md), [format overview](https://github.com/apache/parquet-format/blob/master/README.md), [logical types](https://github.com/apache/parquet-format/blob/master/LogicalTypes.md) (dates and decimals) and [metadata definition](https://github.com/apache/parquet-format/blob/master/src/main/thrift/parquet.thrift). What our Parquet reader and decode kernels implement.
- The source of [parquet-java](https://github.com/apache/parquet-java), [Arrow](https://github.com/apache/arrow) and [arrow-rs](https://github.com/apache/arrow-rs) (excerpts). What other writers put into Parquet files that DuckDB and PyArrow never do. Three bugs in our reader came from that.
- [Snappy format description](https://github.com/google/snappy/blob/main/format_description.txt). What our decompressor implements. Matches may reach further back than current compressors make them.
- [Parsing Gigabytes of JSON per Second](https://arxiv.org/abs/1902.08318) (Langdale and Lemire, 2019, not read for this project). simdjson finds out which bytes are in strings with a multiplication without carries. The agent that built our JSON kernels knew this idea, and uses it to skip nested values.
- [Google's Snappy](https://github.com/google/snappy/blob/main/snappy.cc) (version 1.3.1, the decompression loop). How it finds the next element with one load, looks up a tag's meaning in a table, and copies 32 bytes before checking for more. We measured where it waits, and [built ours](20261223-snappy-experiments.md#1-a-faster-loop) around that.
- [RE2](https://github.com/google/re2) (README, and excerpts of `bitstate.cc` and `re2.cc`). How to try one way after the other in a pattern without ever taking exponential time: a bitmap of what was already tried. We do the same for [regular expressions](20261224-functions-plan.md#regular-expressions) that need it, and compare ours with RE2.
- [Rust's `regex`](https://docs.rs/regex/latest/regex/) (its syntax). Which characters `\w`, `\d`, `\s` and `\b` stand for if they are about Unicode. Ours are [the same](20261223-sql-semantics.md#letters-in-regular-expressions), and the lists of characters come from its crate `regex-syntax`.
- [Procedure call standard for ARM64](https://github.com/ARM-software/abi-aa/blob/main/aapcs64/aapcs64.rst) (parts). Which registers generated code has to restore, and that only the low halves of `v8`-`v15` survive a call.
- [Writing ARM64 code for Apple platforms](https://developer.apple.com/documentation/xcode/writing-arm64-code-for-apple-platforms) (parts). `x18` is reserved.
- [Porting just-in-time compilers to Apple silicon](https://developer.apple.com/documentation/apple-silicon/porting-just-in-time-compilers-to-apple-silicon) (parts). How to get executable memory, and that making it writable only affects the current thread.
- [ClickBench](https://github.com/ClickHouse/ClickBench/blob/main/README.md) and its [queries](https://github.com/ClickHouse/ClickBench/blob/main/duckdb-parquet/queries.sql). What the benchmark covers, and that it has no joins, which is why we'll add TPC-H queries. Its setup scripts for DuckDB and DataFusion showed us that dates have to be converted first.
- [DataFusion's query optimizer guide](https://datafusion.apache.org/library-user-guide/query-optimizer.html) (parts). How a rule-based optimizer is organized, and that rules must not compete with each other.
- [Arrow's columnar format](https://arrow.apache.org/docs/format/Columnar.html#variable-size-binary-view-layout) and DuckDB's [`string_t`](https://github.com/duckdb/duckdb/blob/main/src/include/duckdb/common/types/string_type.hpp) (the parts on strings). Both store short strings in place, and the first 4 bytes of longer ones. We'll do the same.
- [mimalloc's options](https://github.com/microsoft/mimalloc/blob/v3.7.3/src/util/options.c) (version 3.7.3, parts). What it can be told about keeping memory and large pages. None of it made our first queries faster.
- DuckDB's Bloom filters for joins: [the change that added them](https://github.com/duckdb/duckdb/pull/19502) and [an issue](https://github.com/duckdb/duckdb/issues/30013) about a join that got 40% slower because of one. They are only tested for the first batches, and only built if the smaller table is filtered.
- DuckDB's [array for joins](https://github.com/duckdb/duckdb/blob/v2.0.1/src/execution/operator/join/perfect_hash_join_executor.cpp) (version 2.0.1, only its limits), and DataFusion's settings for the same. Both use one if the keys are close together. Ours will be a bitmap that counts, which was faster and [much smaller](20261224-joins-plan.md#the-strategy).
- [DuckDB on jemalloc](https://duckdb.org/docs/current/internals/jemalloc) (only excerpts). DuckDB's Linux builds use it by default. Part of why we [compared allocators](20261223-graviton-results.md#compared-with-other-ways).
- [Performance design patterns for Amazon S3](https://docs.aws.amazon.com/AmazonS3/latest/userguide/optimizing-performance-design-patterns.html). AWS's advice: many connections that are used again, spread over many addresses, and repeating slow requests. It promises 11,000 reads per second for each prefix, but we [got more](20261223-files-on-s3.md#what-we-learned-about-s3).
- [EC2 general purpose instances](https://docs.aws.amazon.com/ec2/latest/instancetypes/gp.html) (only the network of our benchmark machine). 4.25 Gbit/s, and up to 17 for a while.
- [`reqsign`](https://docs.rs/reqsign-aws-v4/4.0.0) (version 4.0.0, parts of the source). Finds AWS credentials and signs requests, with an HTTP client that we provide. Doesn't know `aws login` yet.
- [`aws-config`](https://docs.rs/aws-config/1.15.0) (version 1.15.0, parts of the source). The AWS SDK's way to find credentials. Has more than twice as many dependencies as `reqsign`, so we didn't use it.
