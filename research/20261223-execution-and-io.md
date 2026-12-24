# Execution and IO

How work is scheduled and data gets to generated code. It comes from conversations between Kuba and Claude on 2026-12-23. The [first slice](20261223-first-slice-results.md) has built the parts of the plan that it needs: separate threads, the memory budget, cancelling, and the fake slow source. The operators are covered in the [operators note](20261223-operators-architecture.md), and code generation in [compiling queries](20261223-compiling-queries.md).

**How to read this:** the *Plan* section is what we agreed to build. The *Loose ideas* section is things we might try, with no commitment.

## Why this matters

Kuba's experience with DuckDB, from [idea.md](../idea.md): querying remote files was much slower than first downloading them all with a Go program and then running DuckDB on the local copies. With a fast engine, IO on something like S3 tends to become the bottleneck, so it has to overlap well with processing.

**We could reproduce it** for many small files. With 10,000 of them, downloading first is 4 to 5x faster than DuckDB 2.0.1 with its default settings, because DuckDB only does 32 requests at once. Our engine is [faster than both](20261223-files-on-s3.md#against-duckdb-datafusion-and-downloading-first).

## Plan

**Generated code is synchronous and never waits.** Rust handles everything around it.

```
IO tasks:     plan byte ranges → fetch → ready queue
CPU workers:                              → decompress → kernels → sink
```

- **Separate threads.** Tokio does the IO, and our own threads do the CPU work. So the number of requests in flight doesn't depend on the number of cores.
- **A memory budget controls prefetching.** A fetch reserves its bytes first, and they are released when its morsel is done. With a `LIMIT`, the budget starts small and ramps up, so that it doesn't fetch far ahead. Other queries start with all of it if the files are remote, so that the [network is busy](20261223-files-on-s3.md#what-made-it-faster) right away. For local ones, that made queries up to 10% slower, so they start with two row groups per thread, or 32 MB.
- **Pipelines run in dependency order.** A join's probe side only gets a small part of the budget until its build side is done, so that it can't starve the build.
- **Cancelling is one signal.** `LIMIT`, errors and Ctrl-C all stop handing out morsels and drop pending fetches.
- **Anything that waits splits the pipeline.** A lateral join against Postgres ends one pipeline by writing a batch of keys. IO tasks run the lookups, and the results become morsels for the next pipeline. Slow output works the same way.
- **Decompression hands over pieces of a page,** not necessarily whole pages. At first the piece can simply be the whole page. This leaves room for the ideas below.
- **Testing:** a fake slow source delays and reorders responses, which tests the orchestration without needing S3.

## Mapping files or reading them

This is about local files that are in the page cache already.

**In isolation, reading is faster.** We went through a 344 MB file in 1 MB pieces, and touched every cache line. Best of 7 runs:

| | 1 thread | 4 threads | 10 threads |
|---|---|---|---|
| Mapped (`mmap`) | 5.4 GB/s | 18.7 GB/s | 28.5 GB/s |
| Read into new buffers | 17.5 GB/s | 32.6 GB/s | 41.0 GB/s |
| Read into reused buffers | 19.8 GB/s | 44.6 GB/s | 49.4 GB/s |

**Inside a query, mapping is faster.** The filter query of the first slice, best (median) in ms:

| | Plain | Delta-packed |
|---|---|---|
| IO tasks read into buffers | 16.1 (17.1) | 8.6 (9.7) |
| Workers read into their own buffers | 16.0 (17.3) | 8.0 (9.2) |
| Workers use the mapped file | 13.1 (14.7) | 6.7 (7.7) |

Neither fewer readers nor a smaller memory budget made reading faster. Our explanation, which we haven't verified: copying uses memory bandwidth that the query needs as well, while a page fault mostly costs CPU time.

**So the engine uses both.** An IO task asks the operating system whether a range is in the page cache (`mincore`), and only then hands the mapped bytes to a worker. Everything else is read into a buffer by an IO thread, so that workers don't wait for the disk in a page fault. `mincore` takes about 0.6 µs per page, so it only looks at one page in every 256 KB. A wrong answer only means a slow page fault.

The catch is that the process crashes if another one shortens the file while it's being read.

**The same is true on a Graviton5,** although its memory pages only have 4 KB instead of the M4's 16, so there are more of them to set up. Median in ms with 4 cores, when a query is repeated (2026-12-24):

| | Mapped | Read into buffers that are used again |
|---|---|---|
| JSON with 1 GB, `count(*)` | 18.3 | 33.5 |
| JSON, the 6th field | 34.3 | 47.5 |
| CSV with 0.8 GB, `count(*)` | 24.4 | 35.7 |
| Integers, plain | 18.1 | 19.9 |
| Integers, delta-packed | 7.1 | 8.5 |

### How a file got into the page cache

**It can make a query on Linux 2.5 times slower,** also in other engines, but less. `count(*)` on the JSON file with 1 GB, after it was dropped from the page cache and then read by:

| | Repeated queries afterwards |
|---|---|
| `cat` | 16 ms |
| Written as a new file by `cp` | 20 ms |
| DuckDB | 23 ms |
| Our engine | 27 to 30 ms |
| Whatever happened on that day before | 41 ms |

- **Our explanation,** which we haven't verified: Linux keeps a file in larger parts if it's read from start to end, and these are faster to map. We read pieces of 1 MB with several threads at once.
- **Opening the file again for each piece,** so that Linux sees each one as a separate reader, made no difference.
- **The [benchmark](../crates/cli/benches/engines.rs) reads files again** from start to end before it measures, since 2026-12-24. Before that, results for large files could be too slow for all engines, and for ours the most.

**On Linux, this only works for files that the user can write to.** For others, `mincore` always says that everything is in memory. We tried it with a file that belonged to root and was in no cache. Such files are always mapped, so workers may have to wait for the disk.

The scripts weren't kept. Source of the design: `crates/runtime/src/storage.rs`

## When memory runs out: other engines

For [spilling to disk](../current_status.md#8-spilling-to-disk), which comes last. We gave DuckDB 2.0.1 and DataFusion 56.0.0 300 MB of memory for queries over 20M rows with two columns:

| | DuckDB | DataFusion |
|---|---|---|
| Group by 20M distinct keys | Works, 538 MB on disk | Works, about 235 MB on disk |
| Sort by two columns | Works, 103 MB on disk | Only with `--mem-pool-type fair`, which isn't the default |
| Hash join with itself | Works, 643 MB on disk | Fails. Works as a sort-merge join, which has to be turned on |

- **DuckDB has a limit by default,** of 80% of the machine's memory. So it spills without any settings.
- **DataFusion's command line tool has no limit by default,** so it doesn't spill unless it's given one.

The script for this wasn't kept.

## Loose ideas: decompression as part of the scan

All of these have been tried for Snappy. Only the last one is in the engine now.

The usual way is to decompress a whole page and then decode it. It's the largest part of the time on plain Parquet.

- **Work in small pieces.** Decompress part of a page and process it while it's still in cache. This [didn't make queries faster](20261223-snappy-experiments.md#3-decompressing-in-cache-sized-pieces), but would need less memory.
- **Interleave several pages on one core.** This one is tried, and we don't need it anymore. It made our first decompressor faster than Google's, but the [current one](20261223-snappy-experiments.md#1-a-faster-loop) is about as fast with a single page.
- **Read raw blocks in place.** Incompressible columns are stored as long uncompressed blocks, which kernels could read directly. Copying them is cheap per byte, but in delta-packed files nearly everything is stored that way, and it took [13 of 33 ms](20261223-first-slice-results.md#where-the-time-goes) of CPU time in a simple query. This one [worked](20261223-snappy-experiments.md#2-using-uncompressed-stretches-in-place).

The numbers behind this are in [file formats](20261223-file-formats.md#what-snappy-pages-look-like).

## Open questions

- Does the same approach work for zstd?
