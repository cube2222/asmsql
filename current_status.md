# Current status

Last updated: 2026-12-28. Keep this file current: update it when the state of the project changes, and remove what no longer applies.

## Right now: the action plan

This is for whoever continues this session, also after a compaction. **We're in the pause since 00:36 on 2026-12-28, and nothing is running.** Don't start anything before Kuba says so. Keep the states up to date, and remove what's done once it's in the notes. All times are in UTC, on 2026-12-25 unless there's another date.

**The order,** as agreed with Kuba at about 12:30:

1. **A settled state:** done at 16:20. All agents had finished, and all 467 tests passed.
2. **The careful benchmarks:** done at 18:45. They're in the [results](research/20261225-benchmark-results.md): faster in 591 of 608 queries, and slower in 14. Kuba asked to compare with a DuckDB that's compiled for the local CPU, which made it 2% faster.
3. **Faster builds:** done and on `main` since 22:25. [Builds take a third of the CPU time](research/20261225-codebase-review.md#as-built), and a full test run takes 14 minutes next to three agents.
4. **[Window functions and `ROLLUP`](research/20261225-windows-and-rollup-plan.md):** done, and both agents are finished. The workspaces `order` and `distinct` are free.
5. **The [slower queries](research/20261225-benchmark-results.md#what-became-of-them):** done, and the agent is finished. The 14 queries take 25% less time together. What's left is mostly for the optimizer. The workspace `joins` is free, but its commits `54e91c44` and `6e4ed402` have to stay.
6. **A careful benchmark on a quiet machine:** done on 2026-12-26. We're [faster in 698 of 714 queries](research/20261225-benchmark-results.md), and slower in 12. On 859 random queries of SQLStorm, we're [3.1 times as fast](research/20261225-benchmark-results.md#on-queries-that-weve-never-seen) as DuckDB, and none of the results is wrong. The [join order](research/20261224-joins-plan.md#is-it-overfitted-to-the-join-order-benchmark) isn't overfitted.
7. **[`string_agg` and small functions](research/20261225-string-agg-plan.md):** done, and the agent is finished. The workspace `json-type` is free.
8. **[The optimizer](research/20261225-optimizer-plan.md):** done since 05:10 on 2026-12-27, and the agent is finished. [How it works](research/20261223-query-optimizer.md#what-exists), and [what it brings](research/20261225-benchmark-results.md#with-all-of-the-optimizers-rules). The workspace `order` is free.
9. **Three agents at the same time,** from 05:32 on 2026-12-27 to 00:35 on 2026-12-28. All of them are finished. Kuba agreed to all three plans. Their shared rules are in `local/agents.md`:
   - **[A Parquet reader that's safe](research/20261226-safe-parquet-plan.md#as-built)** with files that nobody trusts (workspace `distinct`): done since 13:45, with 50,000 more random files. Its agent does the small things below now.
   - **[`WITH RECURSIVE`](research/20261225-recursive-plan.md#as-built)** is done, also without false errors for endless recursions. So is the [memory of the Parquet reader](research/20261226-safe-parquet-plan.md#as-built), which counts towards the limit of a query. Their agent is finished, and the workspace `order` is free.
   - **[Lists](research/20261225-lists-plan.md#as-built) with `array_agg` and `unnest`** (workspace `json-type`): all four steps are on `main`, also lists in Parquet files. Long texts are split between threads as well. `array_agg(DISTINCT x)` returns its values in any order, which Kuba decided on 2026-12-27. Their agent is finished, and the workspace `json-type` is free.
   - **The small things that came up** are done as far as they were planned before the pause: `IS [NOT] DISTINCT FROM`, and errors in text that nobody needs. Their agent is finished.
   - **Not supported yet, and nobody does it so far:** a column with the name `top`, as in `SELECT top, x`, because the parser takes it for SQL Server's `TOP`. (`LIKE` with a calculated pattern, `~` and `!~` are step 11)
   - **Merged in the workspace `json`, but not on `main`, because the whole suite hasn't run on it:** the memory of the Parquet reader, fewer threads if memory is scarce, `array_agg(DISTINCT x)` in any order, and the stored results of DuckDB. Kuba stopped that run at 00:36 while it was still compiling, before the first test. So the next step is `scripts/test.sh` in that workspace, and then pushing it. The agents have tested their own parts.
   - **Pause.** Everything below comes after it.
   - **After the pause, two pieces that somebody has to finish.** (Kuba moved both, 2026-12-28) Both are commits that aren't on `main`, and nobody may abandon them. The scripts for them are in `local/experiments/needed_values` and `local/experiments/one_side`.
     - **A `CASE` with many `WHEN`s,** `e95d3528`. If its text can fail, it takes long to plan, about 11 s for 100 of them. The solution is a single text with a `CASE` for each of its parts (`plan/choice.rs`), which takes 30 ms. Still open: one of 2,000 random queries fails, probably because the test is too strict (`NEEDED_SEED=38 NEEDED_QUERIES=1`), it should only be used where something in the text can fail, and its speed while a query runs isn't measured.
     - **A [slow `LEFT JOIN`](research/20261225-optimizer-plan.md#on-queries-that-weve-never-seen)** whose condition is only about one of its sides, `cae11f3f`, without the commit below it. The condition becomes a part of the key. The 34 tests of joins passed on an older base, and two queries take 0.14 and 0.67 s instead of over 60. Still open: moving it to the newest `main`, its 13 queries in `by_hand/joins_about_one_side.sql`, which have never run, and whether the random joins get to keys that are null, such as in `a.k IS NOT DISTINCT FROM b.k AND a.flag`, where a mistake would silently give wrong rows.
   - **After the pause: a subquery over a long list takes too much memory.** (Kuba agreed to fix it then, 2026-12-28) `(SELECT count(DISTINCT v) FROM unnest(g.l) AS u(v))` takes 228 MB for a list with 5,000 values, and 821 MB for one with 10,000. DuckDB takes 90 MB, also for 40,000. The subquery is joined with its row by the whole list, so the list is copied once for each of its values. The idea is to number the rows instead, and to use that number as the key, which would help with other long texts as well. (Claude) Results are right, and short lists aren't affected.
   - **On hold:** going through `clarifications.md` for details that came from Claude and aren't marked as such. (Kuba stopped it for now, 2026-12-28) Nothing was changed in there.
   - **After the pause:** one long hunt with all random tests on what's merged, with new seeds. Agents only do short ones for their own change since 23:00 on 2026-12-27. `random_different_values` needs up to 3 GB for a single table with 1,000 rows, which nobody has explained yet, so it needs a new process for every few tables.
   - **Next to the hunt, with no agent running:** rename `Text`, the 16 bytes for a string, a list or JSON, to `Bytes`. (Kuba, 2026-12-27) And add tests for three older fixes that have none: `498fd9c493cb` (constants in registers), `426fc2cc383c` (casting text to decimals) and `903423c6e655` (conditions with text functions over several tables). Both were moved to after the pause. (Kuba, 2026-12-28)
   - **After the hunt:** a full benchmark, without SQLStorm. It takes about 15 minutes. It also has to answer three questions that were left for it: how fast `array_agg(DISTINCT x)` is now, whether counting the memory of the Parquet reader costs speed, and whether anything with `CASE` got slower.
   - **After the benchmark, before step 10:** SQLStorm with 1,000 random queries, which takes 30 to 40 minutes on a quiet machine.
     - **Open until then:** in the last run, only our engine had a result for 37 of the 1,000 queries, and we [don't know why](research/20261225-benchmark-results.md#with-all-of-the-optimizers-rules) for 35 of them. DuckDB can be too slow, run out of memory, or reject the query. Of the two that we may read, one is a syntax error in DuckDB, and the other one runs out of memory. The script prints the reasons as totals now. Write them into the benchmark results, and don't call it "only finishes in our engine" before that.
10. **[Two experiments with stored results](research/20261226-stored-results.md#plan-two-experiments),** after the pause: passing them on without storing them, and possibly kernels that work directly on rows. (Kuba, 2026-12-26)
11. **`LIKE` with a pattern that's calculated, and `~` and `!~`,** at the end. (Kuba, 2026-12-28)
    - An example is `path NOT LIKE '%,' || id || ',%'`, which recursions often use to avoid cycles. So far, the pattern has to be a constant.
    - Most matches should still run generated code, which is cached for each pattern, possibly only if the pattern repeats a few times. (Kuba, 2026-12-28) Generating a kernel takes about 50 µs on average. (Claude measured that on the remote machine while it was busy, with `sqlasm --timing`)
    - If only a part of the pattern is calculated, as in the example, nearly every row has another pattern, but all of them have the same shape. So one kernel is generated for the shape while planning, and gets the text to look for as a value. If that text has a `%` or `_` in it, the row goes to a general matcher, and so do patterns that rarely repeat. (Claude's idea, which Kuba agreed to on 2026-12-28)
    - `~` and `!~` match regular expressions, as in PostgreSQL. `regexp_matches` already does the same for constant patterns.

**SQLStorm** (`scripts/sqlstorm.py`) works as a test and benchmark by now. A run needs up to 10 GB of memory, so it needs a quiet machine.

**How to work:**

- **Merging:** make a merge commit of the newest state and the agent's commit (`jj new <newest> <commit> -m "Merge ..."`), resolve, compile, `jj new`, and then run all tests: `RUST_TEST_THREADS=3 MAIN=1 /home/ubuntu/sql-asm-compiler/local/heavy.sh scripts/test.sh`, in the background. With several agents at once, set `CARGO_INCREMENTAL=0`, or the disk fills up. With one or two, don't, because a small change then only takes [a sixth of the CPU time](research/20261225-codebase-review.md#splitting-the-compiler-crate). Look for what one side assumes and the other one changes, and try some queries by hand against DuckDB. Then write the notes and the [log](log.md), and move `main`.
- **Push work through with localized testing, and test batches of it more extensively now and then.** (Kuba, 2026-12-27) Agents pass on what compiles and passes the closest tests, which take about 5 minutes. The main session merges it, runs `by_hand` and doesn't repeat their tests, and pushes. Every few merges, and before the pause, the whole suite runs on everything together, in the background. The long hunt with all random tests and the benchmarks come after the pause. If something comes up, it's fixed on top. Speed isn't measured for each merge, but in the benchmark at the end, unless a change is about speed. (Kuba, 2026-12-28)
  - **The last commit with the whole suite:** `0bed351b`, on 2026-12-27 at 21:45 (632 tests).
- **`main` can be pushed** now and then, after merges that pass all tests. It's a private repository that nobody relies on yet, so there's no need to worry too much. (Kuba)
- **The main folder** should show the newest notes, because Kuba reads them there, and they're loaded from there after a compaction. So after each commit with notes, run `jj -R /home/ubuntu/sql-asm-compiler new <commit>`. No work happens in that folder.
- **Write a short entry into [log.md](log.md)** after each bit that's finished, newest first. (Kuba)
- **Where a choice is open,** check PostgreSQL first, which is the [gold standard](clarifications.md#benchmarks-and-correctness), and DuckDB and DataFusion. `scripts/semantics/compare.py` does that. Then pick what's reasonable, and add it to the list below.
- **Everything large goes through `local/heavy.sh`,** with its full path: builds, tests, benchmarks, and comparisons with other engines. **The machine hung completely at 21:55** because five builds at once had used up its memory, and Kuba had to revive it. So now two jobs run at a time, in order, since 01:24 on 2026-12-26. (Kuba saw that a single one left three cores idle) The main session has a place of its own with `MAIN=1`, which doesn't queue, but waits until only one other job is left. (Until 00:02 on 2026-12-28, it could be a third one, and `earlyoom` stopped a test run because of that) Each gets at most 7 GB, and only starts if 5 GB are free. If less than 2 GB are left on the machine, the youngest one is stopped, with exit code 75. **Benchmarks run alone** if they're started with `flock .../local/benchmark.lock .../local/heavy.sh <command>`, and everybody waits for them, so they should be short. At most four agents at a time, and each one may only have a single job waiting.
- **Never start a cargo command while my tests run in the same folder,** not even `cargo check`. It waits until they're done, and keeps its place in the queue all that time. That happened twice.
- **The disk fills up quickly.** Look at `df -h` before a full run, and clean the own `target/debug` if there's less than about 15 GB.
- **If an agent goes quiet** for more than an hour, ask it how it's going.
- **Leftovers of finished agents** in the build folders of the workspaces, such as old builds and generated data, can be deleted without asking. (Kuba, 2026-12-27) Still look first at what's in there, and whether anything uses it.
- **What needs Kuba:** anything on the laptop or in AWS, and changing `features.md`, which stays as it is for now.
- **SQLStorm:** only read queries in `local/sqlstorm/open`, and use `scripts/sqlstorm.py` for everything else. That's how we [don't overfit](clarifications.md#benchmarks-and-correctness), because the closed queries are worthless once somebody has seen them. Tell every agent that works with it.

### For Kuba afterwards

- **Choices for lists,** from the agent that built them, are [in the plan](research/20261225-lists-plan.md#as-built). For example, `cardinality` counts the outer values of lists in lists, as in DuckDB, and PostgreSQL counts all inner ones.
- **Choices for `WITH RECURSIVE`,** also from its agent: `NULL AS parent_id` in the first part takes its type from the second one, which is an error in PostgreSQL. The name of the recursion within a subquery in an expression is an error, as in PostgreSQL.
- **Choices that nobody agreed to yet** are marked with "(Claude)" in the plans for the [JSON type](research/20261225-json-type-plan.md), [`UNION`](research/20261225-union-plan.md), [functions](research/20261225-more-functions-plan.md) and [zstd](research/20261225-zstd-plan.md).
- **JSON next to text becomes text** in `CASE` and `UNION`. In DuckDB, it becomes JSON, which fails if the text isn't valid. (Claude)
- **More choices for JSON,** from Claude: `n->>'x' = 5` is an error that suggests `->` or a cast, because `->>` is text. PostgreSQL has an error there as well. And numbers in JSON round halves to even numbers when they're cast to whole ones, as in our JSON files. PostgreSQL rounds them away from 0.
- **PostgreSQL compared with ours:** a [list of what quietly differs](research/20261223-sql-semantics.md#where-postgresql-quietly-returns-something-else), with nine small things. Kuba has decided on `5 / 2`, `1 / 0`, nulls with `DESC`, and `->>` before `::`, which all stay.
- **An exception to our rules for errors:** `SELECT 'a' || (x + 1) ... ORDER BY y LIMIT 10` fails if `x + 1` overflows in any row, and not only in the 10 that are returned.
- **Conditions between tables don't overflow as early as others:** `ON a.x * 2 > b.y` calculates with 64 bits, while `WHERE x * 2 > y` over a single table is an error if it doesn't fit into 32.
- **On queries that we've never seen, we're faster than DuckDB in [98 of 100](research/20261225-benchmark-results.md#with-all-of-the-optimizers-rules),** and 3.4 times as fast on average. That's from 864 random queries of SQLStorm, with the finished optimizer.
- **Choices for text in a `CASE`, and `IS DISTINCT FROM`,** from Claude: an expression with more than 100,000 parts is an error that says so. `substring` with a very large length means up to the end. And `IS DISTINCT FROM` with JSON compares in the same way as `=`.
- **An as-of join,** for "the latest one before", is only a loose idea so far. (Claude)
- **Ideas for lists,** from its agent, and not agreed: skipping row groups for `5 = ANY(a)` with the statistics of the values, and sorting numbers right next to their keys for `array_agg(x ORDER BY y)`. `string_agg(DISTINCT x, ', ')` could return its texts in any order as well, which would probably be faster. (You decided on the order in which they first come)
- **Ideas for faster recursions,** from its agent, and not agreed: trees with large rounds, where our lead is smallest at 2.5x, adding new rows of `UNION` on several threads, many series on several threads, and keeping tables between rounds if the name is used twice.
- **Text that can fail, only for the rows that `LIMIT` returns:** `SELECT CAST(s AS INTEGER) || 'x' ... ORDER BY w LIMIT 10` was 39% faster that way in a test, and it would remove the exception for errors below. Also not agreed.
- **Ideas for more speed,** from the optimizer's agent, and not agreed: an as-of join, starting with groups before a join if statistics already show that it's worth it, and comparing the sides of `INTERSECT` and `EXCEPT` without storing them.
- **Where we're slower than DuckDB or DataFusion,** in [7 of 714 queries](research/20261225-benchmark-results.md#where-were-slower), and why, as far as we know. 4 of them are from TPC-DS. The largest gap is "the latest one before", with 17.5 against 12 ms.
- **Should the `compiler` crate be split?** A change in `joins/` costs 44 s of CPU time for `compiler` alone, which is [slightly more](research/20261225-codebase-review.md#splitting-the-compiler-crate) than the 40 s where we wanted to ask again. It would come after the optimizer in any case. (Claude would wait, because incremental builds gain much more.)
- **On the laptop,** the benchmarks need `scripts/duckdb.sh` once.
- **New packages:** `sqlparser_derive`, and `zstd-safe` for tests, which builds the usual C library.
- **To measure on the M4:** [some limits for joins and groups](research/20261224-joins-plan.md#whats-left) come from Graviton5, or are guesses.

### Good to know

- **[Larger tables for groups](research/20261223-grouping-results.md#tried-larger-tables-if-all-groups-fit)** were tried on 2026-12-27, and are parked as `58fa53db1b7f`. Up to 5 times as fast in an experiment, but 12 of 156 queries of our benchmark got slower.
- **Workspaces that are merged** can be reused for the next agent with `jj new main`. Claude may also delete one that nobody needs anymore, if the safety check allows it. (Kuba, 2026-12-27) Before that, look for commits that aren't on `main`, and for files that aren't checked in. Then `jj workspace forget <name>`, and remove the folder.
- **Scripts that aren't checked in:** `local/experiments/faults`, which puts mistakes into the code of subqueries and joins, one at a time with a single build. `local/experiments/joins` (the simulation of join orders, comparing the Join Order Benchmark), and `hunt.py` in `local/experiments/json` and `csv`, which compares random files with the values they were made from.

## Where we are

**All queries of ClickBench and TPC-H run,** with the same results as in DuckDB. The engine takes a SQL query, turns it into ARM64 code, and runs it on all cores over tables in memory, and Parquet, JSON and CSV files that are local or on S3:

```sh
cargo run --release -- "SELECT k, sum(v * a), count(*) AS n FROM 'local/data/ints_delta.parquet' WHERE a < 500000 GROUP BY k HAVING count(*) > 20 ORDER BY n DESC LIMIT 10"
```

It runs on macOS, and on Linux on ARM64. It has numbers, decimals, dates, timestamps, and true or false. [Strings and floats](#2-strings-and-floats) work as well, and so do all kinds of [joins](#3-joins) and [subqueries](research/20261225-subqueries-plan.md). Without strings and floats, it's faster than both DuckDB 2.0.1 and DataFusion 56 on all but one of the 131 benchmark queries, and on all 11 for [files on S3](research/20261223-files-on-s3.md). Compared with the better of the two:

| | MacBook Air, M4 | AWS, Graviton5 |
|---|---|---|
| Simple filters and sums, 40 queries | 1.4 to 3.7x | 1.0 to 3.5x |
| Expressions, 31 queries | 1.5 to 24.0x | 1.8 to 7.0x |
| `GROUP BY`, 21 queries | 2.0 to 5.6x | 2.2 to 5.0x |
| Sorting all rows, 22 queries | 3.0 to 17.9x | 2.6 to 11.5x |
| The best rows, limits, and plain `SELECT`s, 17 queries | 0.6 to 11.5x | 0.9 to 9.0x |

The exception is the best 10 rows of a [table in memory](research/20261223-sorting-results.md#on-the-m4), where DuckDB takes 1.0 ms and we take 1.6 on the M4, and 1.1 on Graviton5.

More in the results of the [first slice](research/20261223-first-slice-results.md), the [faster Snappy](research/20261223-snappy-experiments.md), [grouping](research/20261223-grouping-results.md), [sorting](research/20261223-sorting-results.md), [expressions](research/20261224-expressions-results.md), and [Graviton5](research/20261223-graviton-results.md).

[poc/](poc/README.md) is the prototype from before: a few queries written by hand in Rust and NEON, with no compiler. It's a throwaway, but it still has an interpreter for more complicated lists of loops, such as joins.

## Next up

**Plan.** Kuba set this order on 2026-12-23. The scope and goals below are the starting point. Each step gets a detailed plan of its own, which Kuba agrees to before we build it.

**[Strings and floats](#2-strings-and-floats) are built** and [measured](research/20261224-strings-to-csv-results.md), but not on the M4 yet. The [functions](research/20261224-functions-plan.md) that ClickBench and TPC-H use are built as well, and so is the base for [JSON and CSV](#5-json-and-csv). The third slice is done, and so is most of [step 7](#7-files-on-s3), files on S3.

This is about how many benchmark queries can run after each step, from a rough count by a script. JSON, CSV, zstd and S3 don't change it:

| | ClickBench (43) | TPC-H (22) |
|---|---|---|
| After the third slice | 13 | 1 |
| After strings and floats | 31 | 2 |
| After the [functions](research/20261224-functions-plan.md) | 35 | 2 |
| Today, with [distinct counts](research/20261224-distinct-plan.md), [joins](research/20261224-joins-plan.md) and [subqueries](research/20261225-subqueries-plan.md) | 43 | 22 |

**The newest results** for everything are from [2026-12-25](research/20261225-benchmark-results.md), on a Graviton5 with 4 cores.

**For every step:** results match DuckDB's on many kinds of data, and it's faster than both DuckDB and DataFusion, also on data it wasn't tuned on. How many ClickBench and TPC-H queries run is only a sign of progress. They are [indicators, not the goal](clarifications.md#benchmarks-and-correctness).

### 1. Third slice

[Done](#the-third-slice) on 2026-12-24.

### 2. Strings and floats

Both can be built at the same time (Kuba, 2026-12-23), after a small base with both types. Otherwise, they'd change the same files.

**Where we are:** everything is in the [detailed plan](research/20261224-strings-and-floats-plan.md), with what the base does and what each track has to do.

- **The base is done** on 2026-12-24. Strings and floats can be read and returned. Floats also work in `GROUP BY`, `ORDER BY`, `min` and `max`.
- **Grouping by strings and calculating with floats work,** including `min` and `max` of strings, division, and TPC-H's Q1 apart from its `ORDER BY`.
- **String functions work:** `LIKE`, `ILIKE`, comparisons, `IN`, and the length. Filters on strings change their order while a query runs, and row groups are skipped by their smallest and largest string.
- **Queries now filter first if few rows are left,** and only then read the other columns. That made some queries up to 1.5x faster.
- **The two open things are done:** most of the [slowdown](research/20261224-strings-and-floats-plan.md#what-made-the-base-slower) is gone, and queries are 4% faster than before the base on average. The test for S3 that failed once was a problem of the test. The M4 hasn't been measured since then.
- **Sorting by strings works,** also for groups, and in rows that are sorted by something else. So all five tracks are merged since 2026-12-24.
- **Still open:** the same on the M4 and on the Graviton5 with 8 cores, which only a session on the laptop can start.
- **Merged since 2026-12-24:** the [functions](research/20261224-functions-plan.md), and the base for [JSON and CSV](research/20261224-json-and-csv-plan.md). Kuba agreed to start both before joins.
- **Everything is [measured](research/20261224-strings-to-csv-results.md)** on the remote machine: we're faster than DuckDB and DataFusion on 255 of 258 queries. Two are ties, and one is slower, which reads the last column of a CSV file. Older queries didn't get slower. (2026-12-24)
- **Fast [CSV](research/20261224-json-and-csv-plan.md#fast-csv) and [JSON](research/20261224-json-and-csv-plan.md#fast-json) are merged** since 2026-12-24. We're 2.0 to 9.0x faster than the best of DuckDB, DataFusion and OctoSQL on [all 15 queries](research/20261224-strings-to-csv-results.md#json-and-csv). JSON got a bit slower after that, because it [notices broken lines](research/20261224-json-and-csv-plan.md#broken-lines) now.

#### Strings

- **Everywhere:** as results, in filters including `LIKE`, as keys in `GROUP BY`, in `min` and `max`, and for sorting.
- **All of Parquet's usual encodings for them:** plain, dictionary, delta-length, and [`DELTA_BYTE_ARRAY`](research/20261223-file-formats.md#rarer-encodings), which Java's library uses. With the last one, strings have to be put together in a buffer, and can't be used in the page.
- **Hash tables with keys of any length.** Joins will need these too, which is why strings come first.

**Goals:** 30 ClickBench queries run. The two string queries of the [prototype](research/20261223-prototype-results.md#against-duckdb-and-datafusion) are within 10% of it. Also measured on strings that aren't from ClickBench, and with nulls.

**Design.** Kuba agreed to this on 2026-12-23. The reasons are in the [operators note](research/20261223-operators-architecture.md#strings):

- **A string takes 16 bytes,** with the same layout as in DuckDB and DataFusion: the length, and then either the whole string if it has at most 12 bytes, or its first 4 bytes and an address. The address points right into the page or dictionary, so nothing is copied while filtering. Pages stay in memory until their batch is done.
- **Functions of a single string column run while that column is read,** such as `LIKE`, `= 'x'`, the length, and the hash for `GROUP BY`. If the page has a dictionary, they can run once per entry instead of once per row. The rest of the query then only sees numbers.
- **Expensive filters only look at the rows that are left,** if that's worth it. Each batch decides this by itself, because it knows exactly how many rows survived so far.
- **Other columns are only decoded for the rows that are left** after filters, or that are good enough for `ORDER BY` with `LIMIT`. Both work [in the same way](research/20261223-operators-architecture.md#sort-and-top-n).
- **The order of the filters adapts while the query runs.** Threads measure how long each filter takes and how many rows it removes, and change the order between morsels. Filters that can fail keep their place.
- **`GROUP BY` stores the hash next to the key,** and compares it first. Longer keys are copied once, when a thread sees a new group. After that, only addresses move around. The copies count towards the memory limit.
- **Sorting uses the first 8 bytes as a number,** and compares the rest only if those are equal.
- **Byte columns without a label are text,** see the [decision](clarifications.md#parquet).

#### Floats

- **Columns with 32 and 64-bit floats,** in filters, calculations, aggregates, as keys, and for sorting.
- **Division,** which always returns a float. [`5 / 2` is 2.5](research/20261223-sql-semantics.md), and `1 / 0` is infinity. For whole numbers, there's `//`, where `5 // 2` is 2 and `1 // 0` is an error.
- **Parquet's encodings for them:** plain, dictionary, and [`BYTE_STREAM_SPLIT`](research/20261223-file-formats.md#rarer-encodings).
- **The unusual values:** `NaN`, infinity, and 0 and -0, which are equal but have different bits. They matter for grouping, sorting, `min` and `max`, and for skipping row groups, because statistics may not mention `NaN`.
- **Sums depend on the order of the values,** so the last digits can differ between runs. We accept that, as [other engines do](research/20261223-sql-semantics.md). (Kuba)

**Goals:** results match DuckDB's and DataFusion's up to the last digits, on data with all of the unusual values. It's faster than both, on columns in memory and in files.

### Small: rows in the order of the file

**Done** on 2026-12-24. Without `ORDER BY`, rows come in the [order of the file](clarifications.md#order-of-rows), also with a filter or a `LIMIT`. (Kuba)

- **Every morsel has a number,** and the rows that a thread finds are put in this order at the end. No rows have to be sorted for that.
- **With `LIMIT`,** rows only count once all morsels before them are done. So a query with a filter may read a bit more before it stops.
- **The [rules for errors](research/20261223-sorting-results.md#rules-for-errors) got simpler:** with only a `LIMIT`, an error counts if its row comes before the last one that's needed.
- **Groups without `ORDER BY`** still come in any order, and so do rows whose sort keys are the same.

### Small: columns with true or false

**Done** on 2026-12-24. (Kuba agreed to it) Before that, even `SELECT *` failed on Parquet files that have such a column.

- **Both encodings that writers use for them:** plain, with one bit per value, and runs, as for definition levels.
- **Everywhere:** in results, as conditions, as keys, in `min` and `max`, for sorting, and with nulls. `WHERE x` and `WHERE NOT x` also skip row groups.
- **`IS TRUE`, `IS NOT TRUE`, `IS FALSE` and `IS NOT FALSE`** work as well, for any condition.
- **In the random Parquet files** of the tests as well, and in all other test data.

### 3. Joins

**There's a [detailed plan](research/20261224-joins-plan.md),** and Kuba agreed to it on 2026-12-24. **The [base](research/20261224-joins-plan.md#the-base) is done** since the same evening: inner joins work, with the same results as DuckDB. **[Fast tables and lookups](research/20261224-joins-plan.md#tables-and-lookups-as-built) and the [order](research/20261224-joins-plan.md#the-order-as-built)** are done since 2026-12-25, and we're faster than both others on all 36 queries. [Outer, semi and anti joins](research/20261224-joins-plan.md#all-kinds-of-joins-as-built) work since 2026-12-25 as well, and so do those without an equality.

- **Hash joins** over several tables, with integer and string keys, and several matches per row.
- **Pipelines that depend on each other:** the probe side only starts once its build side is done.
- **The first real work for the optimizer:** a good join order, and never reading [unused fields](research/20261223-query-optimizer.md#unused-fields-are-never-read), also across joins.

**Goals:** TPC-H joins the regular benchmark, with the 11 queries that work by then, and so does the Join Order Benchmark. Joins over plain integers are measured as well, with small and large tables, skewed keys, and few or many matches.

### 4. Distinct counts, functions and subqueries

**The functions are [done](research/20261224-functions-plan.md)** on 2026-12-24. Kuba agreed to build them before joins.

- **`COUNT(DISTINCT)`,** over the whole table and per group. 8 ClickBench queries need it. **[Done](research/20261224-distinct-plan.md#results)** on 2026-12-24, together with `SELECT DISTINCT`, and `sum` and `avg` with `DISTINCT`.
- **`CASE` and other functions:** what the two benchmarks use, such as `extract`, `date_trunc`, `substring`, the length of strings, and regular expressions. All of them as [generated code](clarifications.md#code-generation), without calling a library. There are [loose ideas](research/20261223-operators-architecture.md#regular-expressions) for regular expressions.
- **Subqueries,** in `FROM` and in expressions, also ones that refer to the query around them. **[Done](research/20261225-subqueries-plan.md#all-other-subqueries-as-built)** on 2026-12-25, apart from a few rare kinds.

**Goals:** all 43 ClickBench and all 22 TPC-H queries run, and become part of the full benchmark.

### 5. JSON and CSV

**Done** on 2026-12-24. Generated kernels find the fields in both [CSV](research/20261224-json-and-csv-plan.md#fast-csv) and [JSON](research/20261224-json-and-csv-plan.md#fast-json) files.

- **Generated code does the parsing,** as [idea.md](idea.md) asks for, and only converts fields that a query uses.
- **One large file is split between all threads.** In OctoSQL, splitting lines ran on a single core.
- **Column names and types come from a sample,** such as the first 1,000 rows, and the number can be changed. This happens while planning, because generated code depends on them. (Kuba, 2026-12-24) The parser is generated for these types, so for later values that don't fit, [a good error message or any safe result is fine](research/20261223-file-formats.md#column-types).

**Goals:** the same queries as on Parquet give the same results. In DuckDB, about 95% of the time of a simple query goes to [reading such files](research/20261223-file-formats.md#json-and-csv), so that's what has to be faster.

### 6. zstd

**Done** on 2026-12-25.

- **Parquet files with zstd can be read,** with [our own decompressor](research/20261225-zstd-plan.md#results). Whole queries take 1.34 times less CPU time than with the usual C library, and are faster than in DuckDB and DataFusion on all 33 queries that were compared.

**Goals:** as with Snappy, first measure how much of a query's time it takes, and compare with the libraries that others use.

### 7. Files on S3

- **Reading from S3,** for all formats that we have by then.
- **Especially many small files,** such as a very large number of CSV files. (Kuba)
- **This is one of the reasons for this project:** with DuckDB, it was faster for Kuba to first download everything with a Go program. We could [reproduce that](research/20261223-files-on-s3.md#against-duckdb-datafusion-and-downloading-first).

**Goals:** never slower than downloading all files first and then querying them locally. The network is always busy while there's something to fetch, workers don't wait if there's work, memory stays within its budget, and `LIMIT` stops fetching. So far, all benchmarks used local files in memory, so this is the first real test of our [async IO](research/20261223-execution-and-io.md#plan).

**Done for Parquet files,** on 2026-12-23. JSON and CSV files on S3 work since 2026-12-24, but were only tested with our own small server. How it works, and all measurements, are in the [results](research/20261223-files-on-s3.md).

- **`'s3://bucket/path/*.parquet'` works like a local pattern,** with the same settings and credentials as AWS's own tools.
- **It's faster than DuckDB, DataFusion and downloading first** on all 11 queries of its benchmark, by 1.1 to 4.1x compared with the best of them. That's from an AWS machine in the same region as the bucket. From elsewhere, we only checked that it works.
- **How many requests run at once depends on their size,** because too many are as slow as too few. The numbers are only measured on that one machine.
- **Requests that fail or hang are tried again,** on another connection.
- **It has its own HTTP client,** because it decides about every connection. Together with encryption and AWS's credentials, it still brought the number of packages from 34 to 124.
- **One goal isn't met: a `LIMIT` over many small files still reads all of them,** because all files are opened before the query is planned. With large files, it only reads a few MB.

### 8. Spilling to disk

- **Groups, sorts and joins that don't fit in memory** move to disk, and the query still succeeds. So far, a query that needs more memory than its limit fails.
- **It's behind a flag, and off by default.** (Kuba, 2026-12-23) Spilling makes a query much slower, machines can have a lot of memory these days, and needing more should be rare. Without the flag, the query fails, and the error mentions the flag and the limit.
- **Queries that fit in memory run the same code as before.** Whether to spill is only decided when the limit is reached.

**Goals:** with the flag, queries that need several times the memory limit work, and get slower gradually, not suddenly. Queries that fit in memory don't get slower at all. How [other engines](research/20261223-execution-and-io.md#when-memory-runs-out-other-engines) do it is in the notes.

### 9. Profiling against DuckDB and DataFusion

- **Find out where the time goes** in two or three queries, in all three engines. (Kuba, 2026-12-24)
- **Why:** we're often 2 to 7x faster, and Kuba wondered how so much could be left to gain. We have explanations, but never measured the other two from the inside.

**Goals:** know which part of the lead comes from what, whether the comparison is fair, and what may not carry over to other queries.

### 10. JSON type

**[Done](research/20261225-json-type-plan.md)** on 2026-12-25: `->`, `->>`, paths, casts and comparisons.

### 11. `UNION`, `INTERSECT` and `EXCEPT`

**[Done](research/20261225-union-plan.md#as-built)** on 2026-12-25.

### 12. Window functions and `ROLLUP`

**[Built](research/20261225-windows-and-rollup-plan.md#windows-as-built)** on 2026-12-25.

### 13. `string_agg` and small functions

**[Built](research/20261225-string-agg-plan.md#string_agg-as-built)** on 2026-12-26.

### 14. Optimizer

**[Done](research/20261223-query-optimizer.md#what-exists)** on 2026-12-27. Queries are planned again while they run, from exact numbers and measured time.

### 15. `WITH RECURSIVE`, lists, and Parquet files that nobody trusts

After the optimizer, at the same time. (Kuba, 2026-12-25) He agreed to the plans for [`WITH RECURSIVE`](research/20261225-recursive-plan.md) and [lists](research/20261225-lists-plan.md).

**A Parquet reader that's safe with bad files** comes at the same time. (Kuba, 2026-12-26) Today, [files are trusted](#known-limits). What a bad file may and may not do is [decided](clarifications.md#parquet). The goal is a balance between speed and safety.

### 16. Experiments with stored results

**[Planned](research/20261226-stored-results.md#plan-two-experiments).** Kuba asked for them on 2026-12-26, as a step of their own.

## Where to find things

| What | Where |
|---|---|
| Vision | [idea.md](idea.md) |
| Features for people to read, only updated when Kuba asks for it | [features.md](features.md) |
| Decisions, which win over the vision | [clarifications.md](clarifications.md) |
| Operators, mostly loose ideas | [operators architecture](research/20261223-operators-architecture.md) |
| Code emission, IR, register allocation, what the compiler papers say | [compiling queries](research/20261223-compiling-queries.md) |
| Scheduling, async IO, decompression | [execution and IO](research/20261223-execution-and-io.md) |
| Optimizer: what exists, spread over the compiler, and what's open | [query optimizer](research/20261223-query-optimizer.md) |
| How DuckDB and DataFusion behave, and what we do | [SQL semantics](research/20261223-sql-semantics.md) |
| Parquet, JSON and CSV facts | [file formats](research/20261223-file-formats.md) |
| The engine | `crates/`, with its [files](#project-layout) and [architecture](#architecture) below |
| Measurements of the engine | [first slice results](research/20261223-first-slice-results.md) |
| How grouping works, and how fast it is | [grouping results](research/20261223-grouping-results.md) |
| The same for sorting and `LIMIT` | [sorting results](research/20261223-sorting-results.md) |
| The same for calculations, conditions and aggregates | [expressions results](research/20261224-expressions-results.md) |
| **How fast everything is,** and where we're slower | [benchmark results](research/20261225-benchmark-results.md) |
| How strings, floats, functions, JSON and CSV got fast | [their results](research/20261224-strings-to-csv-results.md) |
| Detailed plan for strings and floats, and what's built | [strings and floats](research/20261224-strings-and-floats-plan.md) |
| Detailed plans for joins, and for distinct counts with their results | [joins](research/20261224-joins-plan.md), [distinct counts](research/20261224-distinct-plan.md) |
| The detailed plan for subqueries | [subqueries](research/20261225-subqueries-plan.md) |
| Detailed plans for JSON and CSV, and for functions | [JSON and CSV](research/20261224-json-and-csv-plan.md), [functions](research/20261224-functions-plan.md) |
| Detailed plans for what's built in these hours, or comes next | [more functions](research/20261225-more-functions-plan.md), [zstd](research/20261225-zstd-plan.md), [JSON type](research/20261225-json-type-plan.md), [`UNION`](research/20261225-union-plan.md), [windows and `ROLLUP`](research/20261225-windows-and-rollup-plan.md), [`string_agg` and small functions](research/20261225-string-agg-plan.md), [optimizer](research/20261225-optimizer-plan.md), [`WITH RECURSIVE`](research/20261225-recursive-plan.md), [lists](research/20261225-lists-plan.md), [safe Parquet reader](research/20261226-safe-parquet-plan.md) |
| What storing the results of a part costs, and how to avoid it | [stored results](research/20261226-stored-results.md) |
| Reading from S3, and what we learned about it | [files on S3](research/20261223-files-on-s3.md) |
| Snappy experiments | [Snappy experiments](research/20261223-snappy-experiments.md) |
| How it does on Linux and Graviton5 | [Graviton5 results](research/20261223-graviton-results.md) |
| Measurements of the prototype | [prototype results](research/20261223-prototype-results.md) |
| What made Kuba's FNV project so fast | [fast FNV lessons](research/20261223-fast-fnv-lessons.md) |
| Kuba's 2025 Zig prototype | [2025 asm-compiler](research/20261223-2025-asm-compiler-prototype.md) |
| What's worth cleaning up in the code | [review of the codebase](research/20261225-codebase-review.md) |
| Papers and articles we've read, and what we took from them | [references](research/references.md) |
| Bugs that we found in other engines. Add new ones when they come up | [bugs in other engines](research/other_engine_bugs.md) |
| History of major rearchitectures | [rearchitectures](research/rearchitectures.md) |
| Copies of some papers | `research/papers/` |
| OctoSQL's source, for reference | `local/octosql` (not checked in) |

The notes mark everything as either a **plan** (agreed, we intend to build it) or a **loose idea** (might try it, no commitment). Keep it that way, and only turn an idea into a plan when Kuba agrees.

## Project layout

The files of each crate are listed roughly in the order in which a query goes through them. Each file starts with a comment that says more. Update this list when files are added, moved or removed.

```
crates/backend/             ARM64 instructions → machine code. Knows nothing about queries
  src/inst.rs                 the table that defines every instruction, once
  src/floats.rs               what ARM returns for floats, to the last bit, for interpreters
  src/operand.rs              what instructions operate on: typed registers, numbers, labels
  src/func.rs                 `Builder` for writing functions with virtual registers: values, variables, blocks
  src/allocate.rs             register allocation
  src/encode.rs, jit.rs       to bytes, and into executable memory (`Kernel`)
  src/interpret.rs            slow interpreter for functions, which also checks memory accesses
  src/tests/                  random instructions against `clang`, and random programs

crates/compiler/            SQL → functions for the backend
  src/front_end/mod.rs        SQL → plan. Rejects everything that isn't supported. `statement.rs` parses, and finds out which tables a statement reads
  src/front_end/expression.rs   expressions: names, constants, aggregates
  src/front_end/types.rs, dates.rs  the types of results, conversions, comparing with constants, and dates
  src/front_end/subqueries.rs, values.rs  subqueries, and `VALUES`
  src/front_end/json.rs         `->`, `->>` and paths
  src/front_end/lists.rs, unnest.rs  functions and operators for lists, and `unnest`
  src/front_end/tables.rs       the tables of a query: `FROM`, `ON`, `USING`, `WITH`, merging simple subqueries, and finding columns by their names
  src/front_end/level.rs        the rows of a query while subqueries are joined with them. `outside.rs` finds aggregates that belong to a query further out
  src/front_end/sets.rs         `UNION`, `INTERSECT` and `EXCEPT`
  src/front_end/recursion.rs    `WITH RECURSIVE`: its two parts, and their types
  src/front_end/grouping.rs     `ROLLUP`, `CUBE`, `GROUPING SETS` and `grouping`
  src/front_end/windows.rs      window functions, `QUALIFY` and names from `WINDOW`
  src/front_end/walk.rs         goes through the syntax tree with a visitor, compiled only once
  src/program.rs              a statement as several queries, as the front end returns it. Only data
  src/plan/                   plans, and everything in them: types, expressions and their bounds (`expr.rs`, `numbers.rs`), aggregates, windows, trees of joins, what's known about rows (`facts.rs`), values that nobody needs (`needed.rs`), and the form that every plan has to have, which tests check (`form.rs`). `change.rs` has the tools that every change of a plan uses, and `nulls.rs` what's left of an expression if an outer join found no match
  src/optimizer/mod.rs        the planner: says which part of a statement runs next, and plans the rest again when it's finished
  src/optimizer/rules.rs        the list of all rules, and which ones can be switched off
  src/optimizer/needs.rs        what's needed of the result of a query, by everything that reads it
  src/optimizer/source.rs       what tables can do, such as whether they can be read twice
  src/optimizer/record.rs       the record of all decisions, for `sqlasm --record`
  src/optimizer/recursion.rs    the rounds of a recursion, what they need, and when it can stop early
  src/optimizer/endless.rs      what to do if a recursion has no end: whether anything needs its rows
  src/optimizer/                the rules: merging queries (`merge.rs`) and joining their tables directly (`inline.rs`), unused columns, conditions that move down, duplicates that don't matter, tables without rows (`empty.rs`) or with a single one (`single.rs`), sides of a `UNION ALL` that are read in place (`sides.rs`), filtering a subquery by a table around it (`narrow.rs`) or by several joined ones, and which part runs first (`outer_first.rs`), filtering text of several tables before all pairs are made (`pairs.rs`), and queries for the smallest and largest values (`extremes.rs`)
  src/optimizer/joins/          queries over several tables: making their tree simpler (`tree.rs`), splitting it (`split.rs`, `separate.rs`), finding keys (`equal.rs`) and what else follows from conditions (`implied.rs`), which stages are possible (`progress.rs`), which table is read when (`rule.rs`), and everything else that's decided between two stages (`next.rs`), aggregates over ranges without all pairs (`running.rs`), and grouping by the rows of a table instead of its columns (`by_row.rs`)
  src/build/mod.rs            plan → pipelines
  src/build/filter.rs           what follows from a filter: what can be skipped, and bounds of the rows that pass
  src/build/steps.rs            the steps of a loop, from expressions
  src/build/states.rs           what is kept for each group, and how it's laid out in memory
  src/build/totals.rs, groups.rs  pipelines for queries without and with groups, also for groups of groups. `facts.rs` is what's known about the rows that are grouped
  src/build/sets.rs             several sets of keys, as in `ROLLUP`: which one is made from which, and what's known about all of them together
  src/build/windows.rs          window functions over sorted rows, as calculations with the numbers of rows
  src/build/sides.rs            pipelines over several tables, for `UNION ALL`. `one_side.rs` is how to read one of them, if a join reads all of them as a single table
  src/build/unnest.rs           pipelines over the values of lists
  src/build/made.rs             columns that are made from several others, such as text that's put together
  src/build/series.rs           recursions where generated code can go from round to round
  src/build/early.rs            pipelines that group rows before they are looked up in other tables
  src/build/output.rs           the last pipelines, which make the rows of the result, from the table or from complete groups
  src/build/order.rs            how rows are packed into numbers for sorting
  src/build/joins.rs, keys.rs   the pipelines for each stage of a join, and for its keys. `across.rs` is for conditions about several tables, and `links.rs` for joins that aren't inner ones
  src/pipeline.rs             pipelines as lists of loops, as plain data. Printable
  src/text.rs                 what strings look like, and functions of them, such as their length, with their kernels
  src/text/                     the larger ones: `like.rs` for patterns, `search.rs` for finding them, `order.rs` for comparisons, ranges and lists, `substring.rs`, `case.rs` for `upper` and `lower`, one for each of the smaller functions (`capitalize.rs`, `find.rs`, `pad.rs`, `reverse.rs`, `trim.rs`), `row.rs` for functions of several values, `new.rs` for writing new strings, `json/` for finding and checking JSON values, and `regex/` for regular expressions, from the pattern to the code
  src/text/json.rs, json/       values in JSON: finding them, also several at once and right in a line (`find.rs`), turning them into other types (`convert.rs`), and checking text (`check.rs`)
  src/text/list.rs, list/       lists: what they look like, making them, finding values, comparing, and putting them together. `text/quote.rs` prints them
  src/unnest.rs               generates the kernels that take lists apart
  src/text/groups.rs          puts the texts of a group together, for `string_agg` with an order
  src/pieces.rs               the same in the order of the table, without sorting
  src/math.rs                 `exp`, `ln`, `log10` and `power`
  src/calendar.rs             functions of dates, such as the year or the start of a month
  src/print.rs                how values look as text
  src/interpret.rs            slow interpreter for pipelines
  src/generate/mod.rs         pipelines → functions, and what generated code gets as arguments
  src/generate/batch.rs         loops over batches, with SIMD
  src/generate/lanes.rs         calculations on four rows at once, for these loops
  src/generate/rows.rs          loops over single rows and groups, including hash table lookups
  src/generate/pack.rs          the steps of both that pack rows for sorting, and unpack them
  src/generate/floats.rs        calculations with floats
  src/generate/division.rs      divides whole numbers without slow instructions, where it can
  src/generate/calendar.rs      the functions of dates, with SIMD
  src/generate/texts.rs         strings in groups: comparing keys, the largest and smallest ones, and copying them
  src/generate/concat.rs        puts text together, also from numbers and dates
  src/hash.rs                 the hash function that both of these have to match
  src/finder.rs               generates the kernels for joins: finding keys, filters in front of them, and copying matches
  src/decode.rs, decode_text.rs, snappy.rs  generate the kernels for Parquet encodings of numbers and strings, and for Snappy
  src/zstd.rs, zstd/          generate the kernels for zstd: sequences, literals, and copying
  src/lines/                  generates the kernels that turn fields of JSON and CSV files into values, and in `csv/` and `json/` those that find them
  src/sort.rs                 generates the kernels for sorting
  src/windows.rs, frames.rs   the ones for window functions: which rows belong together, running totals, and sliding frames
  src/best.rs                 the one that only keeps the best rows of each partition while they're collected
  src/sort/                     the ones for strings: `texts.rs` for comparing and copying them, `tree.rs` for finding the part of a row
  tests/                      random pipelines, encoded data, Snappy pages, rows to sort and strings, compared with simple versions

crates/runtime/             everything around generated code: files, threads, memory
  src/lib.rs                  `Engine`: tables, options, and running a query
  src/program.rs              runs the parts of a statement that the planner asks for, and stores their results
  src/broken.rs               what happens if a file is broken: checks for everything that it says, and errors with the file and the column
  src/parquet/                metadata (footers, pages, statistics), row groups, the content of pages as a stream, and reading columns in batches: `column.rs` for numbers, `text.rs` for text, and `strings.rs` for the strings of a page
  src/lines/                  tables in JSON and CSV files: the sample that gives the columns, splitting files, finding fields in lines, and converting them. `marks.rs` has the marks for CSV
  src/memory.rs               tables in memory
  src/recursion.rs            runs all rounds of a recursion from a queue. `seen.rs` knows which rows are there already, for `UNION`
  src/unnest.rs               the values of lists as a table that isn't stored. `each_value.rs` is for casts of all values in a list
  src/union.rs                the rows of several tables as one that isn't stored, for joins
  src/extremes.rs             answers queries from footers, as far as they can
  src/storage.rs              where bytes come from: local files, which are used in place if they are cached, or small ones in memory
  src/s3/                     files on S3: listing, requests, connections, HTTP, credentials, and how much to do at once
  src/schedule.rs             IO tasks, ready queue, worker threads, memory budget, cancelling, stopping early
  src/snappy.rs               decompresses a page with the generated kernels, but leaves long literals where they are
  src/zstd.rs, zstd/          the same for zstd: headers (`format.rs`), tables, and decoding several blocks at once (`decoder.rs`). `parquet/pages.rs` does that for pages ahead
  src/kernels.rs              compiles kernels, and keeps the shared ones
  src/batch.rs                reads the columns of a batch when they're needed, and filters first if few rows are left
  src/order.rs                chooses the order of filters while a query runs
  src/sink.rs                 what a scan passes its batches to: one of the next three. Also runs the code of pipelines
  src/totals.rs               queries with aggregates, but without groups
  src/groups.rs               queries with groups: tables, partitions, merging, and choosing between strategies. In `groups/`, `before.rs` has groups that are made before a join, `early.rs` merges them if memory gets scarce, and `running.rs` adds each one to the next. `group_table.rs` turns groups into a table, for functions of text
  src/joins/                  runs joins: storing rows (`store.rs`), tables (`table.rs`) and how threads build them together (`building.rs`, `places.rs`), the kinds of tables (`index.rs`, `hash_tables.rs`, and `parts.rs` for keys where one part is enough) and the Bloom filter (`filter.rs`), looking up (`lookup.rs`), checking other conditions for each match (`check.rs`), marks (`marks.rs`), copying matches (`copies.rs`, `joined.rs`), checking conditions about several tables (`across.rs`), grouping by rows (`by_row.rs`), choosing between grouping before or after the last lookups by measuring both (`ways.rs`), and samples (`estimates.rs`)
  src/rows.rs                 queries about rows, and how all kinds of queries collect their result: `LIMIT`, and keeping the best rows
  src/first.rs                when a query has the first rows that it needs, for `LIMIT` without an order
  src/bound.rs                what the best rows so far say about all others, for `ORDER BY` with `LIMIT`
  src/best.rs                 leaves out rows that can't be among the best ones of their partition
  src/sort/                   sorting: splitting rows into parts on all threads, and then sorting each part. `texts.rs` is for strings, `middles.rs` for medians, `firsts.rs` for the first rows of each group, `text_groups.rs` for `string_agg`, and `windows.rs` for window functions
  src/text.rs                 copies of strings that outlive the pages they are from
  src/pieces.rs               the texts of groups for `string_agg` without an order
  src/limit.rs                the memory limit of a query
  src/sample.rs               which rows of a table to look at, if a few of them should tell what it's like
  src/result.rs               the rows of a result, and their values with types
  src/process.rs              settings for the whole process, for programs to call when they start: Linux's memory allocator, and open files
  tests/queries/              whole queries against DuckDB. `common.rs` has the test data and makes random queries
  tests/queries/by_hand/      queries over realistic data, one plain `.sql` file for each topic. `by_hand.rs` compares them with DuckDB, and says how to add one
  tests/queries/stored.rs     what DuckDB returned for queries over files that don't change
  tests/queries/text.rs       random conditions on strings, and filters in any order
  tests/queries/random_files.rs, random_columns.rs, parquet_writer.rs, random_snappy.rs   random Parquet files, with everything that the format allows. `changes.rs` replaces single numbers in them
  tests/queries/recursion.rs  `WITH RECURSIVE`
  tests/broken/               broken Parquet files: known places, and random ones. Each is read twice with different unused memory, next to protected pages
  tests/queries/lines.rs, json.rs, csv.rs   random JSON and CSV files, also broken ones, in pieces of any size
  tests/queries/joins.rs      random joins in any order, and TPC-H and the Join Order Benchmark. `join_order.rs` and `orders.rs` test the choice of the order
  tests/queries/subqueries.rs   random subqueries within others, and fixed ones. `tpcds.rs` has TPC-DS, and what's missing for the rest of it
  tests/queries/needed_values.rs   random queries where values can fail that nobody needs
  tests/queries/reader_memory.rs   small files that take much memory to read
  tests/queries/needed_rows.rs   what the optimizer changes, also with each of its rules switched off
  tests/queries/record.rs     what the optimizer decides
  tests/queries/once.rs       a storage like a remote database could be: slow, and everything can only be read once
  tests/queries/grouping_sets.rs   random `ROLLUP`s and the like, with all strategies
  tests/queries/windows.rs    window functions
  tests/queries/string_agg.rs   `string_agg`
  tests/queries/lists.rs      lists, `array_agg` and `unnest`
  tests/queries/s3.rs, s3_server.rs   files on a small S3 server of our own, which is slow, fails, and hangs

crates/cli/                 the `sqlasm` tool
  benches/engines.rs          the benchmark against DuckDB and DataFusion
  benches/s3.rs               the same for files on S3, and against downloading them first
  benches/orders.rs           how good the chosen order of joins is, compared with others
  benches/sqlstorm.rs         runs the queries that `scripts/sqlstorm.py` chooses

scripts/linux_setup.sh      prepares a fresh Ubuntu machine for tests and benchmarks
scripts/duckdb.sh           compiles DuckDB for the local CPU, for benchmarks
scripts/s3_data.sh          fills a bucket with the files for the S3 benchmark
scripts/test.sh             runs all tests
scripts/compare/            compares the speed of two versions of the engine
scripts/regex/              compares our regular expressions with RE2
scripts/semantics/          compares what small queries return in PostgreSQL, DuckDB, DataFusion and ours
scripts/sqlstorm.py         runs random queries of SQLStorm in our engine and DuckDB. Only a tenth of them may be read
poc/                        the prototype, a separate workspace with its own README
research/                   notes, see the table above
local/                      data and tools, not checked in
```

## What we learned, in short

- **Reading files is a big part of the work.** For JSON and CSV it was about 95% of DuckDB's time in a simple query. For Snappy-compressed plain Parquet, decompression is the largest part of the time.
- **Our own Snappy decompressor is about twice as fast as Google's** on most columns. It finds out with SIMD where elements could be before it follows them, instead of waiting for one element after the other. ([Details](research/20261223-snappy-experiments.md#1-a-faster-loop))
- **Emitting assembly isn't a runtime win by itself.** Umbra's direct backends mainly gained compile time, and in the FNV project, better instructions alone gained nothing. Its 7.4x came from removing dependencies and interleaving work, with exotic instructions on top.
- **That works where code waits on its own results, not on memory.** It worked for Snappy, but our simple filter can't gain this way.
- **Data that Snappy couldn't compress doesn't have to be copied.** Kernels read it right where it is in the file. Decompressing in cache-sized pieces, on the other hand, gained nothing. ([Details](research/20261223-snappy-experiments.md#2-using-uncompressed-stretches-in-place))
- **On Linux, getting memory from the system is slow.** It took half of the time of a `GROUP BY` with many groups, until we changed two settings of its allocator. ([Details](research/20261223-graviton-results.md#getting-memory-took-half-of-the-time-for-grouping))
- **`GROUP BY` with many groups is our biggest lead,** at about 5x over both engines, and up to 5.6x on the M4. No strategy wins everywhere, but choosing at runtime works. ([Details](research/20261223-grouping-results.md#what-made-it-faster))
- **Branches that the CPU can't predict cost more than extra instructions,** also in the Rust code around kernels, and memory that doesn't fit in the cache costs more than extra copies.
- **Knowing how large values can be helps everywhere.** It makes calculations and groups narrower, removes checks, and lets a whole row fit into one or two numbers for sorting. The risk is that a wrong bound gives wrong results, so the tests check them. ([Details](research/20261224-expressions-results.md#overflow-costs-little-and-often-nothing))
- **Not reading beats reading fast.** Starting with the row groups that can have the best rows made some `LIMIT` queries [7 times faster](research/20261223-sorting-results.md#the-best-rows-and-limits).
- **Step size, batch size and early prefetching mattered much less than expected** on the M4.
- **ClickBench's biggest columns are plain strings,** so dictionary tricks alone aren't enough.

## How general are the results?

- **Snappy** was tested on ClickBench, synthetic integers, and TPC-H files from DuckDB and PyArrow.
- **The engine** is tested and measured on many kinds of integers (random, sorted, repeated, skewed, very wide, with nulls), in files from DuckDB and PyArrow, and on TPC-H and ClickBench.
- **`GROUP BY`** as well, with few, many, skewed, sorted and all distinct keys, and with several keys.
- **The prototype's string queries have seen less variety.** They only ran on ClickBench, without nulls.
- **Test new kernels on data they weren't tuned on,** before trusting a speedup. TPC-H exposed a case where our Snappy was slower than both libraries, which ClickBench had hidden.

## The first slice

**Done.** Kuba agreed to the plan and gave the go-ahead on 2026-12-23. This describes what was built.

### What it supports

- **Queries:** one table, any number of `sum(column)` and `count(*)`, and optionally one comparison between a column and a constant in `WHERE`. Columns are 32 or 64-bit integers. The second slice added `GROUP BY` and `HAVING`.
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

- **When a pipeline first needs it:** its body, which filters and aggregates one batch. Queries with groups have several pipelines.
- **While scanning:** a decode kernel whenever a worker meets a new combination of type, encoding and bit width, and the Snappy kernels when they're first needed. All workers share it afterwards.

### What happens to a morsel

1. An IO task reserves memory from the budget, gets the byte ranges of the needed columns, and puts the morsel in the ready queue. A morsel is a row group. Ranges that are in the page cache are [used in place](research/20261223-execution-and-io.md#mapping-files-or-reading-them), and others are read into a buffer.
2. A CPU worker takes it, and opens one page of each column at a time. A page's content is a stream of pieces: long stretches that Snappy couldn't compress are used in place, and everything else is decompressed into a buffer. The Snappy kernels are generated too, in four variants, and the worker picks one that fits.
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

- **Rust reads the headers of runs** in dictionary codes and definition levels, and fills in repeated values. Kernels handle the bit-packed parts. So generated code doesn't touch every value yet. In columns with many short runs, this took [almost half of the CPU time](research/20261223-snappy-experiments.md#results), and still takes a good part of it.
- **Some planned parts of the backend are missing,** because nothing needs them: calls, parallel moves and a peephole pass. Instructions that need consecutive registers use a few fixed ones instead.
- **Generated code can only fail in one way,** if a number doesn't fit: the sum of a group, or since the third slice, the result of a calculation.

### Known limits

- **Bad files are safe** since 2026-12-27: a corrupt Parquet file gives an error or wrong results, but [never access to other memory](research/20261226-safe-parquet-plan.md#as-built). But another program that shortens a file while we read it can crash us. If the smallest and largest values in a footer are wrong, so are the results, because sorting and sums rely on them.
- **Some Parquet columns can't be read yet:** decimals with more than 18 digits, unsigned integers with 32 or 64 bits, times without a date, structs and maps, and bytes of a fixed length that aren't decimals. The error says why.
- **All files of a table need the same types.** Columns are matched by name. A column that's missing in some file, or has another type there, can't be used.
- **The memory budget only covers what's read from files.** What it takes to read them, such as decompressed pages, counts towards the [limit of the query](research/20261226-safe-parquet-plan.md#as-built) instead. On Linux, the process also keeps memory that was freed, which no limit covers.

### Not in the slice

Joins, sorting, `LIMIT`, strings, floats, expressions, JSON, CSV, zstd, S3, and all loose ideas. A pipeline's code can be swapped between morsels, but nothing uses that yet.

### Choices

Kuba agreed to all of these:

- **Nulls and dictionary encoding are part of the slice,** although both make it bigger. Nulls affect how every filter and sum is generated. Without dictionary support, it couldn't read ClickBench's integer columns, or most columns with repeated values.
- **SQL parser:** the `sqlparser` crate.
- **Crates:** one each for the backend, the compiler (front end, pipeline builder and code generator), the runtime, and the command line tool. The backend depends on none of the others.
- **Overflowing sums:** a sum that doesn't fit in 64 bits is an error. Only the final total decides, so partial sums have to be exact. Otherwise the same query could fail or succeed depending on how its rows were split between threads. DuckDB returns a 128-bit number, which our tests use to check that we fail exactly when we should. DataFusion silently wraps around.

## Snappy experiments

**All three are done.** Kuba agreed to them, and to the rule that each one only goes into the engine if it makes whole queries faster with all cores busy, also on files it wasn't tuned on: ClickBench, TPC-H from both writers, and synthetic data.

1. **A faster loop, also for a single page. In the engine.** It beats Google's C++ version with one page, and our earlier version with three, with one clear exception. ([Results](research/20261223-snappy-experiments.md#1-a-faster-loop))
2. **Using uncompressed stretches in place. In the engine.** Queries are 5 to 14% faster on the M4 where data doesn't compress. ([Results](research/20261223-snappy-experiments.md#2-using-uncompressed-stretches-in-place))
3. **Decompressing in cache-sized pieces. Not in the engine.** Small pieces were slower, and larger ones as fast as whole pages. They would need less memory, though. ([Results](research/20261223-snappy-experiments.md#3-decompressing-in-cache-sized-pieces))

On the way, a test with hand-made pages found a bug from the first slice: sums of columns that are almost entirely null could be wrong. It's fixed, and the test data now covers it.

## The second slice

**Done** on 2026-12-23. It skips row groups using their statistics, and adds `GROUP BY` and `HAVING`. Kuba agreed to the plan and gave the go-ahead. How grouping works in detail, and everything we measured, is in the [grouping results](research/20261223-grouping-results.md).

### What it added

- **`GROUP BY`** on one or more integer columns. Nulls form a group of their own.
- **`HAVING`** with one comparison.
- **Results with many rows,** in any order.
- **Skipping row groups** whose min/max statistics rule out the filter.
- **Using statistics to make groups smaller:** 64-bit sums where they can't overflow, 32-bit counts, and nothing for nulls that don't exist. Tables in memory have them as well.

### Architecture

```
pipeline 1, over the table:     scan → filter → group in the thread's small table → partitions
pipeline 2, over partitions:    merge the groups of one partition → HAVING → result
```

Each of the two consists of several smaller pipelines, and the runtime chooses between them:

| Pipeline | From | To |
|---|---|---|
| `aggregate` | Batches of the table | A thread's hash table. Has a second version for when many rows start a new group |
| `partition_rows` | Batches of the table | Partitions, without grouping first |
| `partition_groups` | A hash table or a partition | Other partitions |
| `merge` | Hash tables and partitions | The hash table of one partition |
| `result` | A hash table | Rows of the result, after `HAVING` |

- **Generated code never allocates.** Between two calls, the runtime makes sure that there's room for whatever a whole batch could need.
- **Skipping is a decision of the scan.** It gets the filter in a simple form, a column with a range of values, and applies it to the footer's statistics. Filters that only become known while a query runs could later use the same path.
- **What a scan does with its batches is up to a `Sink`,** which either adds up totals or groups rows. Tables in memory and in files don't know the difference.

### Testing

As in the first slice, plus:

- **Pipelines with groups:** random ones run in the slow interpreter, which keeps groups in an ordinary map, in the one for instructions, which checks all memory accesses, and as machine code.
- **Groups against DuckDB,** regardless of order: few, many, skewed and all distinct keys, several keys, nulls, extreme values, and columns from TPC-H and ClickBench.
- **Every strategy is forced,** with tiny tables, partitions that are always split, and deliberately bad hashes, so that the rare paths run as well. `GroupOptions` has the settings for this.
- **Skipping:** counts what is read, and compares results on files where statistics are missing or only cover nulls.

We broke the code in 43 places, and the tests noticed every change that could lead to a wrong result.

### Goals

- **`GROUP BY` within 10% of the prototype:** done, and faster in most cases. ([Numbers](research/20261223-grouping-results.md#against-the-prototype))
- **Narrow filters over ordered data are faster than in both other engines:** [done](#skipping-row-groups). This replaced a goal about a single ClickBench query, as Kuba was worried about overfitting to the benchmark.
- **Compared with DuckDB and DataFusion on all kinds of keys and files:** [done](research/20261223-grouping-results.md#against-duckdb-and-datafusion).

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

### Choices

Kuba agreed to all of these:

- **Several key columns from the start.** It's more work, but the layout and the comparisons then depend on the query, which is where generated code should help.
- **`HAVING` is included,** mainly for the benchmarks. Without it, they'd measure how fast each engine prints millions of groups.
- **Every group's sum has to fit in 64 bits, or the query fails,** even if `HAVING` would remove that group. This way, `HAVING` is a normal filter over finished values.
- **Groups have to fit in memory.** They may take half of the machine's memory by default, and a query that needs more fails with an error. The third slice extended this [limit](#sorting-and-limits) to sorting and results.
- **Sums per group stay exact,** which takes 128 bits per sum, and so more memory traffic. Where the statistics prove that a sum can't overflow, the code uses 64 bits. In the same way, the number of rows can prove that 32 bits are enough for a count.
- **Tables in memory get statistics too:** the smallest and largest value of each column, computed when the table is created. Without them, sums over these tables would always take 128 bits.
- **`ORDER BY` with `LIMIT` waits for a third slice,** although most ClickBench queries with `GROUP BY` need it.

## The third slice

**Done** on 2026-12-24. It adds sorting, limits, expressions, dates and decimals, and tougher tests for Parquet files. Kuba agreed to the plan and gave the go-ahead. Several agents [built it in parallel](#working-in-parallel), next to files on S3.

### What it added

- **`ORDER BY`, `LIMIT` and `OFFSET`,** and queries without aggregates.
- **Expressions everywhere:** `+`, `-`, `*`, comparisons, `AND`, `OR`, `NOT`, `IN`, `BETWEEN`, `IS NULL` and casts, in filters, aggregates, keys and results.
- **`min`, `max`, `avg` and `count(x)`,** and hundreds of aggregates in one query.
- **Dates and decimals,** also those that PyArrow stores as [bytes of a fixed length](research/20261223-file-formats.md#dates-and-decimals).
- **A writer for [random Parquet files](#random-parquet-files)** in the tests.

### Design

- **A type says what a number means, and separately, how it's stored.** Generated code still only sees 32 and 64-bit integers. A date is a number of days, and a decimal is its value without the point. Decimals can have up to 18 digits, and columns with more can't be read yet.
- **A plan is a chain:** scan → filter → aggregate → filter → sort → limit → project. Each part has typed expressions over the columns of the one before.
- **One pipeline makes the results.** Queries without groups go through the same code as a single group. So `avg`, `HAVING` and expressions over aggregates only exist once.
- **Every value has bounds,** from statistics, filters, and the calculations before it. They decide whether a calculation takes 32 or 64 bits, whether it needs a check, and how many bits a value gets when it's sorted. So a mistake there gives wrong results.

### Expressions

How they work, and all measurements, are in the [expressions results](research/20261224-expressions-results.md).

- **It's 1.5 to 24.0x faster** than the better of DuckDB and DataFusion on the M4, and 1.8 to 7.0x on Graviton5, on all 31 queries of the benchmark.
- **Checking for overflow costs little,** because the CPU remembers whether any number was cut off. If the statistics prove that everything fits, there's no check at all.
- **A row that another condition rules out never causes an error,** no matter in which order the conditions are written.

### Sorting and limits

How it works, and all measurements, are in the [sorting results](research/20261223-sorting-results.md).

- **Sorting all rows is 3.0 to 17.9x faster** than the better of DuckDB and DataFusion on the M4, and 2.6 to 11.5x on Graviton5, on all 22 queries of the benchmark.
- **The first few rows of a file** are 1.7 to 5.9x faster. DataFusion was faster at first. What changed that is to [start with the best row groups](research/20261223-sorting-results.md#the-best-rows) and to skip those that can't matter, which Kuba agreed to on 2026-12-23. Decoding other columns only where they're needed comes with [strings](#strings).
- **`LIMIT` stops the work below it.** `LIMIT 10` reads 1 of 98 row groups, and with a filter and three threads at most 3.
- **Whether a query fails never depends on which thread is faster.** The [rules for errors](research/20261223-sorting-results.md#rules-for-errors) are in the results.
- **There's one memory limit for a query,** which covers groups, rows that are sorted, and the result. It's half of the machine's memory by default, and `sqlasm --query-memory` changes it.

### Random Parquet files

`cargo test -p runtime random_files` writes 200 random tables, reads them with the engine and with DuckDB, and compares both with the values that were written. If it fails, it prints how the file is built and how to repeat it. For a longer hunt, set `PARQUET_SEED` and `PARQUET_TABLES`. For random queries, `EXPRESSION_SEED` does the same, and for joins, `JOIN_SEED` and `JOIN_SETS`.

- **It found three bugs,** all fixed. The engine rejected files that Java's Parquet library can write, crashed on some of its pages with only nulls, and rejected dictionary codes that are wider than necessary. None of them gave wrong results.
- **About 27,000 tables** were checked after that, without a failure.
- **We broke the code in 95 places,** and the tests noticed every change that could lead to a wrong result. One of them was the bug that was only found by accident before.

### Goals

- **The 13 ClickBench queries and TPC-H's Q6 run:** done, with the same results as DuckDB, and Q6 on files from both writers. ClickBench's dates are cast with `CAST("EventDate" AS DATE)`.
- **The test writer covers all encodings, kinds of pages and nulls that we support:** done.
- **`LIMIT` stops the work below it early:** done.

### Choices

Kuba agreed to these on 2026-12-23:

- **PyArrow's decimals are included,** although they aren't stored as integers. They need one more decode kernel. Without it, Q6 would only run on DuckDB's file.
- **`CAST(EventDate AS DATE)` is supported,** for integers that count days since 1970. ClickBench stores its dates like this, and its setup scripts [convert them in a view](research/20261223-file-formats.md#dates-and-decimals). We don't have views, so the cast goes into our version of the queries. 3 of the 13 use this column.
- **`avg` returns a 64-bit float,** as in DuckDB. The sum stays exact, and is only divided at the end. If it doesn't fit in 64 bits, that's not an error, unlike for `sum`. The sum of ClickBench's `UserID` doesn't, for example. Columns with floats came with [step 2](#floats).
- **Arithmetic that overflows is an error,** as in DuckDB. DataFusion silently wraps around. The check is left out where statistics prove that it can't happen, and a row that the filter removes never causes an error.

## Loose ideas

Kuba likes these and is happy for us to try them, but there's no commitment to build them, and hardly any has been tried:

- applying the FNV project's approach (breaking dependency chains, interleaving stages, automatic tuning) to more kernels than Snappy
- racing compiled variants on real morsels
- having agents search for the best kernels offline
- specializing code for a file's statistics, beyond what `GROUP BY` does with them
- the "ticket" design for shared `GROUP BY` tables
- (`sqlasm --record` prints most of this since 2026-12-27) optional debug logs that print whenever a query adapts while it runs: the order of filters, filtering first, the strategy for `GROUP BY`, and second requests to S3. Plus a summary at the end of the query, also for what's decided too often to print each time, such as the variant of Snappy for every page (Kuba's idea, 2026-12-24)
- merging filters into a single kernel, [with statistics that lead to new orders](research/20261223-operators-architecture.md#strings) (Kuba, 2026-12-24), as an experiment once joins work
- [long columns as a second format for lists](research/20261225-lists-plan.md#how-a-list-is-stored), once there are lists (Kuba, 2026-12-25)
- an option that turns off the [checks for broken lines in JSON](research/20261224-json-and-csv-plan.md#broken-lines) (Kuba, 2026-12-25)
- an automaton for [regular expressions](research/20261224-functions-plan.md#loose-idea) without groups (Kuba, 2026-12-24)
- finding every `NaN` in Parquet files, [and still skipping row groups](research/20261223-sql-semantics.md#floats-and-text)
- jemalloc with large pages on Linux, [if we ever need to give memory back](research/20261223-graviton-results.md#what-each-setting-does) (Kuba's idea, the only one here that we measured already)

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
- `local/data/reviews/books.json`: the first 1.05 GB of [book reviews from Amazon](research/20261223-file-formats.md#what-skipping-fields-is-worth), and `local/data/csv/lineitem.csv`, for reading JSON and CSV
- `local/data/tpch/tables`: all eight TPC-H tables at scale factor 1, from DuckDB, for joins
- `local/data/tpcds/export`: TPC-DS at scale factor 1 as Parquet, from DuckDB, for looking at [subqueries](research/20261225-subqueries-plan.md)
- `local/data/job`: the [Join Order Benchmark](research/20261224-joins-plan.md#choices), as 21 Parquet files (1.8 GB), with its queries. `imdb.tgz` is the original
- `local/data/strings`: strings of different lengths and encodings, with the scripts that measured them
- `local/data/bench`: synthetic integer columns for the engine's benchmark, which writes them itself if they're missing (1.9 GB)
- `local/sqlstorm`: SQLStorm's queries, from `scripts/sqlstorm.py fetch`. Those in the archive must not be read
- `local/tools/bin/datafusion-cli`: DataFusion 56.0.0
- `local/tools/postgres/run.sh`: PostgreSQL 18.7, unpacked from Ubuntu's packages. `run.sh start`, then `run.sh "SELECT ..."`. `scripts/semantics/compare.py` compares small queries in all engines
- `local/tools/bin/octosql`: OctoSQL 0.13.0, for benchmarks on JSON and CSV. Set `OCTOSQL_NO_TELEMETRY=1`, or it sends usage data
- DuckDB 2.0.1 comes from Homebrew, or from its website on Linux. The tests use that one
- `local/tools/bin/duckdb`: the same version, compiled for this CPU by `scripts/duckdb.sh`, for benchmarks. It isn't on the laptop yet, and the script wasn't tried on macOS

**Commands:**

```sh
cargo test                       # run it after every change. `scripts/test.sh` is a bit faster, and only prints what failed
cargo test --workspace --test queries -- joins::   # some of them. Always with `--workspace`, or cargo compiles nearly everything again
scripts/compare/compare.py main  # some queries against an earlier version of the engine, taking turns
cargo bench -p cli               # a few queries against DuckDB and DataFusion, about 30 seconds
cargo bench -p cli -- tpch       # only queries with "tpch" in their name. `json,` and `csv,` also run OctoSQL
cargo bench -p cli -- all        # everything, about 10 minutes, with stored times of the other engines
cargo bench -p cli -- all --others   # also measures the others again, over an hour. Only if their version or the data changes
scripts/duckdb.sh                # compiles DuckDB for this CPU, which the benchmarks need. About 8 minutes

# Files on S3, from a machine in the same region as the bucket. Takes several minutes.
S3_BUCKET=... AWS_REGION=eu-north-1 cargo bench -p cli --bench s3
```

**Later: larger benchmarks.** Nearly all of our queries take a few milliseconds. [Times grow evenly](research/20261223-graviton-results.md#with-25-times-as-many-rows) up to 500M rows, but Kuba suggested adding queries over something larger and different, such as the New York taxi dataset. (Kuba, 2026-12-24)

**Don't spend too much time on benchmarks after every change** (Kuba, 2026-12-23). Changes that shouldn't affect speed don't need one. For the others, the default queries or just the affected ones are enough. All of them run when a larger piece is finished.

**The other engines are only measured once,** and their times are kept in `local/data/bench/others.tsv`. (Agreed with Kuba, 2026-12-26) They took over 90% of the time of a benchmark, and only differed by 1 to 2% from one day to the next. At the end of each run, up to 15 queries run in DuckDB again. If they differ by more than 3% from the stored times, the machine isn't in the same state, and nothing can be compared.

**Linux and Graviton5.** Copy the repository to an Ubuntu machine on ARM64, without `local/` and `target/`, and run `./scripts/linux_setup.sh` in it. After that, the same commands work. We have such a machine for a full benchmark now and then:

- **Where:** profile `go-performance-testing`, region `eu-north-1` (Kuba, 2026-12-23). The organization blocks the profile in the other regions we tried. Kuba picked `m9g.2xlarge`, because there's no `r9gd` there.
- **Inventory:** `local/aws_resources.md` lists everything we have in AWS. Add a resource as `creating` before creating it, mark it as `removing` before deleting it, and only remove it from the list once it's really gone. (Kuba, 2026-12-23)
- **Pause it when it isn't needed, instead of deleting it** (Kuba, 2026-12-23), with `local/aws/stop.sh`. `local/aws/start.sh` starts it again, with all data and tools still there. It also loads the data into memory, because a benchmark right after starting was up to 30% slower without that. A pause is recorded as `stopped`.
- **Other scripts:** `local/aws/sync.sh` copies the code there, and `ssh -F local/aws/ssh_config graviton` connects. `create.sh` and `remove.sh` create and delete everything. SSH keys stay in `local/`, which isn't checked in.

**Working away from the laptop.** `asm-compiler-claude-remote` is a second machine for that, an `m9g.xlarge` with 4 cores and Ubuntu (Kuba, 2026-12-24). Claude's own cloud sessions don't fit, because they [run on x86](https://code.claude.com/docs/en/cloud-environments.md), and we only generate code for ARM64.

- **Access:** Kuba connects with [Rex](https://www.superlogical.com/rex/docs/what-is-rex.md), whose server runs there. The repository is in `~/sql-asm-compiler`, with Claude Code, `jj`, all data and tools, and a GitHub token for only this repository.
- **On the laptop:** `local/aws/remote.sh start` and `stop`, and `pair` for a new device. Nothing stops it automatically, and it's in the same inventory.
- **On that machine,** there are no AWS credentials, no `local/aws`, and no M4. So a session there can't start the benchmark machine, and can't read the bucket for S3 either. Times from it can't be compared with the ones in the notes, but [comparing two versions](scripts/compare/compare.py) works.
- **Benchmarks with several agents there** run on that machine itself, one at a time: `flock ~/sql-asm-compiler/local/benchmark.lock scripts/compare/compare.py main`. The lock needs its full path, because every agent's workspace has its own `local/`. Other agents that compile at the same time still distort the numbers on 4 cores, so only compare two versions in turns. Full benchmarks wait for the 8-core machine or the M4. (Agreed with Kuba, 2026-12-24)

The prototype has its own, to be run in `poc/`: `cargo test --release`, and `cargo run --release -- compare`.

### Working in parallel

While several agents work at once (Kuba, 2026-12-23):

- **Agents use the same model as the main session,** Opus 5.6 with `xhigh` effort.
- **Benchmarks only run on the Graviton machine, one at a time.** This is for sessions on the laptop, and the [remote machine](#practical-notes) has its own way. `local/aws/run.sh cargo bench -p cli -- tpch` waits for `local/benchmark.lock`, copies the workspace there, and runs the command. It also starts the machine if it's paused. After an hour without use, the machine stops by itself. The M4 is still the primary target, so it gets a full benchmark once the agents are done.
- **Each agent has its own copy of the repository,** made with `local/add_workspace.sh <name>`. It's a `jj` workspace in `local/workspaces/`, with links to the shared data and tools. This also works on the remote machine.
- **Agents only run the tests and benchmarks that matter most for their part,** because they share 4 cores on the remote machine. They never run the whole benchmark, and compare with other engines only at the end. (Kuba) The main session runs all tests, and the careful benchmarks, after each merge. (Kuba, 2026-12-24)
- **The main session reviews and merges,** and is the only one that changes this file and `clarifications.md`. Changes can merge without a conflict and still not fit together: one track narrowed the bounds of values, and another one relied on the old ones. So after each merge, look for what one side assumes and the other one changes, and test both together.
- **Tracks shouldn't change the same files.** Expressions and rows overlapped in 20 of them, and moving one on top of the other was a good part of the work. A smaller base with more of the shared parts would have helped.
- **Never build on the working copy of another agent.** In `jj`, that's a commit as well, but it changes with every edit, and everything on top of it is rebased along. This rewrote four commits of an agent on 2026-12-25, which was undone with `jj op revert`. So agents start a new commit before they pass one on, and look at other workspaces with `--ignore-working-copy`.
- **The bucket for S3** has 8.2 GB of test files. It's in the inventory, and its name is in `local/aws/bucket`. The benchmark machine can read it without credentials, because the bucket allows its IP address.

### Other notes

**Memory in tests.** On the remote machine, a test process that holds several results with millions of rows can use up all of the memory, and is killed. Tests on real files skip results with more than a million rows for that reason.

**Adding an instruction** takes one entry in `crates/backend/src/inst.rs`. The tests against `clang` and with random programs then cover it automatically.

**Queries that somebody tries by hand** go into `tests/queries/by_hand/`, as plain `.sql` files. (Kuba, 2026-12-27) `BY_HAND=lists cargo test --workspace --test queries -- by_hand` runs a single one of them. What DuckDB returns is stored in `/tmp/sqlasm-duckdb-results`, which all workspaces share, so it only runs for new queries. (Kuba, 2026-12-28) That takes 29 instead of 92 s for all 338 queries. If the query, a file or DuckDB's version changes, it runs again. To run all of them again, delete that folder.

**Limits that decide between two ways** are options, such as those in `GroupOptions`, so that random tests with small tables get to both. (Claude) Without that, two mistakes got past all tests on 2026-12-27.

**Checking the tests with mistakes on purpose.** Break the code in a scratch copy of the repository, one place at a time, and see whether a test fails. All mistakes can be in a single build, each behind a number that's set from outside. This takes a lot of time, and only about one in ten has shown a gap in the tests so far, so there are limits. (Agreed with Kuba, 2026-12-26)

- **15 to 20 mistakes for a piece of work,** where a wrong result would come silently. None that only make something slower. If the tests miss more than two of them, do more in the same area.
- **First find out which tests reach a place.** The code can note down that it got there, in a single run of all tests. If no test does, that's a gap right away. For all others, only the tests that reach them have to run, shortest first, until one fails.
- Copy files without their old timestamps, or cargo keeps using code from the previous change. `rsync -rlpc` does that. It happened twice, and nearly led to wrong numbers.

**Profiles:** `perf` isn't allowed on the remote machine. A small program that samples itself with a timer works without special rights: `local/experiments/optimizer/profile.rs`, with `tree.py` next to it. It isn't checked in.

**Test data.** Evenly spaced numbers, such as `i * 7919 % 1000`, have only two distinct differences, so delta packing and Snappy shrink them to almost nothing. DuckDB's `hash(i)` gives numbers that don't compress.

**Things that cost time before:**

- With too many builds at once, the remote machine runs out of memory without any error. Programs then get read from the disk again and again, which uses all of the disk's throughput, until not even a login works anymore. A build of 2 minutes took more than 45. `cat /proc/pressure/io` shows it right away: `full avg60` was above 50. `local/heavy.sh` prevents it, and isn't checked in.
- On the remote machine, `/tmp` is in memory, with a quota of 7.7 GB for everything together. Several Cargo build folders in there filled it, and tests failed. Put them under `target/` instead.
- If a test run ends without a result, it was probably killed for its memory. `local/heavy.sh` says so since 2026-12-28. The large suite `by_hand` takes almost 5 GB together with DuckDB, so it runs on its own.
- `scripts/compare/compare.py` can't show differences below about 3%, because each process is a bit faster or slower than others. For less, start at least 10 processes per version, compare their medians, and include the old version twice to see the noise. A single thread (`taskset -c 2`) shows extra work best, but hides waiting.
- With 16 GB of memory, `cargo bench -p cli -- all` keeps so much in memory that large files can drop out of the page cache. `csv, count` then took 2,287 instead of 76 ms, in DuckDB as well. If a time looks strange, repeat that query on its own.
- If something small gets slower without a reason, a function may not be inlined anymore, because it's used in one more place. It has happened twice. Sampling the program counter shows it right away.
- Short queries need a warm-up of about 0.1 s before measuring, and the same one for all engines. Without it, the CPU isn't at full speed yet, and a query of 1.4 ms looked like 2.7 ms.
- On Linux, [how a file got into the page cache](research/20261223-execution-and-io.md#how-a-file-got-into-the-page-cache) matters. A query on delta-packed integers took 9.9 instead of 7.0 ms after other benchmarks had used a lot of memory, and one on a large JSON file 41 instead of 16. Dropping the file from the cache and reading it again from start to end fixes it. `cargo bench` does this by itself, but other scripts don't. Other queries got up to 17% slower after that, with the same code, so always compare versions in turns, and never with older numbers.
- The machine is a fanless MacBook Air, and gets up to 40% slower under sustained load. Run one benchmark at a time with nothing else going on, and check that the query that's repeated at the end takes about as long as at the start.
- DuckDB 2.0 changes its CLI output when it detects an AI agent. Pass `-no-agent`.
- No PDF tools are installed, and the Read tool can't open PDFs without them. Text can be extracted with a few lines of Swift using PDFKit (`PDFDocument(url:)`, then `page(at:)?.string`).
- DuckDB's `parquet_metadata` doesn't show pages. The prototype's `ParquetFile::pages` does.
