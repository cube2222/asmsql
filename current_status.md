# Current status

Last updated: 2026-12-23. Keep this file current: update it when the state of the project changes, and remove what no longer applies.

## Where we are

**The first slice of the engine works.** It takes a SQL query, turns it into ARM64 code, and runs it on all cores over tables in memory and local Parquet files:

```sh
cargo run --release -- "SELECT sum(v), count(*) FROM 'local/data/ints_delta.parquet' WHERE a < 500000"
```

It's within 10% of the hand-written prototype, and 1.5 to 2.7x faster than the better of DuckDB 2.0.1 and DataFusion 56 on 30 of 33 benchmark queries. The exceptions are three short ClickBench queries, and it's slower on one of them. ([Results](research/20261223-first-slice-results.md))

**What comes next isn't decided.** Kuba has only agreed to the first slice so far.

[poc/](poc/README.md) is the prototype from before: a few queries written by hand in Rust and NEON, with no compiler. It's a throwaway, but it still has the only `GROUP BY` and string queries, and an interpreter for more complicated lists of loops.

## Where to find things

| What | Where |
|---|---|
| Vision | [idea.md](idea.md) |
| Decisions, which win over the vision | [clarifications.md](clarifications.md) |
| Operators, mostly loose ideas | [operators architecture](research/20261223-operators-architecture.md) |
| Code emission, IR, register allocation, what the compiler papers say | [compiling queries](research/20261223-compiling-queries.md) |
| Scheduling, async IO, decompression | [execution and IO](research/20261223-execution-and-io.md) |
| Optimizer, which doesn't exist yet | [query optimizer](research/20261223-query-optimizer.md) |
| Parquet, JSON and CSV facts | [file formats](research/20261223-file-formats.md) |
| The engine | `crates/`, described [below](#the-first-slice) |
| Measurements of the engine | [first slice results](research/20261223-first-slice-results.md) |
| Measurements of the prototype | [prototype results](research/20261223-prototype-results.md) |
| What made Kuba's FNV project so fast | [fast FNV lessons](research/20261223-fast-fnv-lessons.md) |
| Kuba's 2025 Zig prototype | [2025 asm-compiler](research/20261223-2025-asm-compiler-prototype.md) |
| Papers and articles we've read, and what we took from them | [references](research/references.md) |
| Copies of some papers | `research/papers/` |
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
- **The engine** is tested and measured on many kinds of integers (random, sorted, repeated, skewed, very wide, with nulls), in files from DuckDB and PyArrow, and on TPC-H and ClickBench.
- **The prototype's `GROUP BY` and string queries have seen less variety.** `GROUP BY` ran on random integers, and the string queries only on ClickBench, both without nulls.
- **Test new kernels on data they weren't tuned on,** before trusting a speedup. TPC-H exposed a case where our Snappy was slower than both libraries, which ClickBench had hidden.

## The first slice

**Done.** Kuba agreed to the plan and gave the go-ahead on 2026-12-23. This describes what was built.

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

1. An IO task reserves memory from the budget, gets the byte ranges of the needed columns, and puts the morsel in the ready queue. A morsel is three row groups, or a single one near the end of the table. Ranges that are in the page cache are [used in place](research/20261223-execution-and-io.md#mapping-files-or-reading-them), and others are read into a buffer.
2. A CPU worker takes it, and decompresses pages of the same column together, three at a time. This uses the prototype's Snappy.
3. For each batch of 2K rows, every column gets ready. Plain values are used in place, and the others are decoded into a small buffer. Each column keeps its own position, because page boundaries and encodings can differ between columns.
4. The pipeline body runs over the batch and updates the worker's own sums and counts.
5. The morsel's memory goes back to the budget. When all morsels are done, the workers' results are merged.

### Nulls

Parquet stores nulls apart from the values, so the values of a nullable column don't line up with row numbers. Rust turns that information into a bitmap, and a kernel moves the values to their rows. The pipeline body comes in two versions, with and without nulls, and each batch uses the one it needs. Columns that could have nulls but don't then stay fast.

### Testing

- **Encoder:** random instructions against `clang`.
- **Backend:** random programs in the IR interpreter and as machine code, sometimes with very few registers.
- **Loops:** the same list in a slow interpreter and as machine code.
- **Runtime:** a fake source that delays and reorders reads, and cancelling in the middle of a query.
- **Whole queries against DuckDB:** random, sorted, repeated and skewed integers, very wide values, nulls (none, some, all), and empty results. Also integer columns from TPC-H and ClickBench. Files come from DuckDB and PyArrow.

The tests were checked by breaking the code on purpose, one place at a time, to see whether a test fails.

### Where it differs from the plan

- **Rust reads the headers of runs** in dictionary codes and definition levels, and fills in repeated values. Kernels handle the bit-packed parts. So generated code doesn't touch every value yet. This might cost time in columns with many short runs, which we haven't measured.
- **Some planned parts of the backend are missing,** because nothing needs them: calls, parallel moves, consecutive registers and a peephole pass.
- **Generated code always returns success,** as nothing in it can fail so far.

### Known limits

- **Files are trusted.** A corrupt Parquet file can crash the process, or make it read memory that it shouldn't. So can another program that shortens a file while we read it.
- **All files of a table need the same types.** Columns are matched by name. A column that's missing in some file, or has another type there, can't be used.
- **The memory budget only covers what's read from files,** not the buffers for decompressed pages, which every thread keeps for each column.
- **Statistics aren't used,** so a filter never skips row groups.

### Not in the slice

`GROUP BY`, joins, sorting, `LIMIT`, strings, floats, expressions, JSON, CSV, zstd, S3, and all loose ideas. Two things only leave room for later: decompression may hand over pieces of a page, and a pipeline's code can be swapped between morsels.

### Choices

Kuba agreed to all of these:

- **Nulls and dictionary encoding are part of the slice,** although both make it bigger. Nulls affect how every filter and sum is generated. Without dictionary support, it couldn't read ClickBench's integer columns, or most columns with repeated values.
- **SQL parser:** the `sqlparser` crate.
- **Crates:** one each for the backend, the compiler (front end, pipeline builder and code generator), the runtime, and the command line tool. The backend depends on none of the others.
- **Overflowing sums:** a sum that doesn't fit in 64 bits is an error. Only the final total decides, so partial sums have to be exact. Otherwise the same query could fail or succeed depending on how its rows were split between threads. DuckDB returns a 128-bit number, which our tests use to check that we fail exactly when we should. DataFusion silently wraps around.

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
- The eventual optimizer must correctly remove unused fields from scans. Simple queries already only read the columns they use.
- It's worth thinking about how `LIMIT` stops the operators below it. The operators note has some ideas.
- HyPer's papers are worth reading on merging aggregates between threads. That turned out well.

## Practical notes

**Local setup.** `local/` isn't checked in. If it's missing, the steps to recreate the data and tools are in the [poc README](poc/README.md).

- `local/data`: integer data (20M rows) as a DuckDB database and Parquet, plus 10 ClickBench partitions (`hits_0`, `hits_10`, ... `hits_90`), about 3 GB in total, and TPC-H at scale factor 1 as Parquet (about 0.5 GB)
- `local/data/bench`: synthetic integer columns for the engine's benchmark, which writes them itself if they're missing (1.5 GB)
- `local/tools/bin/datafusion-cli`: DataFusion 56.0.0
- DuckDB 2.0.1 comes from Homebrew

**Commands:**

```sh
cargo test                       # takes seconds; run it after every change
cargo bench -p cli               # against DuckDB and DataFusion, about a minute
cargo bench -p cli -- tpch       # only queries with "tpch" in their name
```

The prototype has its own, to be run in `poc/`: `cargo test --release`, and `cargo run --release -- compare`.

**Adding an instruction** takes one entry in `crates/backend/src/inst.rs`. The tests against `clang` and with random programs then cover it automatically.

**Checking the tests.** Break the code in a scratch copy of the repository, one place at a time, and see whether a test fails. Copy files without their old timestamps, or cargo keeps using code from the previous change.

**Test data.** Evenly spaced numbers, such as `i * 7919 % 1000`, have only two distinct differences, so delta packing and Snappy shrink them to almost nothing. DuckDB's `hash(i)` gives numbers that don't compress.

**Things that cost time before:**

- The machine is a fanless MacBook Air, and gets up to 40% slower under sustained load. Run one benchmark at a time with nothing else going on, and check that the query that's repeated at the end takes about as long as at the start.
- DuckDB 2.0 changes its CLI output when it detects an AI agent. Pass `-no-agent`.
- No PDF tools are installed, and the Read tool can't open PDFs without them. Text can be extracted with a few lines of Swift using PDFKit (`PDFDocument(url:)`, then `page(at:)?.string`).
- DuckDB's `parquet_metadata` doesn't show pages. The prototype's `ParquetFile::pages` does.
