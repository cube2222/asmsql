# Current status

Only the action plan, and where things are in the code. The main agent keeps both current, and removes what's done.

## Action plan

**The machine has 8 cores and 32 GB since 2026-12-28.** Everything after step 1 waits until Kuba says so.

**Running now:** step 1, the whole suite. And five subagents empty `docs/old`, by the rules in the [workdoc](workdocs/docs-cleanup.md#how-to-empty-docsold), in the workspaces `json`, `json-type`, `distinct`, `joins` and `order`.

**The state of `main`:** it has everything that's finished. But the whole test suite last passed at `0bed351b`. Since then, only the affected tests ran on each merge, and nothing ran on the last four pieces together: the memory of the Parquet reader, fewer threads if memory is scarce, `array_agg(DISTINCT x)` in any order, and the stored results of DuckDB.

**Next, in this order:**

1. **Run the whole suite:** `scripts/heavy.sh scripts/test.sh`. If something fails, fix it on top.
2. **Finish three pieces,** each with its workdoc:
   - [Subqueries over long lists](workdocs/subqueries-over-long-lists.md) take far too much memory. Not started.
   - [`LEFT JOIN`s with a condition about one side](workdocs/left-join-about-one-side.md) are slow. The code is written.
   - [`CASE` with many `WHEN`s](workdocs/case-with-many-whens.md) takes long to plan. Nearly finished.
3. **Small fixes,** found while the architecture pages were written. The first three are confirmed:
   - A broken Parquet file whose footer says that a column has 0 bytes ends the whole process with a panic, instead of an error (`is_resident` in `runtime/src/storage.rs`).
   - A `WHERE` with about 4,000 `OR`s or more ends the process with a stack overflow. DuckDB can run it. `stacker` is only used for nested queries and `UNION` so far.
   - Filtering a subquery by a single table can read a slow file in vain (`small_table` in `optimizer/narrow.rs`, which doesn't look at `is_slow`). A query over a CSV file takes 140 instead of 122 ms because of that.
   - Only seen in the code so far: `shared` in `runtime/src/kernels.rs` holds a lock while it generates a kernel, so threads that need another one wait. And the buffers for JSON and CSV don't count towards the memory limit.
4. **A long run of all random tests** with new seeds, about 45 minutes. First find out why `random_different_values` needs up to 3 GB for a table with 1,000 rows.
5. **Rename `Text` to `Bytes`,** the 16 bytes for a string, a list or JSON. And add tests for three older fixes that have none: `498fd9c4` (constants in registers), `426fc2cc` (casting text to decimals) and `903423c6` (conditions with text functions over several tables).
6. **A full benchmark.** On the new machine, DuckDB and DataFusion have to be measured again first, which takes over an hour. Three questions are left for it:
   - How fast is `array_agg(DISTINCT x)`? The queries are in `local/experiments/lists/distinct.sql`.
   - Does counting the reader's memory cost speed? Compare with `45a22871`, mainly for texts, many columns, very short queries, zstd and lists.
   - Did joins or `CASE` get slower because of step 2?
7. **SQLStorm** with 1,000 random queries, 30 to 40 minutes. In the last run, only we had a result for 37 of them, and we don't know why for 35. The script prints DuckDB's reasons as totals now.
8. **[Two experiments with stored results](old/20261226-stored-results.md#plan-two-experiments):** passing them on without storing them, and possibly kernels that work directly on rows.
9. **[Calculated patterns for `LIKE`, and `~` and `!~`](workdocs/calculated-patterns.md).**

**After that, breadth comes first.** (Kuba, 2026-12-28) Of 33 common features that Claude tried, 32 don't work yet. Each step gets a design first.

10. **The gaps for everyday queries:**
    - Dates and times: `date_diff`, `strftime`, differences of timestamps, time zones, `TIME`.
    - Aggregates: `arg_max`, quantiles, `bool_and`, `corr`, approximate distinct counts.
    - Convenience: `generate_series`, `SELECT * EXCLUDE`, `filename`, `EXPLAIN`, `DESCRIBE`, views.
    - An as-of join, which also fixes the query where we're furthest behind DuckDB.
11. **The missing types:** `STRUCT` and `MAP`, Parquet columns with decimals of more than 18 digits, large unsigned integers, and functions with functions in them, such as `list_transform`.
12. **Files in and out:**
    - `COPY TO` for Parquet, CSV and JSON, on all cores and with generated encoders.
    - Compressed CSV and JSON, folders such as `year=2024/`, and JSON files with one large array.
    - Planning queries over many S3 files with only a few of them, so that a `LIMIT` starts right away.
13. **Faster and larger:**
    - First profile a few queries in DuckDB, DataFusion and ours, to know where our lead comes from and what's left.
    - Run independent parts of a statement at the same time. The planner can already hand out several, but `run_program` in `runtime/src/program.rs` runs one after the other. First measure how often threads have nothing to do because of that.
    - Try to merge all filters into one kernel.
    - Spill to disk behind a flag, and benchmark on data that's larger than memory, such as the New York taxi dataset.

**Next to that: the [rest of the cleanup](workdocs/docs-cleanup.md) of the documents.** The architecture pages are done, so `docs/old` can be emptied now.

**Later, without an order:**

- On the M4: run `scripts/duckdb.sh` once, then the full benchmark, and measure the [limits for joins and groups](old/20261224-joins-plan.md#whats-left) that come from Graviton5 or are guesses.
- PostgreSQL as a source, and possibly an architecture for plugins. Whether we want one is open, and depends on how large the binary gets. (Kuba)

**Parked commits,** which nobody may abandon: `open-left-join` and `open-case` (bookmarks, for step 2), `6e4ed402` (reading stored results in batches, for step 8), `54e91c44` (moving conditions into queries that are used several times), and `58fa53db` ([larger tables for groups](old/20261223-grouping-results.md#tried-larger-tables-if-all-groups-fit), which made our benchmark slower).

## Layout

Each file starts with a comment that says what it does.

```
crates/backend/        ARM64 instructions → machine code. Knows nothing about queries
  src/inst.rs            the table that defines every instruction, once
  src/func.rs            `Builder`, for writing functions with virtual registers
  src/allocate.rs        register allocation. `encode.rs` and `jit.rs` make machine code

crates/compiler/       SQL → functions for the backend
  src/front_end/         SQL → plan
  src/plan/              plans, expressions, bounds, and what's known about rows
  src/optimizer/         which part of a statement runs next, and all rules (`rules.rs`). `joins/` has the order of joins
  src/build/             plan → pipelines
  src/pipeline.rs        pipelines as lists of loops, as plain data
  src/generate/          pipelines → functions
  src/text/              functions of text, JSON, lists and regular expressions
  src/lines/             kernels for JSON and CSV files
  src/sort/              kernels for sorting
  src/*.rs               kernels for Parquet's encodings, Snappy, zstd, joins and windows
  tests/                 random pipelines and kernels, compared with simple versions

crates/runtime/        everything around generated code: files, threads, memory
  src/lib.rs             `Engine`: tables, options, and running a query
  src/program.rs         runs the parts of a statement that the planner asks for
  src/schedule.rs        IO tasks, worker threads, cancelling
  src/parquet/           reading Parquet files
  src/lines/             reading JSON and CSV files
  src/s3/                files on S3
  src/groups.rs, joins/, sort/, recursion.rs, rows.rs, totals.rs   running each kind of query
  src/limit.rs           the memory limit of a query
  tests/queries/         whole queries against DuckDB. `by_hand/` is the suite on realistic data, as plain `.sql` files
  tests/broken/          broken Parquet files

crates/cli/            the `sqlasm` tool, and the benchmarks in `benches/`
scripts/               tests, benchmarks, comparing engines and versions, and setting up a machine
docs/                  see AGENTS.md. How to test, measure and set up a machine is in `development.md`
local/                 data, tools and experiments, not checked in
```
