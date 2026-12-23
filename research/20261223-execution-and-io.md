# Execution and IO

How work is scheduled and data gets to generated code. It comes from conversations between Kuba and Claude on 2026-12-23, and nothing here is built yet. The operators are covered in the [operators note](20261223-operators-architecture.md), and code generation in [compiling queries](20261223-compiling-queries.md).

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

**Reading into reused buffers is faster than mapping the file.** We went through a 345 MB Parquet file that was already in the page cache, in 1 MB pieces, and touched every cache line. Best of 7 runs, on the M4:

| | 1 thread | 4 threads | 10 threads |
|---|---|---|---|
| Mapped (`mmap`) | 5.4 GB/s | 18.7 GB/s | 28.5 GB/s |
| Read into new buffers | 17.5 GB/s | 32.6 GB/s | 41.0 GB/s |
| Read into reused buffers | 19.8 GB/s | 44.6 GB/s | 49.4 GB/s |

Page faults are the likely reason: mapping causes one for every 16 KB, which costs more than copying the data. The script wasn't kept.

## Loose ideas: decompression as part of the scan

The usual way is to decompress a whole page and then decode it. Decompression is still the largest part of the prototype's time on plain Parquet, even with the faster Snappy below.

- **Work in small pieces.** Decompress part of a page and process it while it's still in cache. In the files we looked at, matches never reach back more than 64 KB. That isn't guaranteed by the format, so longer ones need a fallback.
- **Interleave several pages on one core.** This one is tried and works: our own decompressor handles three pages at once, and took `URL LIKE` from 47 to 27 ms. It needs morsels with several pages of the same column. ([Results](20261223-prototype-results.md#snappy))
- **Read raw blocks in place.** Incompressible columns are stored as long uncompressed blocks, which kernels could read directly. They are already cheap to copy, so the gain is small.

The numbers behind this are in [file formats](20261223-file-formats.md#what-snappy-pages-look-like).

## Open questions

- Why does interleaving pages gain less with all cores busy?
- Does the same approach work for zstd?
- What does DuckDB do today when reading many remote files, and where does its time go?
