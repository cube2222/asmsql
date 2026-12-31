# Current status

Only the action plan, and where things are in the code. The main agent keeps both current, and removes what's done.

## Action plan

**Everything up to and including step 13 can go ahead without waiting for Kuba,** who agreed to that on 2026-12-28 and is mostly hands-off for a while. That also holds after a compaction, and in a new session:

- **Steps 10 to 13 need a design each,** as always. The main agent writes it as a workdoc and then goes ahead, without waiting for an approval.
- **Where engines disagree,** check PostgreSQL, DuckDB and DataFusion, and pick the most reasonable.
- **Every choice that Kuba would normally have been asked about** goes to [choices to review](workdocs/choices-to-review.md), so that Kuba can look at them at any time.
- **What goes against one of Kuba's [decisions](clarifications.md) waits,** and is listed there, too.
- **Experiments without a clear gain stay out of `main`,** as a parked commit.
- **Finished work is merged and pushed to `main`** along the way, as in the lifecycle in [AGENTS.md](../AGENTS.md).
- **Not possible from here:** writing to real S3, and anything on the M4. Build it, test it against the fake S3 server, and note what's left to measure. Reading from real S3 [works since 2026-12-30](development.md#machines), but each request costs money, so only measure what's needed.

The machine has 8 cores and 32 GB since 2026-12-28.

**Running now:** `ATTACH` and the interface for [sources](workdocs/extensions.md) (step 14), queries over [PostgreSQL](workdocs/postgresql.md) through it, and leaving out rows in [Vortex](workdocs/vortex.md) files. Next to it: queries that need more memory with [everything on disk](workdocs/spilling.md) than without, and then results between the parts of a statement.

**Features come first again.** (Kuba, 2026-12-29) What failed or was far too slow in Kuba's benchmark on 32 cores, with TPC-H and TPC-DS at scale factor 100, is done. What's left of it is only about speed, and waits for step 13. The run with `41163dcf` was on 2026-12-29, and nothing fails anymore.

- **TPC-H Q21 took over 120 s,** which is fixed. Joins copied a list with a number for each stored key, again for each batch of rows.
- **TPC-H Q1 failed, and Q11 from scale factor 5 on,** because decimals only had 64 bits. Sums and everything that's calculated from them have up to 38 digits now.
- **`scripts/growth.py`** compares scale factor 1 and 5, and finds nothing else in TPC-H and TPC-DS that fails or gets far too slow.
- **TPC-DS Q95 took 6.2 s,** and 0.55 in DuckDB. That was the same mistake as in Q21. Now it's 0.36 s, and Q21 0.67 s, both faster than all others.
- **Slower than the fastest other engine, on 32 cores,** in ms. How each of them uses the cores is in [benchmarks-large.md](benchmarks-large.md).

  | | DuckDB | DataFusion | ClickHouse | Ours | Why |
  |---|---|---|---|---|---|
  | ClickBench Q18 | 210 | 298 | 15 | 81 | All groups were made, although only 10 are needed. Now rows of others are [skipped](architecture/grouping-and-sorting.md), also for `GROUP BY day ORDER BY day DESC LIMIT 7` |
  | TPC-DS Q87 | 502 | 515 | 745 | 1,600 | The result of a grouping was grouped again, and both used the same hashes. Fixed |
  | TPC-DS Q76 | 503 | 431 | 303 | 554 | All threads took a lock for each batch, to look up a kernel. Fixed |
  | ClickBench Q5 and Q16 | 82, 107 | 119, 139 | 27, 38 | 40, 41 | From 16 cores on, more of them hardly help. No lock is in the way: writing rows to partitions just [takes longer](workdocs/many-cores-profile.md), probably because of the memory. Small pages aren't the reason: on this machine, 474 of 477 MB of a grouping are in pages of 2 MB already. Since `41163dcf`, groups take much less memory, which makes both 9% faster. What's left is in step 13 |
  | TPC-DS Q59 | 537 | 1,291 | 503 | 637 | If joins formed a cycle, a key was left out and only compared at the end. Fixed |
  | ClickBench Q40 | 96 | 106 | 31 | 39 | Only 4 row groups are read, and each of them by a single thread. That goes for all selective queries, so several threads share a row group now. On 8 cores, it takes half the time |
- **Slower than on 2026-12-28, on 32 cores,** with `41163dcf` instead of `13832b0b`. What versions in between showed on 8 cores, on 2026-12-30:

  | | On 32 cores | On 8 cores | Why |
  |---|---|---|---|
  | ClickBench Q32 | 65% longer | 5% | The small pieces of partitions in `41163dcf`. Fixed since. Whether that's all of it on 32 cores is open |
  | ClickBench Q5 and Q16 | 11, 14% | 4 to 6% | The same |
  | TPC-DS Q72 | 29% | 1 to 2% at scale factor 10, on one core | Not known. It's not another plan, and not how row groups are handed out |
  | TPC-DS Q11 | 16% | 1 to 2% at scale factor 10, on one core | Not known |
  | Join Order Benchmark | 7% | 4%, but not in CPU time | Since threads can share a row group (`6481787f`), those with nothing to do waited until the end of each step. That was about 1.4%, and is fixed. Starting the program takes 0.3 to 0.5 ms longer, because it has grown. For the rest, there's no single cause |
- **To measure the next time that the large machine runs:** Q72 and Q11 at scale factor 100, in turns with `13832b0b`, `76afffce`, `08f2ed4c`, `6481787f`, `e84cca5e`, `41163dcf` and `235fdd31`. These programs are in `local/experiments/large-machine/`, built for Graviton5. If one of them stands out, then `PERF=1 scripts/scaling.py` for that one and the one before.
- **Nothing fails in TPC-DS and the Join Order Benchmark.** All times are in [benchmarks-large.md](benchmarks-large.md).

**Next, in this order:**

1. **The whole suite** passed on 2026-12-31, with 1,404 tests, after full joins on disk, the common rules for several files, and tables without files. It runs again every few merges, with `ALONE=1 scripts/heavy.sh scripts/test.sh`.
2. **The three open pieces** are done: subqueries over long lists, `LEFT JOIN`s with a condition about one side, and `CASE` with many `WHEN`s.
3. **[Small fixes](workdocs/small-fixes.md):** the twelve confirmed ones are done. What's left is rare, or needs a design first.
4. **One more long run of all random tests** is done, on `6adebb18`. It found two valid queries that failed, which are fixed, and no wrong results. What the tests never try is in the [small fixes](workdocs/small-fixes.md).
5. **`Text` is `Bytes` now,** the 16 bytes for a string, a list or JSON. The tests for three older fixes are a part of step 4: `0996ebf5` (constants in registers), `72664cac` (casting text to decimals) and `d940a126` (conditions with text functions over several tables).
6. **A full benchmark.** On the new machine, DuckDB and DataFusion have to be measured again first, which takes over an hour. These points are left for it:
   - How fast is `array_agg(DISTINCT x)`? The queries are in `local/experiments/lists/distinct.sql`.
   - Does counting the reader's memory cost speed? Compare with `427fb42f`, mainly for texts, many columns, very short queries, zstd and lists.
   - Did joins or `CASE` get slower because of step 2?
   - Should every `CASE` between texts that are put together become a single text? In [eight queries](research/20261228-generating-code.md#other-functions), that took 4 to 72% less time. Today it's only done if something in the text can fail. It's one condition in `Expr::choice` in `plan/choice.rs`.
7. **SQLStorm** with 1,000 random queries is done, on 2026-12-30. No result was wrong, and we're about 3.7 times as fast as DuckDB on average, though other jobs ran meanwhile. Only we have a result for 53, mostly because DuckDB runs out of memory. In 23, only DuckDB has one. It found a query that sometimes hangs, because groups before and after a join used the same hashes, and joins `ON x IN (SELECT ...)` about the other table, which needed far too much memory. Both are fixed. What's left is in the [small fixes](workdocs/small-fixes.md).
8. **[Two experiments with stored results](workdocs/stored-results.md):** passing them on without storing them, and possibly kernels that work directly on rows. `UNION ALL` over joins, `INTERSECT` and `EXCEPT` are the test cases, because we're slower than DuckDB there.
9. **Calculated patterns** are done: every `LIKE`, and regular expressions with `~`, `regexp_matches`, `regexp_extract` and `regexp_replace`. Later, maybe: [searching for many patterns at the same time](research/20261228-generating-code.md#patterns-that-are-calculated), for joins such as `s LIKE '%' || name || '%'` with thousands of names.

**After that, breadth comes first.** (Kuba, 2026-12-28) Of 33 common features that Claude tried, 32 don't work yet. Each step gets a design first.

10. **The gaps for everyday queries:**
    - Dates and times are done: functions, time zones, formats, `TIME` and `TIME_NS`, and intervals that keep their months, days and hours. Left out are `to_char` for numbers and intervals, some of PostgreSQL's formats (`BC`, `RM`, `TZ`), formats and time zones from a column, and `TIMETZ`. More is in the [notes](research/20261228-dates-and-times.md).
    - Aggregates are done: `arg_max`, `first`, `bool_and`, quantiles, `mode`, `corr`, bits and approximate counts, and "the latest row for each customer" with `row_number() = 1` or `DISTINCT ON` is a grouping now. Rare ones are left, such as `histogram`, `skewness`, `approx_top_k`, and quantiles in sliding frames.
    - Conveniences are done: names from the same `SELECT`, `SELECT * EXCLUDE`, `COLUMNS`, `GROUP BY ALL`, `generate_series`, `filename`, several statements in one call, views, `DESCRIBE`, and `EXPLAIN` in words.
    - Joins by time are done: as-of joins, periods that overlap, and totals for each point in time, such as how many sessions were active in each minute. All of them also work by text. In our measurements, most took between a quarter and a fiftieth of DuckDB's CPU time. They're in our benchmark as `periods`. What's left is in the [notes on joins](research/20261228-joins-and-subqueries.md).
    - JSON is done: `unnest` for arrays, paths with wildcards and conditions, making and changing JSON, whole rows, `ARRAY(SELECT ...)`, and what people from PostgreSQL write, such as `jsonb_to_recordset`, `jsonb_set` and `@>`. Left are `json_structure` and `json_tree`. All of it has generated code, except for a few rare cases.
    - A second round is done: `SUMMARIZE`, `USING SAMPLE`, `max(x, 3)`, `LIKE ANY`, `GLOB`, `WITH TIES`, `POSITIONAL JOIN`, `format`, `histogram` and other rare aggregates, `median` and `count(DISTINCT x)` over sliding frames, and temporary tables within one call. (Kuba, 2026-12-30)
11. **The missing types** are done: unsigned and small integers, large decimals, `STRUCT`, `MAP`, and [functions over lists](workdocs/list-functions.md), also with functions in them, such as `list_transform`. (Kuba) Left are lists of large decimals, sums of lists beyond 64 bits, and rare ones.

    **`BLOB` is done,** also for bytes with a fixed length in Parquet. What it does is in the [note on semantics](sql-semantics.md#bytes). PostgreSQL and Vortex get it with their next steps.

    **Then look for more differences where all other engines agree, and we do something else,** and fix them. (Kuba) `scripts/semantics/differences.py` asks all four engines 51,000 questions: functions, operators, casts and aggregates with values at their limits, all kinds of clauses, and random queries. It found over 1,200 differences, and all of them are fixed. It also says why where we differ on purpose. Then 199 queries as people really write them, of which 15 failed. They all work now, and are a test: `tests/queries/typical/`. So do 233 more from other areas, also with names from other databases, such as `nvl` and `dateadd`.
12. **Files in and out:**
    - `COPY TO` is done: Parquet, CSV and JSON, on all cores and with generated code, a folder for each value of a column, zstd and gzip, a page index and Bloom filters, and S3. How it works is in [writing files](architecture/writing-files.md), and what's left to measure on real S3 is in the [notes](research/20261229-writing-files.md).
    - [More kinds of files](workdocs/more-files.md): folders such as `year=2024/` and compressed CSV and JSON work. So do JSON files with one large array, or with objects over several lines. Queries over many files start with the first ones, so a `LIMIT` over 10,000 files on S3 takes 64 ms instead of 963. `read_csv` and the like have options, such as other delimiters, and pipes and `/dev/stdin` can be read. So can files with different columns, with `union_by_name`, and files from `https://`. **That's all of this step.** What's left out is in the notes on more kinds of files. (Kuba)
13. **Faster and larger.** What's being built now gets finished first. Then [extensions](#extensions) (step 14) come before the rest of this list:
    - **Where our lead comes from, and what's left,** is [measured](research/20261230-where-the-time-goes.md), as Kuba had asked for. We're faster because we do less work for each row, not because we use more cores. With little data, half of our time has at most one busy thread. Closing files and parsing a list of other names for functions took 14 to 19% of the time on the clock. The names are fixed, together with three lists that only text functions need: TPC-H takes 9% less time at scale factor 1, and TPC-DS 8%. Files also [give their memory back](research/20261228-reading-files.md#who-unmaps-a-file) while a query runs now, and no longer at the end. That's 1 to 8% of the time in whole benchmarks, and up to half of the memory.
    - Reading each array in JSON only once is done for `unnest` and everything that becomes one: three fields of each item take 100 ms instead of 150, and 552 in DuckDB. So is generated code for conditions in paths, such as `$[*] ? (@.price > 990)`: 45 ms instead of 713. The same goes for changing values: `jsonb_set` takes 45 ms instead of 361, and 158 in DuckDB.
    - Queries that find few rows are done: Bloom filters, dictionaries and the page index leave out what nobody needs, and several threads share a row group if others have nothing to do. How it works is in [reading files](architecture/reading-files.md), and what's left is in the [notes](research/20261228-reading-files.md), such as passing on decompressed pages for files from DuckDB.
    - Opening many local files is done: 100 Parquet files take 3 ms instead of 11.5 before a query starts, and 1,000 take 14 instead of 98. It isn't measured on 32 cores yet.
    - **Grouping many different values on many cores:** from 16 to 32, it hardly gets faster, because [each access to memory takes three times as long](workdocs/many-cores-profile.md#counters-on-32-cores-2026-12-29). So less data has to be moved: smaller rows in partitions, whole cache lines that are written without reading them, and fewer passes.
    - Run independent parts of a statement at the same time. That would save about 12% in TPC-DS, 6% with ten times as much data, and nothing in TPC-H and the Join Order Benchmark. The planner can already hand out several, but `run_program` in `runtime/src/program.rs` runs one after the other. The same scheduler could store larger tables of a join at the same time, which would save up to 6%.
    - Use the approach of the [FNV project](research/20261228-generating-code.md#lessons-from-the-fnv-project) on a kernel that waits for its own results, once profiling shows which one.
    - Read a table only once for several subqueries.
    - gzip is done: with kernels, and with several threads for one large file. The kernels take about half the CPU time, and with 8 threads for one CSV file with 773 MB, it's 120 ms instead of 391 on top of that. Files with zstd that only have a single frame still have one thread for decompressing.
    - Subqueries over `unnest(a)` as functions of the list, such as `ARRAY(SELECT x + 1 FROM unnest(a) AS u(x))`. They're 4 to 10 times as fast as in DuckDB, but `list_transform` takes a tenth of that with short lists.
    - Grouping before joins that multiply rows is done, for `count`, `sum`, `avg` and all aggregates where repeated rows make no difference. How it works is in [joins and subqueries](architecture/joins-and-subqueries.md).
    - **Working with dictionary codes instead of values,** once dictionaries are a part of the engine: conditions on codes, and sums that count how often each code comes. Both leave out work. (Kuba, 2026-12-31: "great regardless, and we should likely do them")
    - **An experiment, after the extensions: does it pay off to unpack values and use them in the same loop?** Only if many queries get 10 to 20% faster, because it adds a lot of complexity. One or two queries aren't enough. (Kuba, 2026-12-31) Plain numbers are already used right where they are in the page, and for most other columns, decompressing takes the most time. We expect 2 to 5%.
      1. Measure which share of the CPU time the kernels for unpacking take, in all queries of our benchmarks. Merging can't save more than that and a bit of storing and loading. If it's below 10% in most queries, that's the end of it.
      2. Only otherwise, write a few loops by hand, for the packed columns of TPC-H Q1 and Q6. The numbers go into the [notes](research/20261228-generating-code.md) either way.
    - Arrays with a fixed length, such as `FLOAT[768]`, and distances between them, as for embeddings. (Kuba)
    - Try to merge all filters into one kernel.
    - [Spill to disk](workdocs/spilling.md) with `--spill <folder>`: groups, sorted rows, inner, left and full joins, `EXISTS` and `IN` are done. `scripts/on_disk.py` compares all queries with some of their tables on disk to those in memory, and none of the 234 in the Join Order Benchmark, TPC-DS and TPC-H differs. 30M groups take 1.2 s with 125 MB of memory, where DuckDB fails and DataFusion takes 4.2. Sorting 30M rows into a file takes 1.7 s with 250 MB, and 3.5 in DuckDB. 30M items with their orders take 363 ms with 250 MB, and 1,197 in DuckDB. Next are [results between the parts of a statement](workdocs/spilling.md#results-between-parts), and window functions. Then benchmark on data that's larger than memory, such as the New York taxi dataset.

<a id="extensions"></a>
14. **Extensions,** which are [compiled in](clarifications.md#extensions). (Kuba, 2026-12-30) What others do is in the [notes](research/20261230-extensions.md).
    1. **[A design for the interface](workdocs/extensions.md)** is written, and Kuba agreed to it on 2026-12-30. It's tried on paper with PostgreSQL and Vortex. It has two levels, for sources and for file formats. The test for it: the engine still compiles and runs without Parquet, by leaving out one line in `main`.
    2. **Everything has its new name:** `Text` is `Bytes`, because that becomes a part of the interface, and the program is `asmsql` everywhere in the code, the scripts and the docs.
    3. **Move Parquet, CSV and JSON behind the interface,** in the steps that are in the [design](workdocs/extensions.md#steps). All of them are read in the same way now, and `runtime/src/formats/tiny.rs` is the example of a whole format. It only uses the crate `extension`, and others give the engine a format with `Engine::with_format`. Taking Parquet, CSV and JSON apart as crates comes after PostgreSQL and Vortex. (Kuba agreed on 2026-12-30 how dictionaries should work. Grouping and joining by their codes waits until the extensions are done.)
    4. **PostgreSQL as the first extension:** passing on filters, asking for only the keys that a join needs, and reading over several connections in the same snapshot. The [design](workdocs/postgresql.md) is done, with [measurements](research/20261230-postgresql.md). It adds seven things to the interface, which are listed there.
    5. **[Vortex](https://docs.vortex.dev/specs/file-format) as the second one,** with kernels of its own, to see whether the interface really fits both. (Kuba) The [design](workdocs/vortex.md) is done, with [measurements](research/20261230-vortex.md). Over the first version of Parquet, others with Vortex are faster than we are in 10 of 23 queries, and over the second one in 5, all about texts. The first four [steps](workdocs/vortex.md#steps) are done: `crates/vortex` reads all encodings, numbers with kernels, leaves out rows that can't match, and is safe with broken files. Queries can read them since 2026-12-31, as a format from outside, but nothing saves work there yet: leaving out rows, conditions, and opening each dictionary only once come next. Then it's measured.

15. **An interactive mode,** as in DuckDB and DataFusion, once everything else here is done. (Kuba, 2026-12-30) `asmsql` without any statement starts it, instead of showing the usage.
    - **Everything lasts for the session:** views, temporary tables, attached databases and their connections, generated code, and the footers of files, as long as these haven't changed. So macros and `SHOW TABLES` make sense then.
    - **Editing:** a history, statements over several lines until the `;`, and the tab key for names of files, columns and functions. Ctrl-C stops the query, and not the program.
    - **Results are aligned tables,** with types, the number of rows and the time, and only the first and last rows of long ones. Single calls do that as well if their output goes to a terminal. In files and pipes, it's still tabs. (Kuba)
    - `init.sql` runs once at the start.

**Later, without an order:**

- On the M4: why sorting data that's already in order [got slower](benchmarks-m4.md#in-short), the groups that [weren't measured on 2026-12-30](benchmarks-m4.md#what-was-measured), and the [limits for joins and groups](research/20261228-joins-and-subqueries.md#limits-to-measure-on-the-m4) that come from Graviton5 or are guesses. Also the best size of the parts when sorting.

**The history was rewritten on 2026-12-30,** because three papers had to be removed. So all commits from before have other IDs now. `local/rewrite-20261230/ids.tsv` has the old and the new ones, and there is a backup on the remote machine.

**Parked commits,** which nobody may abandon: `bbd5c6a8` (counters that say what each thread does and when, for measuring), `b74b4d57` (reading stored results in batches, for step 8), `60f8744c` (moving conditions into queries that are used several times), and `5f3a4afd` ([larger tables for groups](research/20261228-grouping-and-sorting.md#larger-tables-if-all-groups-fit), which made our benchmark slower).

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

crates/extension/      what the engine and extensions have in common: types, conditions, files, memory, kernels
crates/postgres/       the protocol of PostgreSQL. No query uses it yet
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

crates/random/         random numbers for the tests of all crates, which `RANDOM_SEED` changes
crates/cli/            the `asmsql` tool, and the benchmarks in `benches/`
scripts/               tests, benchmarks, comparing engines and versions, and setting up a machine
docs/                  see AGENTS.md. How to test, measure and set up a machine is in `development.md`
local/                 data, tools and experiments, not checked in
```
