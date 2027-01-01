# Extensions, and sources such as PostgreSQL

How others let people add sources, functions and formats, and what that means for an engine that generates code. What a remote source has to be able to say is in the [notes on planning](20261228-planning.md#sources-that-arent-files). Kuba decided on 2026-12-30 that extensions are [compiled in](../clarifications.md#extensions).

## What others do

| | How | Versions | Can it take part in generated code? |
|---|---|---|---|
| DuckDB | Shared libraries, signed and built centrally | C++: exactly one version. A C interface with a stable part is newer | There's none |
| DataFusion | Traits, compiled in. For shared libraries, `datafusion-ffi` | The same major version on both sides | There's none for whole pipelines |
| PostgreSQL | Shared libraries in C | One major version | Yes: functions also come as LLVM bitcode, which its JIT can inline |
| Umbra | Operators in C++, compiled by the engine | - | Yes, inlined as LLVM code |
| ClickHouse | Everything is built in. Own functions as WebAssembly, or as other programs | - | No |
| Caddy, a web server | Compiled in, with a tool that makes custom builds | Whatever compiles | - |
| AnyBlox | Decoders in WebAssembly, which come with the data | Any | No, whole batches |

- **DuckDB:** "an extension binary compiled for version 0.10.3 does not work for version 1.0.0". The template for Rust needs the exact version, too. Community extensions are open source, and are built and signed in one place. ([Versions](https://duckdb.org/docs/2.0/extensions/versioning_of_extensions.html), [overview](https://duckdb.org/docs/2.0/extensions/overview.html), [template](https://github.com/duckdb/extension-template-rs), read by an agent)
- **DataFusion:** Rust has no stable binary interface, so the crate uses `stabby`. Nothing checks at runtime whether both sides fit together, and if they don't, anything can happen. ([README](https://github.com/apache/datafusion/blob/main/datafusion/ffi/README.md), read by an agent)
- **PostgreSQL:** `pgxs` installs the bitcode next to the library. Without it, a function still works, but isn't inlined. ([Documentation](https://www.postgresql.org/docs/18/jit-extensibility.html), from a search) Of over 400 extensions, 16.8% don't work together with at least one other. ([Kim et al. 2025](https://www.vldb.org/pvldb/vol18/p1962-kim.pdf), abstract)
- **Umbra:** an operator has the functions `accept`, `process` and `emit`, which are inlined into the query. Then there are no calls left, but LLVM needs 180 ms for such a query instead of 37. A mistake in there can crash the whole system. ([Sichert and Neumann 2022](https://www.vldb.org/pvldb/vol15/p1119-sichert.pdf), parts)
- **Caddy:** a plugin registers itself when it's imported, and `xcaddy build --with <module>` writes a small `main` that imports all of them. Their website makes such builds as well. ([Extending Caddy](https://caddyserver.com/docs/extending-caddy), [building](https://caddyserver.com/docs/build), read by an agent)

## What a boundary costs

- **Another process:** in AnyBlox's test with run lengths, decoding ran at 6.5 GB/s, but passing on the data only at 1.5, which was 80% of the time.
- **WebAssembly:** 10% less throughput for Parquet's run lengths, and 43% for texts with FSST, because addresses have 32 bits and it reads 8 bytes at a time. Native code with the same 128-bit vectors was 40% faster. A decoder compiles in about 2 ms. Vectors only have 128 bits, which is a loss on x86, but the same as NEON on our machines.
- **A call within the process** costs a few nanoseconds. For a batch of 2,048 rows, that's nothing, and for each row, it's too much. (Our estimate)

Source: [Gienieczko et al. 2025](https://www.vldb.org/pvldb/vol18/p4017-gienieczko.pdf), parts of sections 3 to 5

## What follows for us

- **A kernel is just a function that takes an address.** So whoever can use our `backend` can make kernels, no matter how it's linked. Only inlining into a pipeline needs more: the extension has to write its instructions into our builder while the pipeline is generated. That's what Umbra does with LLVM code, but ours takes microseconds.
- **PostgreSQL and file formats need different things.** A database can filter, sort and look up keys by itself, and its server and the network probably limit the speed. A format such as Vortex or Lance needs kernels. An interface should be tried with one of each.
- **DuckDB reads PostgreSQL** with `COPY ... (FORMAT binary)`, over several connections with 1,000 pages each. In [our measurements](20261230-postgresql.md), a normal query with binary results was cheaper for the server. ([Overview](https://duckdb.org/docs/2.0/core_extensions/postgres/overview.html), from a search) If an index could find the rows, that's a mistake: somebody measured 10 s instead of 0.25. ([Issue](https://github.com/duckdb/duckdb-postgres/issues/369), from a search)
- **Vortex is a stable format with encodings that suit generated code,** such as numbers that are packed for vectors. Files from version 0.36 of its library on can always be read by newer ones, as long as they only use frozen encodings, which is the default. Older readers can't read all newer files. ([Our notes](20261230-vortex.md))
- **In DuckDB, Vortex is 18% faster than Parquet v2 and 35% faster than v1,** with TPC-H at scale factor 100 on an M1. It's one of DuckDB's core extensions. ([DuckDB 2026](https://duckdb.org/2026/01/23/duckdb-vortex-extension)) For single columns, the difference was [much larger](20261230-vortex.md#how-fast-others-read-them) in our measurements.

## What our own interface has shown

How it works is on its [page](../architecture/extensions.md). Measured from 2026-12-30 to 2027-01-01, as CPU time on one core of a Graviton5, over all queries of ClickBench, TPC-H, TPC-DS and the Join Order Benchmark:

- **It costs nothing that we can measure.** After the larger steps, each of the four benchmarks took between 1.2% less and 0.5% more time, except for ClickBench once, with 2.2% more. That was the time of the operating system in a single query, which also varies between two runs of the same program.
- **Passing on codes instead of finished results was the largest risk,** and made no difference: between -2.3% and -0.5% for queries with functions of texts. Parquet's reader ran functions such as `LIKE` on its dictionaries itself before, and now the engine does that for all formats.
- **Asking for the statistics of each piece and column with a call of its own** is fine. Asking for many at once was at most a sixth faster, and planning a scan over 10,000 row groups with three conditions takes 0.2 ms longer than without the interface.
- **A whole format takes 200 lines,** of which a third opens files and checks what's in them. It doesn't have to know about statistics, filters or dictionaries.
- **PostgreSQL and Vortex needed 13 things that weren't in the first design,** such as parts that bring their data along, and something that all tables of a statement share. So trying it with one of each kind was worth it.
- **Leaving out a format is leaving out a line in `main`,** and then the engine says that it has no format for such a file.
