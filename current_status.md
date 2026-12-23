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

## Plan: the first slice of the compiler

**In progress.** Kuba gave the go-ahead on 2026-12-23. Steps 1 to 4 are done: SQL runs as generated code over tables in memory and Parquet files, with async IO and all cores. Step 5, the benchmarks, is next.

The slice is the smallest version of the real engine that takes a SQL query and runs it as generated ARM64 code:

```sql
SELECT sum(v), count(*) FROM ints WHERE a < 500000
```

### Goals

1. **Show that generated code can match hand-written code.** The prototype's times are the target.
2. **Have every layer once, in its intended shape.** Each layer supports very little, but later queries should extend it, not replace it.
3. **Make correctness checkable from the start,** because mistakes in generated code are easy to miss.
4. **Answer open questions:** how long it takes to generate a kernel, how many a query needs, and what the async runtime costs.

### What it supports

- **Queries:** one table, any number of `sum(column)` and `count(*)`, and optionally one comparison between a column and a constant in `WHERE`. Columns are 32 or 64-bit integers.
- **Sources:** columns in memory, and local Parquet files, uncompressed or with Snappy.
- **Encodings:** plain, delta-packed and dictionary. Dictionary codes are simply looked up, without any of the dictionary tricks from the notes.
- **Nulls.**

### Architecture

```
SQL → front end → typed plan → pipeline builder → list of loops
                                                       ↓
machine code ← backend ← IR (ARM64, virtual registers) ← code generator
     ↓
runtime:   IO tasks → ready queue → CPU workers → merged result
```

| Part | Job | Doesn't know about |
|---|---|---|
| **Front end** | Parses SQL, looks up columns and types, produces a typed plan | Loops, files' encodings |
| **Pipeline builder** | Turns the plan into a list of loops, as plain data | Registers, instructions |
| **Code generator** | Emits IR for each loop, and for the kernels that decode columns | SQL |
| **Backend** | Instruction table, register allocation, encoding, JIT memory, IR interpreter | Queries, Parquet |
| **Runtime** | Reads files, schedules morsels, decompresses, calls generated code, merges results | How the code was generated |

Generated code and Rust meet in one place: plain functions that take pointers to a batch and to the thread's state, and return a status. They never wait, allocate or panic.

Code is generated at two moments:

- **When the query starts:** the pipeline body, which filters and aggregates one batch.
- **While scanning:** a decode kernel whenever a worker meets a new combination of type, encoding and bit width. All workers share it afterwards.

### What happens to a morsel

1. An IO task reserves memory from the budget, reads the byte ranges of the needed columns, and puts the morsel in the ready queue. A morsel is one or more row groups.
2. A CPU worker takes it, and decompresses pages of the same column together, three at a time. This uses the prototype's Snappy.
3. For each batch of 1-2K rows, every column gets ready. Plain values are used in place, and the others are decoded into a small buffer. Each column keeps its own position, because page boundaries and encodings can differ between columns.
4. The pipeline body runs over the batch and updates the worker's own sums and counts.
5. The morsel's memory goes back to the budget. When all morsels are done, the workers' results are merged.

### Nulls

Parquet stores nulls apart from the values, so the values of a nullable column don't line up with row numbers. A separate kernel turns that information into a mask and moves the values to their rows. The pipeline body comes in two versions, with and without null masks, and the runtime picks one per batch. Columns that could have nulls but don't, like the integer columns in our ClickBench partitions, then stay fast.

### Testing

- **Encoder:** random instructions against `clang`.
- **Backend:** random programs in the IR interpreter and as machine code, sometimes with very few registers.
- **Loops:** the same list in a slow interpreter and as machine code.
- **Runtime:** a fake source that delays and reorders reads, and cancelling in the middle of a query.
- **Whole queries against DuckDB:** random, sorted, repeated and skewed integers, very wide values, nulls (none, some, all), and empty results. Also integer columns from TPC-H and ClickBench. Files come from DuckDB and PyArrow.

### Done when

- all of these tests pass
- the filter query is within 10% of the prototype on the same 20M rows, not counting compile time: 2.2 ms from memory, 14 ms from plain Parquet, 6.1 ms from delta-packed Parquet
- compile time is measured and reported separately
- it's compared with DuckDB and DataFusion on all of the data above, not only on random integers

### Order of work

Each step ends with something that runs and is tested.

1. **Backend,** with only the instructions the query needs.
2. **SQL to result, from memory, on one thread.** From here on, every step is tested with whole queries.
3. **Parquet:** plain, then dictionary, then delta-packed, then nulls.
4. **Runtime:** IO tasks, workers, memory budget and cancelling.
5. **Benchmarks** against the prototype, DuckDB and DataFusion.

### Not in the slice

`GROUP BY`, joins, sorting, `LIMIT`, strings, floats, expressions, JSON, CSV, zstd, S3, and all loose ideas. Two things only leave room for later: decompression may hand over pieces of a page, and a pipeline's code can be swapped between morsels.

### Choices

Kuba agreed to all of these:

- **Nulls and dictionary encoding are part of the slice,** although both make it bigger. Nulls affect how every filter and sum is generated. Without dictionary support, it couldn't read ClickBench's integer columns, or most columns with repeated values.
- **SQL parser:** the `sqlparser` crate.
- **Crates:** one each for the backend, the compiler (front end, pipeline builder and code generator), the runtime, and the command line tool. The backend depends on none of the others.
- **Overflowing sums:** a sum that doesn't fit in 64 bits is an error. Only the final total decides, so partial sums have to be exact. Otherwise the same query could fail or succeed depending on how its rows were split between threads. DuckDB returns a 128-bit number and DataFusion silently wraps around, so tests can't compare this case directly.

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
