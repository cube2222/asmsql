# Current status

Last updated: 2026-12-23. Keep this file current: update it when the state of the project changes, and remove what no longer applies.

## Where we are

**There is no engine yet.** So far we have an idea, some decisions, research notes, and a hand-written prototype that shows how fast generated code could be. No SQL parsing, planning, IR or code generation exists. `poc/` also has an interpreter for pipelines described as lists of loops, which tests that part of the plan.

The prototype ([poc/](poc/README.md)) has a few queries written by hand in Rust and NEON: an integer filter with aggregates, integer `GROUP BY` with several strategies, and two ClickBench string queries. They run from memory and from Parquet, and are tested against DuckDB. It was 1.5 to 4.9x faster than the better of DuckDB 2.0.1 and DataFusion 56 on every query, but without overflow checks, nulls or spilling.

It's a throwaway for learning, not the start of the engine. Its Parquet container parsing, decoding kernels, benchmark setup and equivalence tests may still be worth reusing.

## Where to find things

| What | Where |
|---|---|
| Vision | [idea.md](idea.md) |
| Decisions, which win over the vision | [clarifications.md](clarifications.md) |
| Operators, mostly loose ideas | [operators architecture](research/20261223-operators-architecture.md) |
| Code emission, IR, register allocation, what the compiler papers say | [compiling queries](research/20261223-compiling-queries.md) |
| Scheduling, async IO, decompression | [execution and IO](research/20261223-execution-and-io.md) |
| Parquet, JSON and CSV facts | [file formats](research/20261223-file-formats.md) |
| Measurements | [prototype results](research/20261223-prototype-results.md) |
| What made Kuba's FNV project so fast | [fast FNV lessons](research/20261223-fast-fnv-lessons.md) |
| Kuba's 2025 Zig prototype | [2025 asm-compiler](research/20261223-2025-asm-compiler-prototype.md) |
| Papers | `research/papers/` |
| OctoSQL's source, for reference | `local/octosql` (not checked in) |

The notes mark everything as either a **plan** (agreed, we intend to build it) or a **loose idea** (might try it, no commitment). Keep it that way, and only turn an idea into a plan when Kuba agrees.

## What we learned, in short

- **Reading files is a big part of the work.** For JSON and CSV it was about 95% of DuckDB's time in a simple query. For Snappy-compressed plain Parquet, decompression is the largest part of our prototype's time.
- **Our own Snappy decompressor beats Google's** by interleaving three pages on one core. `URL LIKE` went from 47 to 27 ms, while integer queries gained little. Even just using Google's C++ version would be a big step up from the Rust crate for strings.
- **Emitting assembly isn't a runtime win by itself.** Umbra's direct backends mainly gained compile time, and in the FNV project, better instructions alone gained nothing. Its 7.4x came from removing dependencies and interleaving work, with exotic instructions on top.
- **That works where code waits on its own results, not on memory.** Snappy fits, as we've now seen. Our simple filter doesn't.
- **High-cardinality `GROUP BY` was our biggest lead,** at 4-5x over both engines. No strategy wins everywhere, but choosing at runtime works.
- **Step size, batch size and early prefetching mattered much less than expected** on the M4.
- **ClickBench's biggest columns are plain strings,** so dictionary tricks alone aren't enough.

## How general are the results?

- **Snappy** was tested on ClickBench, synthetic integers, and TPC-H files from DuckDB and PyArrow.
- **Everything else has seen less variety.** The filter and `GROUP BY` ran on random integers, and the string queries only on ClickBench. The prototype has no null support, and expects DuckDB's file layout for the integer queries.
- **Test new kernels on data they weren't tuned on,** before trusting a speedup. TPC-H exposed a case where our Snappy was slower than both libraries, which ClickBench had hidden.

## Plan: the next step

Build the first real slice of the compiler. Kuba agreed with the overall structure of code emission and async orchestration. The idea of turning pipelines into lists of loops was tested with an interpreter (`poc/src/loops.rs`), and held up. **The slice itself hasn't been started, so check with Kuba before you begin.**

The slice: SQL in, ARM64 out, for only the integer filter query, from memory and from plain and delta-packed Parquet:

```sql
SELECT sum(v), count(*) FROM ints WHERE a < 500000
```

It goes through every layer once: parser, plan, lists of loops, IR, register allocator, encoder, and morsel-driven execution. The target is the prototype's times.

- **Code emission** is built properly, but only with the instructions this query needs. See [compiling queries](research/20261223-compiling-queries.md).
- **IO** starts with local files behind the async interface, plus a fake slow source for tests. See [execution and IO](research/20261223-execution-and-io.md).
- **Built in from the start:** the IR interpreter with random program tests, decompression that hands over pieces instead of whole pages, and pipeline code that can be swapped between morsels.

Not discussed yet:

- which SQL parser to use, or whether to write one
- how the code is organized into crates
- what to borrow from the FNV project's compiler. Claude first recommended porting it, but after reading the code suggests only taking a few ideas and the measured latencies (see [lessons](research/20261223-fast-fnv-lessons.md))

## Loose ideas

Kuba likes these and is happy for us to try them, but there's no commitment to build them, and none has been tried:

- decompressing in cache-sized pieces
- an interleaved decompressor for zstd
- applying the FNV project's approach (breaking dependency chains, interleaving stages, automatic tuning) to more kernels, now that it worked for Snappy
- racing compiled variants on real morsels
- having agents search for the best kernels offline
- specializing code for a file's statistics
- the "ticket" design for shared `GROUP BY` tables

## Planned for later

TPC-H queries, which we agreed to add because ClickBench has no joins.

## What Kuba has said

Beyond what's in `clarifications.md`:

- Emitting ARM64 directly should let us use more exotic instructions and better low-level optimizations than a compiler could, as in the FNV project.
- OctoSQL often pushed predicates down into data sources such as PostgreSQL, and Kuba likes the same idea for Parquet (filtering on dictionary codes, skipping values).
- It's worth thinking about how `LIMIT` stops the operators below it. The operators note has some ideas.
- HyPer's papers are worth reading on merging aggregates between threads. That turned out well.

## Practical notes

**Local setup.** `local/` isn't checked in. If it's missing, the steps to recreate the data and tools are in the [poc README](poc/README.md).

- `local/data`: integer data (20M rows) as a DuckDB database and Parquet, plus 10 ClickBench partitions (`hits_0`, `hits_10`, ... `hits_90`), about 3 GB in total, and TPC-H at scale factor 1 as Parquet (about 0.5 GB)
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
