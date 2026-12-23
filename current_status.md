# Current status

Last updated: 2026-12-23. Keep this file current: update it when the state of the project changes, and remove what no longer applies.

## Where we are

**There is no engine yet.** So far we have an idea, some decisions, research notes, and a hand-written prototype that shows how fast generated code could be. No SQL parsing, planning, IR or code generation exists.

The prototype ([poc/](poc/README.md)) has a few queries written by hand in Rust and NEON: an integer filter with aggregates, integer `GROUP BY` with several strategies, and two ClickBench string queries. They run from memory and from Parquet, and are tested against DuckDB. It was 1.4 to 4.9x faster than the better of DuckDB 2.0.1 and DataFusion 56 on every query, but without overflow checks, nulls or spilling.

It's a throwaway for learning, not the start of the engine. Its Parquet container parsing, decoding kernels, benchmark setup and equivalence tests may still be worth reusing.

## Where to find things

| What | Where |
|---|---|
| Vision | [idea.md](idea.md) |
| Decisions, which win over the vision | [clarifications.md](clarifications.md) |
| Ideas for each operator | [operators architecture](research/20261223-operators-architecture.md) |
| IR, register allocation, what the compiler papers say | [compiling queries](research/20261223-compiling-queries.md) |
| Parquet, JSON and CSV facts | [file formats](research/20261223-file-formats.md) |
| Measurements | [prototype results](research/20261223-prototype-results.md) |
| Kuba's 2025 Zig prototype | [2025 asm-compiler](research/20261223-2025-asm-compiler-prototype.md) |
| Papers | `research/papers/` |
| OctoSQL's source, for reference | `local/octosql` (not checked in) |

## What we learned, in short

- **Reading files is a big part of the work.** For JSON and CSV it was about 95% of DuckDB's time in a simple query. For Snappy-compressed plain Parquet, most of our prototype's time is decompression, which JIT doesn't help with.
- **Generating machine code directly mostly buys compile time.** Runtime wins have to come from SIMD, data layout and better algorithms.
- **High-cardinality `GROUP BY` was our biggest lead,** at 4-5x over both engines. No strategy wins everywhere, but choosing at runtime works.
- **Step size, batch size and early prefetching mattered much less than expected** on the M4.
- **ClickBench's biggest columns are plain strings,** so dictionary tricks alone aren't enough.

## Next step

Claude proposed building the first real slice of the compiler. **Kuba hasn't approved it yet**, and asked for this write-up first.

The slice: SQL in, ARM64 out, for only the integer filter query, from memory and from plain and delta-packed Parquet:

```sql
SELECT sum(v), count(*) FROM ints WHERE a < 500000
```

It would go through every layer once (parser, plan, IR, register allocator, encoder, morsel-driven execution), with the prototype's times as the target. Not discussed yet:

- which SQL parser to use, or whether to write one
- which existing assembler to check the encoder against
- how the code is organized into crates

Other things that came up and are still open:

- trying the "ticket" design for shared `GROUP BY` tables in the prototype
- a faster Snappy decompressor
- TPC-H queries, which we agreed to add for joins, but haven't
- async IO, which is central to the vision but untouched so far

## What Kuba has said

Beyond what's in `clarifications.md`:

- Designs at this point are ideas, not decisions.
- The structure of the encoder is up to Claude. It doesn't have to resemble the 2025 one.
- OctoSQL often pushed predicates down into data sources such as PostgreSQL, and Kuba likes the same idea for Parquet (filtering on dictionary codes, skipping values).
- It's worth thinking about how `LIMIT` stops the operators below it. The operators note has a design.
- HyPer's papers are worth reading on merging aggregates between threads. That turned out well.
- Benchmarks should use the latest DuckDB, and include DataFusion.

## Practical notes

**Local setup.** `local/` isn't checked in. If it's missing, the steps to recreate the data and tools are in the [poc README](poc/README.md).

- `local/data`: integer data (20M rows) as a DuckDB database and Parquet, plus 10 ClickBench partitions (`hits_0`, `hits_10`, ... `hits_90`), about 3 GB in total
- `local/tools/bin/datafusion-cli`: DataFusion 56.0.0
- DuckDB 2.0.1 comes from Homebrew

**Commands**, in `poc/`:

```sh
cargo test --release             # takes seconds; run it after every change
cargo run --release -- compare   # against both engines, about 100 seconds
```

**Things that cost time before:**

- The machine is a fanless MacBook Air, and gets up to 40% slower under sustained load. Run one benchmark at a time with nothing else going on, and check that `compare`'s control query takes the same time at the start and the end.
- DuckDB 2.0 changes its CLI output when it detects an AI agent. Pass `-no-agent`.
- No PDF tools are installed, and the Read tool can't open PDFs without them. Text can be extracted with a few lines of Swift using PDFKit (`PDFDocument(url:)`, then `page(at:)?.string`).
- DuckDB's `parquet_metadata` doesn't show pages. The prototype's `ParquetFile::pages` does.
