# Current status

Only the action plan, and where things are in the code. The main agent keeps both current, and removes what's done.

## Action plan

**Everything up to and including step 13 can go ahead without waiting for Kuba,** who agreed to that on 2026-12-28 and is mostly hands-off for a while. That also holds after a compaction, and in a new session:

- **Each larger step needs a design,** as always. The main agent writes it as a workdoc and then goes ahead, without waiting for an approval.
- **Where engines disagree,** check PostgreSQL, DuckDB and DataFusion, and pick the most reasonable. If all three agree, do the same.
- **Every choice that Kuba would normally have been asked about** goes to [choices to review](workdocs/choices-to-review.md), so that Kuba can look at them at any time. The main agent goes through them every few merges, and only leaves the important ones there. (Kuba)
- **What goes against one of Kuba's [decisions](clarifications.md) waits,** and is listed there, too.
- **Experiments without a clear gain stay out of `main`,** as a parked commit.
- **Finished work is merged and pushed to `main`** along the way, as in the lifecycle in [AGENTS.md](../AGENTS.md). Nothing that changes how queries run gets there without the whole suite.
- **Not possible from here:** writing to real S3, and anything on the M4. Build it, test it against the fake S3 server, and note what's left to measure. Reading from real S3 [works](development.md#machines), but each request costs money, so only measure what's needed.

**Running now:** [the interactive mode](workdocs/interactive.md), and the last measurement for faster loops over runs of codes, because the gain is just at the limit. Then come the measurements and notes that are left for [spilling](workdocs/spilling.md#whats-left-to-do), for a new agent.

**The whole suite** passed on 2027-01-01, with 1,539 tests, after subqueries over lists became functions of the list. Two tests still expected a join there, and passed once they were changed. `scripts/on_disk.py` found no differences either, apart from one part of SQLStorm that needed more than 7 GB and has never finished.

**The last long run of the random tests** was on 2027-01-01, the third one of that day, with 4,064 runs of 582 tests. It found no mistake in the engine. The next one comes after a few more merges.

**Order,** agreed with Kuba on 2027-01-01, for a week with a limited number of tokens:

1. What's running now.
2. Why Q72, Q21 and Q62 of TPC-DS [got slower](benchmarks-large.md#what-has-changed-since). For Q72, it's probably one of three changes to joins with two inequalities: `5d5659ef`, `7b7c718c` or `51269660`. It also shows with a single core, so it doesn't need the large machine. Grouping on many cores does, and comes when it runs the next time.
3. [The interactive mode](#step-15-an-interactive-mode). The Homebrew tap is done, and only has to be tried on a Mac. After that, remembering how a PostgreSQL server lets us in, which Kuba agreed to (without any password or key, and never with less encryption than the URL asks for).
4. Four small changes that Kuba agreed to: there's no type `JSONB` anymore, and none of the eight functions with `jsonb_`, and the error says to write `json`. The same name twice in a subquery is an error, `COPY` waits for the disk if it replaces a file, and a limit for the disk with `--spill`.
5. What's left for [spilling](workdocs/spilling.md#whats-left-to-do), and a benchmark with data that's larger than memory. Kuba leaves out the full benchmark on this machine.
6. The type `FLOAT[768]`, and then a type for UUIDs.
7. If tokens permit: what makes us faster than DuckDB. (Kuba) [Where the time goes](research/20261230-where-the-time-goes.md) says how much each operator takes, but not why ours take less. So for about ten queries (the largest leads, typical ones, and some where we're hardly faster), switch off our optimizations one by one, and see what each brings. Then compare what's left per row: decompressing, decoding, filtering, hashing and adding up. The result is a note with a short answer for each query, and ideas for what we could still gain.
8. After the limit is reset on January 7: reading a pipe without keeping it in memory, `VARIANT` columns of Parquet files as JSON (Kuba), and the experiments: step 8, all filters in one kernel, and the approach of the FNV project.

**At most two agents at a time, and a new one for each piece of work.** Nothing new starts once about 85% of the week's tokens are used, because Kuba wants to keep 10% for other things. Kuba says now and then how many are used.

**Steps 1 to 5, 7, 9 to 12 and 14 are done:** the features that were missing for everyday queries, all types, files in and out, long runs of random tests, and [extensions](architecture/extensions.md), with [PostgreSQL](architecture/postgresql.md) and [Vortex](architecture/vortex.md) as the first ones. What's left of them is rare, and in the [small fixes](workdocs/small-fixes.md) and the notes about [dates](research/20261228-dates-and-times.md), [joins](research/20261228-joins-and-subqueries.md) and [many files](workdocs/more-files.md). Not there yet: `to_char` for numbers and intervals, formats and time zones from a column, `TIMETZ`, `json_structure` and `json_tree`, quantiles in sliding frames, lists of large decimals, and sums of lists beyond 64 bits. Three scripts look for more:

- **`scripts/semantics/differences.py`** asks all four engines 51,000 questions, and finds where all others agree and we do something else.
- **`scripts/growth.py`** finds queries that get far slower with more data.
- **`scripts/on_disk.py`** compares all queries with some of their tables on disk to those in memory.

### Step 6: A full benchmark

On the new machine, DuckDB and DataFusion have to be measured again first, which takes over an hour. These points are left for it:

- How fast is `array_agg(DISTINCT x)`? The queries are in `local/experiments/lists/distinct.sql`.
- Does counting the reader's memory cost speed? Compare with `427fb42f`, mainly for texts, many columns, very short queries, zstd and lists.
- Did joins or `CASE` get slower because of subqueries over long lists, `LEFT JOIN`s with a condition about one side, and `CASE` with many `WHEN`s?
- Should every `CASE` between texts that are put together become a single text? In [eight queries](research/20261228-generating-code.md#other-functions), that took 4 to 72% less time. Today it's only done if something in the text can fail. It's one condition in `Expr::choice` in `plan/choice.rs`.
- On 32 cores: [what got slower](benchmarks-large.md#what-has-changed-since) and isn't explained yet, which are mainly Q21, Q62 and Q72 of TPC-DS, and opening many files.

### Step 8: Two experiments with stored results

They're [described here](workdocs/stored-results.md): passing them on without storing them, and possibly kernels that work directly on rows. `UNION ALL` over joins, `INTERSECT` and `EXCEPT` are the test cases, because we're slower than DuckDB there.

### Step 13: Faster and larger

Where our lead comes from, and what's left, is [measured](research/20261230-where-the-time-goes.md). Done are queries that find few rows, opening many files, gzip, [several threads for a large file with zstd](architecture/reading-files.md#one-large-frame-of-zstd), reading arrays in JSON only once, subqueries over `unnest(a)` without a join, and grouping before joins. Reading a table only once for several subqueries is [designed and left out](workdocs/similar-subqueries.md) for now: it would save 2.4% in TPC-DS, although single queries get three to five times as fast. Running independent parts of a statement at the same time was [tried and left out](workdocs/independent-parts.md#what-the-trial-has-shown): it saved 7.8% in TPC-DS, and 2.4% with ten times as much data. Left are:

- **[Spill to disk](workdocs/spilling.md)** with `--spill <folder>`: groups, sorted rows, inner, left and full joins, `EXISTS`, `IN`, window functions with `PARTITION BY`, medians, `string_agg` and `array_agg` are done. So are [results between the parts of a statement](workdocs/spilling.md#results-between-parts), printed results, temporary tables, and windows without `PARTITION BY`, as far as they only need rows nearby. With 100 MB at scale factor 5, two of 99 queries of TPC-DS fail, and 31 in DuckDB. Joins on disk also stop at far too many pairs. What's left are measurements next to DuckDB, notes, and a benchmark on data that's larger than memory, such as the New York taxi dataset.
- **[Working with dictionary codes instead of values](research/20261231-dictionary-codes.md)** is done for Parquet: joins look up each entry only once (3 to 3.5% less CPU time for TPC-DS), and groups by code take up to 43% less in ClickBench, and 34% in TPC-H Q1. It's also done for Vortex. Conditions by code would hardly bring anything, and counting codes for a sum isn't faster.
- **Grouping many different values on many cores:** from 16 to 32, it hardly gets faster, because [each access to memory takes three times as long](workdocs/many-cores-profile.md#counters-on-32-cores-2026-12-29). So less data has to be moved: smaller rows in partitions, whole cache lines that are written without reading them, and fewer passes.
- **[Arrays with a fixed length](workdocs/fixed-arrays.md#the-state-of-step-3),** such as `FLOAT[768]`. (Kuba) Distances between vectors are fast by now, and only the type is left. A draft that was never compiled is the parked commit `bf887e96`.
- **All filters in one kernel.** Try whether that helps.
- **The approach of the [FNV project](research/20261228-generating-code.md#lessons-from-the-fnv-project)** for a kernel that waits for its own results, once profiling shows which one.
- **Kernels for runs of codes, and for picking the rows that are left after a filter.** They're loops in Rust today, which take 14% of the CPU time of TPC-DS and 25% of ClickBench Q4. Worth it if TPC-DS takes at least 5% less. Unpacking values and using them in the same loop is [off the table](research/20261228-generating-code.md#which-share-unpacking-takes): in 214 of 277 queries, all unpacking takes less than 10%. (Kuba's rule)

### Step 15: An interactive mode

The [design](workdocs/interactive.md) is written. As in DuckDB and DataFusion, once everything else here is done. (Kuba, 2026-12-30) `asmsql` without any statement starts it, instead of showing the usage.

- **Everything lasts for the session:** views, temporary tables, attached databases and their connections, generated code, and the footers of files, as long as these haven't changed. So macros and `SHOW TABLES` make sense then.
- **Editing:** a history, statements over several lines until the `;`, and the tab key for names of files, columns and functions. Ctrl-C stops the query, and not the program.
- **Results are aligned tables,** with types, the number of rows and the time, and only the first and last rows of long ones. Single calls do that as well if their output goes to a terminal. In files and pipes, it's still tabs. (Kuba)
- `init.sql` runs once at the start.

### Later, without an order

- On the M4: why sorting data that's already in order [got slower](benchmarks-m4.md#in-short), the groups that [weren't measured on 2026-12-30](benchmarks-m4.md#what-was-measured), and the [limits for joins and groups](research/20261228-joins-and-subqueries.md#limits-to-measure-on-the-m4) that come from Graviton5 or are guesses. Also the best size of the parts when sorting, and for zstd, [how far ahead to fetch copies](research/20261228-reading-files.md), and from which window on.

**The history was rewritten on 2026-12-30,** because three papers had to be removed. So all commits from before have other IDs now. `local/rewrite-20261230/ids.tsv` has the old and the new ones, and there is a backup on the remote machine.

**Parked commits,** which nobody may abandon: `bf887e96` (a draft of the type `FLOAT[768]`), `bbd5c6a8` (counters that say what each thread does and when, for measuring), `e3260aa1` (when each part of a statement could start, and how many threads are busy, also for measuring), `dd215d18` (the trial of running up to three parts at the same time), `bf51a125` (which kernel or function each thread spends its time in, for measuring), `3ddf7254` (how long each scan spends on each column, for measuring), `b74b4d57` (reading stored results in batches, for step 8), `60f8744c` (moving conditions into queries that are used several times), and `5f3a4afd` ([larger tables for groups](research/20261228-grouping-and-sorting.md#larger-tables-if-all-groups-fit), which made our benchmark slower).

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
  src/sort/              kernels for sorting
  src/*.rs               kernels for joins and windows
  tests/                 random pipelines and kernels, compared with simple versions

crates/kernels/        generated code that several crates need, and what's around it. Knows nothing about queries
  src/generate/          kernels for Parquet, CSV and JSON, Snappy, zstd and gzip, and how texts and lists are stored
  src/cached.rs          each of them once, for all queries and threads
crates/extension/      what the engine and extensions have in common: types, conditions, files, memory, kernels
crates/postgres/       tables of PostgreSQL: the protocol, rows, conditions and groups
crates/parquet/        Parquet files
crates/lines/          CSV and JSON files
crates/vortex/         Vortex files, which only `crates/cli/src/main.rs` names, as for Parquet

crates/runtime/        everything around generated code: files, threads, memory
  src/lib.rs             `Engine`: tables, options, and running a query
  src/program.rs         runs the parts of a statement that the planner asks for
  src/schedule.rs        IO tasks, worker threads, cancelling
  src/s3/                files on S3
  src/groups.rs, joins/, sort/, recursion.rs, rows.rs, totals.rs   running each kind of query
  src/reader.rs          how files of all formats are read. `formats/tiny.rs` is an example, and `from_file.rs` is between readers and queries
  src/file_table.rs      tables made of files, for all formats. `skipping.rs` says which pieces are needed, and `file_columns.rs` has the columns from their names
  src/limit.rs           the memory limit of a query
  tests/queries/         whole queries against DuckDB. `by_hand/` is the suite on realistic data, as plain `.sql` files
  tests/broken/          broken Parquet files

crates/random/         random numbers and other helpers for the tests of all crates. `RANDOM_SEED` changes the numbers
crates/cli/            the `asmsql` tool, and the benchmarks in `benches/`
scripts/               tests, benchmarks, comparing engines and versions, and setting up a machine
docs/                  see AGENTS.md. How to test, measure and set up a machine is in `development.md`
local/                 data, tools and experiments, not checked in
```
