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

## Loose ideas: decompression as part of the scan

The usual way is to decompress a whole page and then decode it. Snappy takes about 75% of the prototype's time on plain Parquet, so this is the biggest known opportunity. If it were free, the simple filter would drop from 16 to about 4 ms, and the `URL` search from 47 to about 11 ms. ([Prototype results](20261223-prototype-results.md#where-the-time-goes))

- **Work in small pieces.** Decompress part of a page and process it while it's still in cache. In the files we looked at, matches never reach back more than 64 KB. That isn't guaranteed by the format, so longer ones need a fallback.
- **Make short copies fast.** The expensive columns consist mostly of short matches, so a NEON decompressor tuned for those might gain a lot.
- **Read raw blocks in place.** Incompressible columns are stored as long uncompressed blocks, which kernels could read directly. They are already cheap to copy, so the gain is small.

The numbers behind this are in [file formats](20261223-file-formats.md#what-snappy-pages-look-like).

## Open questions

- Is it better to map local files or to read them into reused buffers? Page faults on mapped files block CPU workers.
- How much does a tuned Snappy decompressor gain?
- What does DuckDB do today when reading many remote files, and where does its time go?
