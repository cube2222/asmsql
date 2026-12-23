# Execution and IO

How work is scheduled and data gets to generated code. It comes from conversations between Kuba and Claude on 2026-12-23. The [first slice](20261223-first-slice-results.md) has built the parts of the plan that it needs: separate threads, the memory budget, cancelling, and the fake slow source. The operators are covered in the [operators note](20261223-operators-architecture.md), and code generation in [compiling queries](20261223-compiling-queries.md).

**How to read this:** the *Plan* section is what we agreed to build. The *Loose ideas* section is things we might try, with no commitment.

## Why this matters

Kuba's experience with DuckDB, from [idea.md](../idea.md): querying remote files was much slower than first downloading them all with a Go program and then running DuckDB on the local copies. With a fast engine, IO on something like S3 tends to become the bottleneck, so it has to overlap well with processing.

We haven't reproduced this, or looked into its cause.

## Plan

**Generated code is synchronous and never waits.** Rust handles everything around it.

```
IO tasks:     plan byte ranges → fetch → ready queue
CPU workers:                              → decompress → kernels → sink
```

- **Separate threads.** Tokio does the IO, and our own threads do the CPU work. So the number of requests in flight doesn't depend on the number of cores.
- **A memory budget controls prefetching.** A fetch reserves its bytes first, and they are released when its morsel is done. The budget starts small and ramps up, so that `LIMIT 10` doesn't fetch far ahead.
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

The scripts weren't kept. Source of the design: `crates/runtime/src/storage.rs`

## Loose ideas: decompression as part of the scan

Two of these, small pieces and raw blocks in place, are now [planned as experiments](../current_status.md#plan-snappy-experiments). Whether they end up in the engine depends on the results.

The usual way is to decompress a whole page and then decode it. Decompression is still the largest part of the prototype's time on plain Parquet, even with the faster Snappy below.

- **Work in small pieces.** Decompress part of a page and process it while it's still in cache. In the files we looked at, matches never reach back more than 64 KB. That isn't guaranteed by the format, so longer ones need a fallback.
- **Interleave several pages on one core.** This one is tried and works: our own decompressor handles three pages at once, and took `URL LIKE` from 47 to 27 ms. It needs morsels with several pages of the same column. ([Results](20261223-prototype-results.md#snappy))
- **Read raw blocks in place.** Incompressible columns are stored as long uncompressed blocks, which kernels could read directly. Copying them is cheap per byte, but in delta-packed files nearly everything is stored that way, and it took [13 of 33 ms](20261223-first-slice-results.md#where-the-time-goes) of CPU time in a simple query.

The numbers behind this are in [file formats](20261223-file-formats.md#what-snappy-pages-look-like).

## Open questions

- Why does interleaving pages gain less with all cores busy?
- Does the same approach work for zstd?
- What does DuckDB do today when reading many remote files, and where does its time go?
