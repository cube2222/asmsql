# Current status

Last updated: 2026-12-23. Keep this file current: update it when the state of the project changes, and remove what no longer applies.

## Where we are

**The first slice of the engine works.** It takes a SQL query, turns it into ARM64 code, and runs it on all cores over tables in memory and local Parquet files:

```sh
cargo run --release -- "SELECT sum(v), count(*) FROM 'local/data/ints_delta.parquet' WHERE a < 500000"
```

It's 1.7 to 3.0x faster than the better of DuckDB 2.0.1 and DataFusion 56 on 30 of 33 benchmark queries. The exceptions are three short ClickBench queries. (These numbers are from before the benchmark got its longer warm-up. With it, two of the three are at 1.4x and 2.0x.) (Results of the [first slice](research/20261223-first-slice-results.md), and of the [faster Snappy](research/20261223-snappy-experiments.md) since then)

**The [second slice](#plan-the-second-slice) is on hold.** It skips row groups and adds `GROUP BY`. Skipping works, but Kuba asked to wait with `GROUP BY` (2026-12-23), so don't start on it without a go-ahead. After the slice come the other two [Snappy experiments](#plan-snappy-experiments). The first one is done. Kuba agreed to both plans and all [choices](#agreed-choices) in them, and gave the go-ahead on 2026-12-23.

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
| Snappy experiments, as they get done | [Snappy experiments](research/20261223-snappy-experiments.md) |
| Measurements of the prototype | [prototype results](research/20261223-prototype-results.md) |
| What made Kuba's FNV project so fast | [fast FNV lessons](research/20261223-fast-fnv-lessons.md) |
| Kuba's 2025 Zig prototype | [2025 asm-compiler](research/20261223-2025-asm-compiler-prototype.md) |
| Papers and articles we've read, and what we took from them | [references](research/references.md) |
| History of major rearchitectures | [rearchitectures](research/rearchitectures.md) |
| Copies of some papers | `research/papers/` |
| OctoSQL's source, for reference | `local/octosql` (not checked in) |

The notes mark everything as either a **plan** (agreed, we intend to build it) or a **loose idea** (might try it, no commitment). Keep it that way, and only turn an idea into a plan when Kuba agrees.

## What we learned, in short

- **Reading files is a big part of the work.** For JSON and CSV it was about 95% of DuckDB's time in a simple query. For Snappy-compressed plain Parquet, decompression is the largest part of the time.
- **Our own Snappy decompressor is about twice as fast as Google's** on most columns. It finds out with SIMD where elements could be before it follows them, instead of waiting for one element after the other. ([Details](research/20261223-snappy-experiments.md#1-a-faster-loop))
- **Emitting assembly isn't a runtime win by itself.** Umbra's direct backends mainly gained compile time, and in the FNV project, better instructions alone gained nothing. Its 7.4x came from removing dependencies and interleaving work, with exotic instructions on top.
- **That works where code waits on its own results, not on memory.** It worked for Snappy, but our simple filter can't gain this way.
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
| **Code generator** | Emits IR for each loop, and for the kernels that decode columns and decompress | SQL |
| **Backend** | Instruction table, register allocation, encoding, JIT memory, IR interpreter | Queries, Parquet |
| **Runtime** | Reads files, schedules morsels, decompresses, calls generated code, merges results | How the code was generated |

Generated code and Rust meet in one place: plain functions that take pointers to a batch and to the thread's state, and return a status. They never wait, allocate or panic.

Code is generated at two moments:

- **When the query starts:** the pipeline body, which filters and aggregates one batch.
- **While scanning:** a decode kernel whenever a worker meets a new combination of type, encoding and bit width, and the Snappy kernels when they're first needed. All workers share it afterwards.

### What happens to a morsel

1. An IO task reserves memory from the budget, gets the byte ranges of the needed columns, and puts the morsel in the ready queue. A morsel is a row group. Ranges that are in the page cache are [used in place](research/20261223-execution-and-io.md#mapping-files-or-reading-them), and others are read into a buffer.
2. A CPU worker takes it, and decompresses one page of each column at a time. The Snappy kernels are generated too, in four variants, and the worker picks one for each page.
3. For each batch of 2K rows, every column gets ready. Plain values are used in place, and the others are decoded into a small buffer. Each column keeps its own position, because page boundaries and encodings can differ between columns.
4. The pipeline body runs over the batch and updates the worker's own sums and counts.
5. The morsel's memory goes back to the budget. When all morsels are done, the workers' results are merged.

### Nulls

Parquet stores nulls apart from the values, so the values of a nullable column don't line up with row numbers. Rust turns that information into a bitmap, and a kernel moves the values to their rows. The pipeline body comes in two versions, with and without nulls, and each batch uses the one it needs. Columns that could have nulls but don't then stay fast.

### Testing

- **Encoder:** random instructions against `clang`.
- **Backend:** random programs in the IR interpreter and as machine code, sometimes with very few registers.
- **Loops:** the same list in a slow interpreter and as machine code.
- **Decoding and Snappy kernels:** random data, compared with a simple implementation. The interpreter also checks that they stay within their memory.
- **Runtime:** a fake source that delays and reorders reads, and cancelling in the middle of a query.
- **Whole queries against DuckDB:** random, sorted, repeated and skewed integers, very wide values, nulls (none, some, all), and empty results. Also integer columns from TPC-H and ClickBench. Files come from DuckDB and PyArrow.

The tests were checked by breaking the code on purpose, one place at a time, to see whether a test fails.

### Where it differs from the plan

- **Rust reads the headers of runs** in dictionary codes and definition levels, and fills in repeated values. Kernels handle the bit-packed parts. So generated code doesn't touch every value yet. This might cost time in columns with many short runs, which we haven't measured.
- **Some planned parts of the backend are missing,** because nothing needs them: calls, parallel moves and a peephole pass. Instructions that need consecutive registers use a few fixed ones instead.
- **Generated code always returns success,** as nothing in it can fail so far.

### Known limits

- **Files are trusted.** A corrupt Parquet file can crash the process, or make it read memory that it shouldn't. So can another program that shortens a file while we read it.
- **All files of a table need the same types.** Columns are matched by name. A column that's missing in some file, or has another type there, can't be used.
- **The memory budget only covers what's read from files,** not the buffers for decompressed pages, which every thread keeps for each column.

### Not in the slice

`GROUP BY`, joins, sorting, `LIMIT`, strings, floats, expressions, JSON, CSV, zstd, S3, and all loose ideas. Two things only leave room for later: decompression may hand over pieces of a page, and a pipeline's code can be swapped between morsels.

### Choices

Kuba agreed to all of these:

- **Nulls and dictionary encoding are part of the slice,** although both make it bigger. Nulls affect how every filter and sum is generated. Without dictionary support, it couldn't read ClickBench's integer columns, or most columns with repeated values.
- **SQL parser:** the `sqlparser` crate.
- **Crates:** one each for the backend, the compiler (front end, pipeline builder and code generator), the runtime, and the command line tool. The backend depends on none of the others.
- **Overflowing sums:** a sum that doesn't fit in 64 bits is an error. Only the final total decides, so partial sums have to be exact. Otherwise the same query could fail or succeed depending on how its rows were split between threads. DuckDB returns a 128-bit number, which our tests use to check that we fail exactly when we should. DataFusion silently wraps around.

## Plan: Snappy experiments

**The first one is done, and the other two come after the second slice.** For plain Parquet, Snappy took about 85% of the CPU time that a simple query spends after reading, before the first experiment. These are three separate experiments. Each one only goes into the engine if it makes whole queries faster with all cores busy, also on files it wasn't tuned on: ClickBench, TPC-H from both writers, and synthetic data. We write down the result either way.

1. **A faster loop, also for a single page. Done, and in the engine.** The goal was to beat Google's C++ version with one page, and our earlier version with three. It does both, with one clear exception. Interleaving several pages doesn't gain anything anymore, so a morsel is a single row group again. ([Results](research/20261223-snappy-experiments.md#1-a-faster-loop))
2. **Using uncompressed stretches in place.** Snappy stores data that it can't compress as it is, and we still copy it. In delta-packed files that's nearly everything, and takes about 40% of the CPU time. The goal is to let kernels read those stretches directly. They are at most 64 KB long, so some values continue in the next one.
3. **Decompressing in cache-sized pieces.** The goal is that values are still in cache when they're used, and that less goes through memory. Copies can refer to the last 64 KB, so those have to stay around, and a rare longer distance needs a fallback.

The remaining two need the same change to the architecture: decompression hands over pieces of a page instead of whole pages, and a column's reader deals with values that cross from one piece to the next.

## Plan: the second slice

**On hold after the first step.** It skips row groups using their statistics, and adds `GROUP BY`:

```sql
SELECT k, sum(v), count(*) FROM ints WHERE a < 500000 GROUP BY k HAVING count(*) > 25
```

### Goals

1. **Don't read what can't match,** which matters for any data that's roughly in the order of the filtered column, such as IDs or timestamps.
2. **Bring the prototype's biggest lead into the engine:** `GROUP BY` that's fast with few, many, skewed and all distinct keys, without knowing in advance which it is.
3. **Show that the design holds beyond a single loop:** several loops in a pipeline, several pipelines in a query, hash tables in generated code, and code that's swapped while a query runs.

### What it adds

- **`GROUP BY`** on one or more integer columns. Nulls form a group of their own.
- **`HAVING`** with one comparison.
- **Results with many rows,** in any order.
- **Skipping row groups** whose min/max statistics rule out the filter. All integer columns in our test files have them.
- **Min/max statistics for tables in memory,** which show when 64-bit sums are enough.

### Architecture

```
pipeline 1, over the table:     scan → filter → group in the thread's small table → partitions
pipeline 2, over partitions:    merge the groups of one partition → HAVING → result
```

This is the prototype's adaptive strategy, based on HyPer's:

1. **Each thread groups into its own small table,** which fits in its cache. That handles few or skewed keys.
2. **When the table is full, its groups move to partitions,** chosen by bits of the key's hash.
3. **If the first full table shows that few rows share a group,** the thread switches to code that sends rows straight to the partitions.
4. **When all threads are done, each partition becomes a morsel** of the second pipeline. No other thread has groups with the same keys, so nothing is shared.

What changes in each part:

| Part | Change |
|---|---|
| **Front end** | `GROUP BY` and `HAVING`. The plan's aggregate gets keys |
| **Pipeline builder** | Makes several pipelines, each with several loops: filter and hash with SIMD into a small buffer, then update the table row by row. Also decides the layout of rows in tables and partitions |
| **Code generator** | Loops over buffers, looking up and updating groups. Merging partial groups is generated too |
| **Backend** | Only new instructions |
| **Runtime** | Runs pipelines one after the other, owns the memory of tables and partitions, chooses between versions of a pipeline, and drops row groups before anything is read |

**Generated code still never allocates.** Between two loops, the runtime makes sure that there's room for a whole batch of new groups, by growing or emptying the table. The [loop experiment](research/20261223-compiling-queries.md#lists-of-loops) showed that this works.

**Skipping is a decision of the scan.** It gets the filter in a simple form, a column with a range of values, and applies it to the footer's statistics. Filters that only become known while a query runs could later use the same path.

### Testing

As in the first slice, plus:

- **Groups against DuckDB,** regardless of order: few, many, skewed and all distinct keys, several keys, nulls, extreme values, and columns from TPC-H and ClickBench.
- **Every strategy is forced,** with tiny tables and a deliberately bad hash function, so that the rare paths run as well: full tables, collisions, and switching in the middle.
- **Skipping:** counts what is read, and compares results on files where statistics are missing or only cover nulls.

### Done when

- all of these tests pass
- `GROUP BY` is within 10% of the prototype's adaptive strategy on the same 20M rows. From memory: 4.7 ms for 1,000 groups, 29 ms for 2M groups, 34 ms with half of the rows in one group, and 53 ms for all distinct keys. With 2M groups from Parquet: 41 ms plain, and 32 ms delta-packed
- narrow filters over ordered data are faster than in both other engines, in files from several sources. **Done.** This replaced a goal about a single ClickBench query, as Kuba was worried about overfitting to the benchmark
- it's compared with DuckDB and DataFusion on all kinds of keys and files

### Order of work

1. **Skipping row groups. Done.** The scan leaves out row groups where the filter can't be true for any row, and those where the filtered column is always null. That makes it 1.4 to 2.1x faster than the better of the other two engines, [measured](#skipping-row-groups) on synthetic data, TPC-H and ClickBench.
2. **`GROUP BY` from memory on one thread,** with a table that simply grows. From here on, whole queries are tested.
3. **Partitions and the second pipeline,** on all threads.
4. **Switching strategies** while running.
5. **`HAVING`, then the benchmarks.**

### Skipping row groups

Best (median) of 9 runs in ms, on 2026-12-23. The timers of the other two only have 1 ms resolution:

| Filter | File | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Sorted column, 1% of its range | DuckDB, plain | 3 (3) | 3 (3) | 1.4 (1.6) |
| | DuckDB, delta-packed | 2 (2) | 1 (1) | 0.6 (0.7) |
| | PyArrow | 8 (8) | 10 (11) | 5.4 (5.4) |
| TPC-H, 10% of `l_orderkey` | DuckDB | 2 (2) | 5 (5) | 1.2 (1.3) |
| | PyArrow | 7 (7) | 8 (8) | 3.6 (3.8) |
| ClickBench, `CounterID = 62` | 10 files | 3 (3) | 2 (2) | 1.4 (1.5) |

- **It only helps if the data is in some order.** Filters on random columns take as long as before.
- **Large row groups limit it.** PyArrow puts up to a million rows in each, and a single thread processes a whole one.
- **It only works for integers,** like the rest of the engine. Dates should be easy to add. Strings and floats need more care, because long strings can have shortened statistics, and floats have NaN.

Source: `cargo bench -p cli -- narrow`

### Not in the slice

`ORDER BY`, `LIMIT`, joins, strings, expressions, subqueries, spilling to disk, sharing one table between threads, using small key ranges as array positions, and grouping by dictionary codes.

### Agreed choices

Kuba agreed to all of these:

- **Several key columns from the start.** It's more work, but the layout and the comparisons then depend on the query, which is where generated code should help.
- **`HAVING` is included,** mainly for the benchmarks. Without it, they'd measure how fast each engine prints millions of groups.
- **Groups have to fit in memory.** A query that needs more than its limit fails with an error.
- **Sums per group stay exact,** which takes 128 bits per sum instead of the prototype's 64, and so more memory traffic. Where the statistics prove that a sum can't overflow, the code uses 64 bits. In the same way, the number of rows can prove that 32 bits are enough for a count.
- **Tables in memory get statistics too:** the smallest and largest value of each column, computed when the table is created. Without them, sums over these tables would always take 128 bits. Groups would then be about twice as big as the prototype's 16 bytes, and most of the [speed goals](#done-when) are for tables in memory.
- **`ORDER BY` with `LIMIT` waits for a third slice,** although most ClickBench queries with `GROUP BY` need it.

## Loose ideas

Kuba likes these and is happy for us to try them, but there's no commitment to build them, and none has been tried:

- a decompressor of our own for zstd
- applying the FNV project's approach (breaking dependency chains, interleaving stages, automatic tuning) to more kernels than Snappy
- racing compiled variants on real morsels
- having agents search for the best kernels offline
- specializing code for a file's statistics, beyond the 64-bit sums planned for `GROUP BY`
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
cargo bench -p cli               # a few queries against DuckDB and DataFusion, 15-20 seconds
cargo bench -p cli -- tpch       # only queries with "tpch" in their name
cargo bench -p cli -- all        # everything, more than a minute
```

**Don't spend too much time on benchmarks after every change** (Kuba, 2026-12-23). Changes that shouldn't affect speed don't need one. For the others, the default queries or just the affected ones are enough. Run all of them when a slice or an experiment is finished.

The prototype has its own, to be run in `poc/`: `cargo test --release`, and `cargo run --release -- compare`.

**Adding an instruction** takes one entry in `crates/backend/src/inst.rs`. The tests against `clang` and with random programs then cover it automatically.

**Checking the tests.** Break the code in a scratch copy of the repository, one place at a time, and see whether a test fails. Copy files without their old timestamps, or cargo keeps using code from the previous change.

**Test data.** Evenly spaced numbers, such as `i * 7919 % 1000`, have only two distinct differences, so delta packing and Snappy shrink them to almost nothing. DuckDB's `hash(i)` gives numbers that don't compress.

**Things that cost time before:**

- Short queries need a warm-up of about 0.1 s before measuring, and the same one for all engines. Without it, the CPU isn't at full speed yet, and a query of 1.4 ms looked like 2.7 ms.
- The machine is a fanless MacBook Air, and gets up to 40% slower under sustained load. Run one benchmark at a time with nothing else going on, and check that the query that's repeated at the end takes about as long as at the start.
- DuckDB 2.0 changes its CLI output when it detects an AI agent. Pass `-no-agent`.
- No PDF tools are installed, and the Read tool can't open PDFs without them. Text can be extracted with a few lines of Swift using PDFKit (`PDFDocument(url:)`, then `page(at:)?.string`).
- DuckDB's `parquet_metadata` doesn't show pages. The prototype's `ParquetFile::pages` does.
