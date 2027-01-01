# Current status

Only the action plan, and where things are in the code. The main agent keeps both current, and removes what's done.

## Action plan

**Everything up to and including step 13 can go ahead without waiting for Kuba,** who agreed to that on 2026-12-28 and is mostly hands-off for a while. Step 14 comes before the rest of step 13, so it's included, and its design has been approved. That also holds after a compaction, and in a new session:

- **Each larger step needs a design,** as always. The main agent writes it as a workdoc and then goes ahead, without waiting for an approval.
- **Where engines disagree,** check PostgreSQL, DuckDB and DataFusion, and pick the most reasonable. If all three agree, do the same.
- **Every choice that Kuba would normally have been asked about** goes to [choices to review](workdocs/choices-to-review.md), so that Kuba can look at them at any time.
- **What goes against one of Kuba's [decisions](clarifications.md) waits,** and is listed there, too.
- **Experiments without a clear gain stay out of `main`,** as a parked commit.
- **Finished work is merged and pushed to `main`** along the way, as in the lifecycle in [AGENTS.md](../AGENTS.md). Nothing that changes how queries run gets there without the whole suite.
- **Not possible from here:** writing to real S3, and anything on the M4. Build it, test it against the fake S3 server, and note what's left to measure. Reading from real S3 [works](development.md#machines), but each request costs money, so only measure what's needed.

**Running now:** whether groups or rows come faster from [PostgreSQL](workdocs/postgresql.md), and its part of `postgres_query`. Parquet, CSV and JSON as [crates of their own](workdocs/extensions.md), of which only moving the readers is left (both step 14). What's still missing [on disk](workdocs/spilling.md): texts of groups, temporary tables, and windows without `PARTITION BY`. A [filter that removes nothing](workdocs/small-fixes.md) and makes common dashboards up to three times as slow, and two casts that aren't protected by a condition. And arrays with a fixed length, such as `FLOAT[768]` (step 13).

**The whole suite** ran on 2027-01-01, after window functions on disk and the fix for a `FULL JOIN`. 1,492 tests passed, and two failed that are only wrong themselves: `blobs::the_same_as_for_texts` compares rows without an order, and `spilling::texts_of_joined_rows_that_do_not_fit` has a memory limit that's too small. They're being corrected.

**The last long run of the random tests** was on 2027-01-01, with 5,171 runs. It found a wrong result (the `FULL JOIN`) and two casts that fail although a condition protects them, which are being fixed. The next one comes after a few more merges.

**Order:** [step 14](#extensions), then the rest of step 13, then steps 6 and 8, and step 15 at the end.

**Steps 1 to 5, 7 and 9 to 12 are done:** the features that were missing for everyday queries, all types, files in and out, and long runs of random tests. What's left of them is rare, and in the [small fixes](workdocs/small-fixes.md) and the notes about [dates](research/20261228-dates-and-times.md), [joins](research/20261228-joins-and-subqueries.md) and [many files](workdocs/more-files.md). Not there yet: `to_char` for numbers and intervals, formats and time zones from a column, `TIMETZ`, `json_structure` and `json_tree`, quantiles in sliding frames, lists of large decimals, and sums of lists beyond 64 bits. Three scripts look for more:

- **`scripts/semantics/differences.py`** asks all four engines 51,000 questions, and finds where all others agree and we do something else.
- **`scripts/growth.py`** finds queries that get far slower with more data.
- **`scripts/on_disk.py`** compares all queries with some of their tables on disk to those in memory.

### Step 6: A full benchmark

On the new machine, DuckDB and DataFusion have to be measured again first, which takes over an hour. These points are left for it:

- How fast is `array_agg(DISTINCT x)`? The queries are in `local/experiments/lists/distinct.sql`.
- Does counting the reader's memory cost speed? Compare with `427fb42f`, mainly for texts, many columns, very short queries, zstd and lists.
- Did joins or `CASE` get slower because of subqueries over long lists, `LEFT JOIN`s with a condition about one side, and `CASE` with many `WHEN`s?
- Should every `CASE` between texts that are put together become a single text? In [eight queries](research/20261228-generating-code.md#other-functions), that took 4 to 72% less time. Today it's only done if something in the text can fail. It's one condition in `Expr::choice` in `plan/choice.rs`.
- On 32 cores: [what got slower](benchmarks-large.md#what-has-changed-since) and isn't explained yet, and opening many files.

### Step 8: Two experiments with stored results

They're [described here](workdocs/stored-results.md): passing them on without storing them, and possibly kernels that work directly on rows. `UNION ALL` over joins, `INTERSECT` and `EXCEPT` are the test cases, because we're slower than DuckDB there.

### Step 13: Faster and larger

Where our lead comes from, and what's left, is [measured](research/20261230-where-the-time-goes.md). Done are queries that find few rows, opening many files, gzip, reading arrays in JSON only once, and grouping before joins. Running independent parts of a statement at the same time was [tried and left out](workdocs/independent-parts.md#what-the-trial-has-shown): it saved 7.8% in TPC-DS, and 2.4% with ten times as much data. Left are:

- **[Spill to disk](workdocs/spilling.md)** with `--spill <folder>`: groups, sorted rows, inner, left and full joins, `EXISTS`, `IN`, window functions with `PARTITION BY`, medians, `string_agg` and `array_agg` are done. So are [results between the parts of a statement](workdocs/spilling.md#results-between-parts). With 100 MB at scale factor 5, two of 99 queries of TPC-DS fail, and 31 in DuckDB. Joins on disk also stop at far too many pairs. Next are texts of groups that other groups need, temporary tables, and windows without `PARTITION BY`. Then benchmark on data that's larger than memory, such as the New York taxi dataset.
- **[Working with dictionary codes instead of values](workdocs/dictionary-codes.md)** is done for Parquet: joins look up each entry only once (3 to 3.5% less CPU time for TPC-DS), and groups by code take up to 43% less in ClickBench, and 34% in TPC-H Q1. It's also done for Vortex. Conditions by code would hardly bring anything, and counting codes for a sum isn't faster.
- **Grouping many different values on many cores:** from 16 to 32, it hardly gets faster, because [each access to memory takes three times as long](workdocs/many-cores-profile.md#counters-on-32-cores-2026-12-29). So less data has to be moved: smaller rows in partitions, whole cache lines that are written without reading them, and fewer passes.
- **Read a table only once** for several subqueries.
- **Subqueries over `unnest(a)` as functions of the list,** such as `ARRAY(SELECT x + 1 FROM unnest(a) AS u(x))`. They're 4 to 10 times as fast as in DuckDB, but `list_transform` takes a tenth of that with short lists.
- **[Arrays with a fixed length](workdocs/fixed-arrays.md),** such as `FLOAT[768]`, and distances between them, as for embeddings. (Kuba) We're 12 times as fast as DuckDB already, but still 8 times as slow as the memory allows. First come lists in Vortex files, which are very slow, then distances without copying from Parquet, and then the type.
- **Several threads for zstd files** that only have a single frame.
- **All filters in one kernel.** Try whether that helps.
- **The approach of the [FNV project](research/20261228-generating-code.md#lessons-from-the-fnv-project)** for a kernel that waits for its own results, once profiling shows which one.
- **An experiment: does it pay off to unpack values and use them in the same loop?** Only if many queries get 10 to 20% faster, because it adds a lot of complexity. One or two queries aren't enough. (Kuba, 2026-12-31) First measure which share of the CPU time the kernels for unpacking take, in all queries of our benchmarks. If it's below 10% in most, that's the end of it. Only otherwise, write a few loops by hand, for TPC-H Q1 and Q6. The numbers go into the [notes](research/20261228-generating-code.md) either way.

<a id="extensions"></a>
### Step 14: Extensions

They are [compiled in](clarifications.md#extensions). (Kuba, 2026-12-30) What others do is in the [notes](research/20261230-extensions.md).

1. **[The interface](workdocs/extensions.md)** is done for file formats: all of them are read in the same way, `runtime/src/formats/tiny.rs` is the example of a whole one, and others come from outside with `Engine::with_format`. For sources, there's `ATTACH` with `Engine::with_source`. `~/.config/asmsql/init.sql` runs before each call. Now Parquet, CSV and JSON become crates of their own, in [six steps](workdocs/extensions.md). The test for it: the engine still compiles and runs without Parquet, by leaving out one line in `main`.
2. **[PostgreSQL](workdocs/postgresql.md):** `crates/postgres` reads tables over several connections in the same snapshot, and queries only ask for the rows and columns that they need. Connections are kept between statements, and joins can ask for up to a million keys. The server also makes groups. It never has to calculate anything, because we do that over its groups, such as by month. That also goes for tables of a join. For `ORDER BY ... LIMIT`, it only sends the first rows, with an index if there's one. Next are measuring whether groups or rows are faster (on the same machine, groups take up to 59% longer), and its side of `postgres_query`, whose function is there. [Measurements](research/20261230-postgresql.md)
3. **[Vortex](architecture/vortex.md):** queries only read what can match, with kernels for numbers and texts, and `LIKE '%x%'` searches compressed texts without decoding them. On 8 cores, we're the fastest in all of TPC-H and in 39 of 41 queries of ClickBench, compared with DuckDB and DataFusion over the same files. Joins and groups look up each entry of a dictionary only once, and with that, TPC-DS takes 11% less CPU time than before. [Measurements](research/20261230-vortex.md)

### Step 15: An interactive mode

As in DuckDB and DataFusion, once everything else here is done. (Kuba, 2026-12-30) `asmsql` without any statement starts it, instead of showing the usage.

- **Everything lasts for the session:** views, temporary tables, attached databases and their connections, generated code, and the footers of files, as long as these haven't changed. So macros and `SHOW TABLES` make sense then.
- **Editing:** a history, statements over several lines until the `;`, and the tab key for names of files, columns and functions. Ctrl-C stops the query, and not the program.
- **Results are aligned tables,** with types, the number of rows and the time, and only the first and last rows of long ones. Single calls do that as well if their output goes to a terminal. In files and pipes, it's still tabs. (Kuba)
- `init.sql` runs once at the start.

### Later, without an order

- On the M4: why sorting data that's already in order [got slower](benchmarks-m4.md#in-short), the groups that [weren't measured on 2026-12-30](benchmarks-m4.md#what-was-measured), and the [limits for joins and groups](research/20261228-joins-and-subqueries.md#limits-to-measure-on-the-m4) that come from Graviton5 or are guesses. Also the best size of the parts when sorting.

**The history was rewritten on 2026-12-30,** because three papers had to be removed. So all commits from before have other IDs now. `local/rewrite-20261230/ids.tsv` has the old and the new ones, and there is a backup on the remote machine.

**Parked commits,** which nobody may abandon: `bbd5c6a8` (counters that say what each thread does and when, for measuring), `e3260aa1` (when each part of a statement could start, and how many threads are busy, also for measuring), `dd215d18` (the trial of running up to three parts at the same time), `b74b4d57` (reading stored results in batches, for step 8), `60f8744c` (moving conditions into queries that are used several times), and `5f3a4afd` ([larger tables for groups](research/20261228-grouping-and-sorting.md#larger-tables-if-all-groups-fit), which made our benchmark slower).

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
crates/vortex/         Vortex files, as a format that only `crates/cli/src/main.rs` names

crates/runtime/        everything around generated code: files, threads, memory
  src/lib.rs             `Engine`: tables, options, and running a query
  src/program.rs         runs the parts of a statement that the planner asks for
  src/schedule.rs        IO tasks, worker threads, cancelling
  src/parquet/           reading Parquet files
  src/lines/             reading JSON and CSV files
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
