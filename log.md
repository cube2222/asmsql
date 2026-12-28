# Log

What happened since 2026-12-25, also while Kuba was away. Newest first, and all times are in UTC. Entries without a date are from 2026-12-25. The [action plan](current_status.md#right-now-the-action-plan) says what comes next.

## 2026-12-28, 00:36: the pause

- **All three agents are finished,** and nothing is running. What comes next is in the [action plan](current_status.md#right-now-the-action-plan).
- **Four pieces are merged, but not on `main` yet,** because the whole test run on them was stopped before its first test: the memory of the Parquet reader counts towards the limit of a query, a query uses fewer threads if memory is scarce, `array_agg(DISTINCT x)` returns its values in any order, and the end-to-end suite uses stored results of DuckDB, which takes 29 instead of 92 seconds.
- **Two pieces wait for somebody to finish them:** a `CASE` with many `WHEN`s, and a slow `LEFT JOIN`.
- **A weakness that was found on the way:** subqueries over long lists take memory for the square of their length. That gets fixed after the pause.

## 2026-12-28, 00:27: `IS DISTINCT FROM`, and text that nobody needs

- **`IS [NOT] DISTINCT FROM` works,** also as the key of a join. It's like `=`, but null is a value like any other.
- **Text that nobody needs doesn't cause errors anymore.** In `CASE WHEN n < 5 THEN 'n' || (n * 2) END`, the calculation could fail for rows that the `CASE` rules out. Conditions around text are handled in a single place now, `plan/needed.rs`, also for `AND`, `OR` and subqueries.
- **A `CASE`, `AND` or `OR` with too many parts is an error** that says so. Before, planning some of them never ended. About 5 in 10,000 random queries are like that.
- **No other result has the address of freed memory.** All tests of queries ran once with an allocator that overwrites it.
- **The pause comes earlier,** before the long hunt and the benchmark. (Kuba) And tests for a single piece only take about 5 minutes now, because they took nearly all of the machine's time.
- **148 affected tests, the unit tests and the suite passed.**

## 2026-12-28, 00:10: no more garbage in results, and faster lists of long texts

- **The garbage in a result is fixed.** After an `ORDER BY`, a `CASE` with a text of more than 12 bytes could return something else. A result now keeps the constants of all code that ran for it, and not only those of the plan. The random query that had found it was wrong in 5 of 5 runs before, and in none of 5 with the fix.
- **`array_agg` with few groups and much text is faster:** 42 instead of 73 ms for 100 groups with 264 MB of text, where DuckDB takes 51. ([Details](research/20261225-lists-plan.md#as-built))
- **Five test runs ended without a result,** because they needed too much memory. The large suite of queries runs on its own now, and `local/heavy.sh` says when something was killed.
- **`scripts/compare/compare.py` runs every query at least 4 times.** Before, a slow one could have a single run, and the first one is often much slower. That led to a false alarm.
- **108 affected tests and the suite passed.** The whole test run comes later, for several merges together.

## 2026-12-27, 23:27: endless recursions

- **A recursion that never ends is only an error if the result really needs its rows.** If it's joined with a table without rows, or in a `CASE` that's never true, there's a result now, as in PostgreSQL. A few rare forms are left. ([Details](research/20261225-recursive-plan.md#all-rounds-as-a-queue))
- **The agent for recursions is finished with that,** and 47,008 results of random queries were right. It goes on with the memory of the Parquet reader.
- **The garbage in a result is explained:** after an `ORDER BY`, a `CASE` with a longer text can have the address of a constant that's already freed. The fix is being written.
- **The test program overwrites memory now when it's freed,** so that such mistakes show up every time.

## 2026-12-27, 23:18: a crash in joins

- **A query with two subqueries that return a column of the row around them** could crash, if the content of its tables is only known while it runs. The engine only stores the columns that the rest of the query needs, and here, it needed one more at the end. A hunt with random queries found it, and it's older than today.
- **Still open: garbage in a result.** One of 32,500 random queries returned something else in place of a text. The cause isn't known yet.
- **Only the affected tests ran on this,** as for all merges from now on. The whole suite runs on several of them together.

## 2026-12-27, 22:27: an optimization that didn't work out

- **Grouping by 30,000 to 125,000 keys could be up to 2.5 times as fast,** and by several values up to 5 times, if a thread's table was a bit larger. That's what an experiment showed.
- **In our benchmark, it made more queries slower than faster,** also with much stricter rules. So it isn't on `main`. [What we learned](research/20261223-grouping-results.md#tried-larger-tables-if-all-groups-fit)

## 2026-12-27, 22:04: lists in Parquet files

- **Lists in Parquet files can be read,** also lists in lists, and those of older programs. On 27 queries, we're 1.3 to 5.6 times as fast as the better one of DuckDB and DataFusion. ([How](research/20261225-lists-plan.md#lists-in-parquet-files))
- **Values are only put together into lists if a query needs that.** `unnest` takes them as they are in the file, and `cardinality(a)` doesn't read them at all.
- **Broken files are safe here as well,** with 6,300 random ones so far.
- **66 more queries are in the suite** over realistic data, 308 in total.
- **All 632 tests pass,** and it's pushed. Structs and maps still can't be read.

## 2026-12-27, 20:11: an error instead of a crash

- **`SELECT (SELECT n FROM s)` crashed** if `s` is a recursion with more than one row. Now it's the error that the subquery has more than one row, as everywhere else. That was on `main` since this afternoon, and only for queries that are an error in any case.
- **All 623 tests pass,** for the first time with the new suite, and it's pushed.

## 2026-12-27, 19:38: a suite of queries over realistic data

- **242 queries are checked in now** that were only tried by hand before each merge so far, as Kuba had wanted from the beginning. They're plain `.sql` files in `crates/runtime/tests/queries/by_hand/`, one for each topic, and a test compares all of them with DuckDB.
- **48 of them are new, over real data:** IMDb's films and the visits of ClickBench. Unlike TPC-H, these have many nulls, a few very frequent values, and texts in many languages.
- **Where we differ from DuckDB on purpose,** a line above the query says how to write the same for DuckDB. One such difference was new: DuckDB's `trim` also removes special spaces. PostgreSQL, DataFusion and ours don't.
- **It would have found** today's wrong result with subqueries that are null. The two queries for that are in there as well.

## 2026-12-27, 19:30: a wrong result with subqueries that are null

- **`WHERE (SELECT max(x) FROM t WHERE false) IS NULL` could be false,** if it was in another subquery that joins at least two tables. The planner didn't consider that a subquery can be null before it has run. So nothing was read, and `count(*)` returned 0.
- **Random queries found it,** while an agent was testing something else. It's older than today's work, but we don't know since when it was there.
- **A new test has over 200 variants,** and it fails without the fix.
- **All 621 tests pass,** and it's pushed.

## 2026-12-27, 18:20: recursion is finished, and nothing got slower

- **`WITH RECURSIVE` is done,** and its agent is finished. On SQLStorm's open recursive queries, no result differs from DuckDB's. ([What isn't covered](research/20261225-recursive-plan.md#what-isnt-covered))
- **Compared with the version before recursions on all threads and lists,** 402 queries take 0.6% less time, and `string_agg` with many groups half.
- **One query had got slower,** "the latest one before", because its result comes in 93,000 tiny pieces, and storing each one took extra time. They are collected first now, and it takes 18.4 instead of 19.7 ms in the version before.
- **All 620 tests pass,** and it's pushed.

## 2026-12-27, 17:12: lists

- **Lists work,** with `array_agg`, `unnest`, `ARRAY[...]`, looking into them, comparing, sorting and grouping by them, casts from JSON, and most functions. ([As built](research/20261225-lists-plan.md#as-built))
- **Faster than DuckDB and DataFusion in 12 of 14 queries.** With many groups, `array_agg` takes 106 ms, DataFusion 282, and DuckDB 714. DuckDB is faster for long texts and for distinct numbers.
- **`string_agg` with many groups got faster on the way,** because it's the same code.
- **All 620 tests pass,** and it's pushed. Lists in Parquet files come next.

## 2026-12-27, 16:40: the last part of recursion

- **`UNION` in recursions runs on all threads,** which takes 35% less time on a dense graph. Its tests had a gap: nothing in them was large enough to get to that code. The limits are options now, so the random tests get there as well.
- **Stored tables come in chunks of 128,000 rows.** 50 million rows with two columns take 803 instead of 1,285 MB, and series get 30 to 40% faster.
- **A recursion that certainly never ends is an error right away,** instead of after half an hour.
- **All 601 tests pass,** and it's pushed. The comparison with our whole benchmark comes together with lists.

## 2026-12-27, 15:10: lost rows in joins with many aggregates

- **A query could silently return wrong results,** if rows were grouped before a join and a group had more than 128 bytes. That takes about 24 different aggregates. It was on `main` since this morning, with steps 4 and 5 of the optimizer. We only saw it with `--groups-first always`, but nothing ruled it out for the usual settings.
- **It came up through a crash** in 2 of 542 queries of SQLStorm, which the agent for recursions noticed. That was a second mistake in the same place, which only cost speed before `runtime` got its checks for overflow.
- **Why no test noticed:** the random ones only have small tables there. A new one has 800,000 rows and a table that's always full, and it fails without either fix.
- **All 597 tests pass,** and it's pushed.

## 2026-12-27, 13:57: a memory limit that counts everything, and the end of the safe reader

- **Long strings in stored results count towards the memory limit now,** in all queries. Before, nobody counted them: with a limit of 1,000 MB, a query took 1.36 GB and went through. Now it ends with an error at 1.09 GB. So queries close to their limit can fail that worked before.
- **A recursion that doubles a text** stops at 1.1 instead of 1.6 GB, with the same limit.
- **The safe Parquet reader is finished:** another 50,000 broken files, without a crash or access to other memory. [What isn't covered](research/20261226-safe-parquet-plan.md#as-built) is in the notes.
- **All 596 tests pass,** and it's pushed.

## 2026-12-27, 12:51: a memory limit for texts from functions

- **`repeat('ab', n)` with huge numbers ended the whole process before.** Now, all text that functions make counts towards the memory limit of a query, also in recursions, and it ends with a clear error.
- **Two things aren't good yet,** both in recursions without an end: one that doubles a text took 1.6 GB with a limit of 1,000 MB, and one whose column nobody reads takes 0.22 s for each MB of its limit, so about half an hour with the default. ([Numbers](research/20261225-recursive-plan.md#all-rounds-as-a-queue))
- **Columns with nulls are as fast as before** the checks for bad files. They had been up to 16% slower.
- **The tests with broken files got stricter:** 40 of 44 mistakes on purpose are noticed by them, and there are 84 known places now.
- **All 595 tests pass,** and it's pushed.

## 2026-12-27, 12:00: fast recursion

- **Most recursions run as a queue now,** without planning any rounds: if each new row only needs a single one of the last round, it doesn't matter where a round ends. A round with one row and a lookup takes about 0.35 µs, and about 5 in DuckDB.
- **A series of 100,000 numbers takes 0.7 ms,** and 286 in DuckDB. On trees and graphs, we're 2 to 5 times as fast as the better one of DuckDB and DataFusion. ([Numbers](research/20261225-recursive-plan.md#as-built))
- **Next:** `UNION` on several threads, and a query that needs more memory than its limit.
- **All 593 tests pass,** and it's pushed.

## 2026-12-27, 10:07: safe Parquet files, and `WITH RECURSIVE`

- **Bad Parquet files can't make us read or write memory that isn't ours anymore,** as far as we know. That's true for 67 files with a known problem, 8,000 random broken ones, and 65 that DuckDB and Arrow have collected. Before, about one in ten random ones went wrong. An error now says which file and which column is broken. ([As built](research/20261226-safe-parquet-plan.md#as-built))
- **It costs about 1.5% on average,** and you'd have accepted 10.
- **`WITH RECURSIVE` works,** with `UNION` and `UNION ALL`, and a `LIMIT` also ends a recursion that would go on forever. 147 open queries of SQLStorm return the same as DuckDB, and none returns something else. Many small rounds are still slow, and that's next. ([As built](research/20261225-recursive-plan.md#as-built))
- **All 586 tests pass,** and it's pushed.

## 2026-12-27, 08:29: large texts of `string_agg`

- **A fourth wrong result is fixed:** without an order, `string_agg` could return garbage in between, once a text had more than 4 MB. Several threads put such texts together, and the end of one part could overwrite the start of the next one. It depended on which thread was faster, and was on `main` since the morning of the 26th.
- **The first version of the fix wasn't complete,** although all tests had passed. 20 repeated runs by hand showed it. Now 120 runs over six kinds of texts are all right.
- **In debug builds, all code that shares work between threads starts with the last part now.** So if something writes past its part, tests notice it each time, and not only by chance.
- **All 569 tests pass,** and it's pushed.

## 2026-12-27, 07:33: three wrong results are fixed

- **`greatest` and `least` with outer joins** lost rows without a match, such as in `... LEFT JOIN o ... WHERE greatest(o.x, 5) = 5`. That was on `main` for 28 hours.
- **A filter could get lost** if a rule of the optimizer removed what was between two of them: a window function that nobody needs, or a `DISTINCT` that does nothing. It took a `UNION ALL` around it. The first one was on `main` for 15 hours, and the second one for 4.
- **All three were found by agents** that were working on something else, with their random tests.
- **Tests check the form of every plan now,** after the rules have run. It had found one of these three in its first run. So a rule that breaks what the others rely on fails right away.
- **All 568 tests pass,** and it's pushed.

## 2026-12-27, 05:32: the optimizer is done, and three new things start

- **The optimizer is finished,** 18 hours after it started. [How it works](research/20261223-query-optimizer.md#what-exists) is in the notes. On random queries that nobody has read, 2% are slower than in DuckDB, and it was about a quarter in the first rough sample two days ago.
- **In our own benchmark, we're faster in 702 of 714 queries,** and slower in 7. ([Everything](research/20261225-benchmark-results.md))
- **Larger samples don't pay off:** they'd have been its last step, but take more time and hardly ever change a plan.
- **Three agents have started at the same time:** a Parquet reader that's safe with bad files, `WITH RECURSIVE`, and lists with `array_agg`.
- **An open question for later:** grouping by about 30,000 keys takes longer than by 60,000. ([Numbers](research/20261223-grouping-results.md#tried-larger-tables-if-all-groups-fit))

## 2026-12-27, 03:57: faster planning

- **The 0.7 to 1 ms that steps 4 and 5 cost in short queries are gone** in those that were measured, such as TPC-DS's Q62 and Q99. Large expressions were simplified in a way that took longer and longer the deeper they are, and that was older than the optimizer.
- **All 565 tests pass,** and it's pushed.

## 2026-12-27, 03:13: the optimizer plans again, and groups before a join

- **Steps 4 and 5 are on `main`.** The rest of a statement is planned again with what earlier parts have shown. And rows are grouped before a join if that's faster, which threads measure while they run.
- **On 1,000 random queries of SQLStorm, we're 3.43 times as fast as DuckDB,** and it was 3.09 with steps 1 to 3 on the same night. Only 2% are slower than in DuckDB, and 1% by more than 1.5 times. ([Details](research/20261225-benchmark-results.md#with-all-of-the-optimizers-rules))
- **TPC-DS's Q22 takes 17 instead of 35 ms.** Many short queries take 0.7 to 1 ms longer, because more is planned.
- **`sqlasm --record`** prints everything that was decided while a query ran, with its time. That was one of your loose ideas.
- **What's left:** checking the tests with mistakes on purpose, step 6, and then the optimizer is done.
- **All 564 tests pass,** and it's pushed.

## 2026-12-26, 21:22: a crash that SQLStorm found, and all numbers for the first half of the optimizer

- **A crash is fixed** that was on `main` since the first half of the optimizer: `row_number()` with a condition about its result, and another one that makes a new text, such as `upper(name) LIKE 'A%'`. SQLStorm found it. There's a random test now for all functions like that.
- **TPC-DS takes 1.82 instead of 2.06 s,** and the Join Order Benchmark 4.61 instead of 4.74. Q14 went from 153 to 59 ms, Q27 from 49 to 21, and Q95 from 59 to 29. We're slower than the others in 8 of 714 queries, and it was 12 in the morning. ([Details](research/20261225-benchmark-results.md#after-the-first-half-of-the-optimizer))
- **On random queries of SQLStorm, we're 3.29 times as fast as DuckDB,** and the version before reaches 2.95 on the same evening.
- **Both benchmarks notice now if something else uses the CPU,** and measure a query again. An agent that worked at the same time had made 30 queries look slower that weren't.
- **All 549 tests pass,** and it's pushed.

## 2026-12-26, 18:24: slower joins are fixed, and shorter benchmarks

- **The joins that got slower with the optimizer are as fast as before.** They stay inner joins now, which can run in any order, and still stop at the first match. ([Why](research/20261225-optimizer-plan.md#what-follows-from-them))
- **A full benchmark takes about 10 minutes now, and not over an hour,** because the times of DuckDB, DataFusion and OctoSQL are stored. A few queries run in DuckDB again each time, to see whether the machine is in the same state.
- **There are fewer mistakes on purpose now:** 15 to 20 for a piece of work, and only the tests that reach them run. ([How](current_status.md#other-notes))
- **All 548 tests pass,** and it's pushed. Next is a full benchmark.

## 2026-12-26, 16:43: the first half of the optimizer

- **Steps 1 to 3 are done.** All rules are in one place now, and look at a whole statement. A planner says what runs next, and plans the rest again after each part. ([What it does](research/20261223-query-optimizer.md#what-exists))
- **New with it:** a `WITH` that's used several times is only calculated once, and only for the rows that are needed. `HAVING` on keys is checked before grouping. Joins stop at the first match if more make no difference, and joins that nobody needs disappear.
- **In the agent's measurement,** queries over TPC-H's data take 13% less time on average, and those over TPC-DS's 10%. Four queries got slower, up to 1.5 times, and are being fixed. All benchmarks run next.
- **There's an agreed plan for Parquet files that nobody trusts.** ([Plan](research/20261226-safe-parquet-plan.md)) Today, a bad file can make us write outside of our memory, in at least seven ways. Fixing that should cost little speed.
- **All 547 tests pass,** and it's pushed.

## 2026-12-26, 11:02: a wrong guess, and the design of the optimizer

- **A query that groups by several texts of a small table was 4 times slower than it should be,** if a filter on a calendar left few days. It was on `main` since this morning, and takes 9 instead of 33 ms now. ([Why](research/20261224-joins-plan.md#grouping-by-the-row-of-a-table))
- **The optimizer's agent has sent its design:** a planner in the compiler says what runs next, and learns what came out. It's building the first step.
- **TPC-DS's Q22 could be 2.6 times as fast,** if grouping by the row of a table also worked with `ROLLUP`. That's for later.
- **All 535 tests pass,** and it's pushed.

## 2026-12-26, 10:44: the careful benchmark is done

- **We're faster than DuckDB and DataFusion in 698 of 714 queries,** by 2.6 times on average, and slower in 12. All 99 queries of TPC-DS run now. ([Everything](research/20261225-benchmark-results.md))
- **On 859 random queries of SQLStorm, we're 3.1 times as fast as DuckDB,** and slower in 5%. Nearly all of them are queries that nobody has read. None of the results is wrong, as far as we can tell. ([Details](research/20261225-benchmark-results.md#on-queries-that-weve-never-seen))
- **The join order isn't overfitted:** on the half of the Join Order Benchmark that it wasn't developed with, it's 1.14 times as expensive as the best order, and 1.11 on the other half.
- **`string_agg` and the small functions are finished.** They're faster than in both others, apart from `power`, which is the same.
- **SQLStorm's script opened too many queries,** because DuckDB doesn't always return the same itself. It recognizes that now, and 72 of them went back unread. 3 stay open.
- **All 535 tests pass,** and it's pushed. Next is the optimizer, with a single agent.

## 2026-12-26, 06:50: the slower queries are done

- **The 14 queries where we were slower take 25% less time together,** 514 instead of 683 ms. TPC-DS's Q4 went from 189 to 104 ms, and Q11 from 127 to 66. ([All of them](research/20261225-benchmark-results.md#what-became-of-them))
- **Seven are still clearly slower than in DuckDB.** The largest gap is TPC-DS's Q95, with 62 against 26 ms. Most of them need the optimizer.
- **What the optimizer should know about joins** is in [its plan](research/20261225-optimizer-plan.md#what-the-work-on-joins-taught-us).
- **All 535 tests pass,** and it's pushed. Next is the careful benchmark.

## 2026-12-26, 06:15: window functions are measured

- **They're faster than DuckDB and DataFusion on all 23 queries,** by 2.0 to 63 times. The lead is smallest for the latest row of each partition, and for text. ([Numbers](research/20261225-windows-and-rollup-plan.md#windows-as-built))
- **Large results don't give their memory back in between anymore,** which matters if a program runs several queries and the machine's free memory is in small pieces. One `string_agg` takes 55 instead of 169 ms then. ([Details](research/20261223-graviton-results.md#large-results-and-memory-in-small-pieces))
- **`x LIKE '%' || 'green' || '%'` works,** and so do other constant texts that are put together.
- **Two new bugs in other engines** are in the [list](research/other_engine_bugs.md): sliding sums of floats in DataFusion, and windows close to the largest number in DuckDB.
- **The careful benchmark waits for a last fix:** grouping by the row of a table made two queries of TPC-DS 5 to 10% slower.
- **All 535 tests pass,** and it's pushed.

## 2026-12-26, 05:09: `string_agg` without sorting

- **`string_agg(x, ', ')` doesn't sort anymore,** and always has the order of the table. In first numbers, it's 1.2 to 2.7 times faster than the better one of DuckDB and DataFusion on 10 of 11 queries. The exception is few groups with several MB of text each, which is being worked on.
- **Your idea about scanning rows directly was tried** in its simplest form, reading stored results in small batches. It only helps results of more than about 200 MB, so it's not in the engine. Getting their memory on all threads helps too, with up to 28% less time, and that is. ([Numbers](research/20261226-stored-results.md#tried-reading-rows-in-small-batches))
- **`'a' || 1 + 2` is `a3` now,** as in PostgreSQL and DuckDB. Before, it was an error.
- **The careful benchmark is close.** Only the last reports of two agents are missing.
- **All 534 tests pass,** and it's pushed.

## 2026-12-26, 04:12: unique parts of keys, and answers from footers

- **Joins with two numbers as a key are about 1.6 times as fast** if one of them is enough to find the row, such as `tenant` and `id`. ([Numbers](research/20261224-joins-plan.md#looking-up-by-a-unique-part-of-a-key))
- **`min`, `max` and `count` come from the footers of files** where that's certain. ClickBench's files don't say so, so its Q7 stays as it is. ([Details](research/20261223-file-formats.md#smallest-and-largest-values-are-only-bounds))
- **Windows with several orders are as fast as before** the fix for tied rows. By your rule of 10%, tied rows only go by the file if that's nearly free. If two orders have nothing to do with each other, they go by the other window, always in the same way. ([Details](research/20261225-windows-and-rollup-plan.md#windows-as-built))
- **`string_agg` was checked with 317 open queries of SQLStorm,** and no wrong result was found. Without `DISTINCT` and `ORDER BY`, it's still slower than DuckDB, and a faster way is being tested.
- **All 528 tests pass,** and it's pushed.

## 2026-12-26, 03:10: `string_agg`, and two wrong results fixed

- **`string_agg` works,** also with `DISTINCT`, `ORDER BY`, `FILTER`, numbers, and over partitions. 4,301 of the 4,713 open queries of SQLStorm can be planned now. Most of the others need a real `WITH RECURSIVE` (294) or `array_agg` (61). ([Details](research/20261225-string-agg-plan.md#string_agg-as-built))
- **Two wrong results of window functions are fixed,** which were on `main` since 23:57. With several windows in a query, `row_number()` could number rows with the same key in another order than that of the table. And with `RANGE`, the largest possible number counted itself where it shouldn't. Both came up because the agent looked again at a test that had passed for the wrong reason.
- **Small tables of a join are read at the same time,** with a better rule: 7 queries of TPC-DS are 5 to 14% faster. ([Numbers](research/20261224-joins-plan.md#small-tables-at-the-same-time))
- **Something for you to decide:** the order of `string_agg(DISTINCT x, ', ')`, because DuckDB doesn't do what the plan said. It's on the [list](current_status.md#for-kuba-afterwards).
- **All 523 tests pass,** and it's pushed.

## 2026-12-26, 02:19: small functions

- **About 25 new functions,** such as `trim`, `replace`, `left`, `position`, `concat_ws`, `split_part`, `greatest`, `power`, `ln` and `now()`, and `FETCH FIRST 10 ROWS ONLY`. ([List and details](research/20261225-string-agg-plan.md#the-functions-as-built))
- **`exp`, `ln` and `power` are our own code,** with SIMD, and at most 0.62 units of the last digit off.
- **3,549 of the 4,713 open queries of SQLStorm** can be planned now. 773 of the others need `string_agg`, which is being tested.
- **A possible use of freed memory is fixed,** with an error in a function of text that's put together, and only a `LIMIT`. It was never seen to crash.
- **Two large jobs run at a time** on this machine since 01:24, after you noticed the idle cores.
- **All 515 tests pass,** and it's pushed.

## 2026-12-26, 00:57: `ROLLUP` is finished

- **The rare crash is fixed.** It was on `main` for two hours, and never gave a wrong result. It came up because the agent put mistakes into its code on purpose, and then wrote tests for those that nobody had noticed.
- **It's 2.5 to 6.8 times faster than DuckDB** on all 14 queries, in CPU time. With few groups, all subtotals together cost nearly nothing. ([Numbers](research/20261225-windows-and-rollup-plan.md#rollup-as-built))
- **Joins over `UNION ALL`** have their final numbers: 1.8 times faster in total, and nothing got slower. ([Numbers](research/20261225-union-plan.md#as-built))
- **Planning takes too long for very long queries:** 9 ms for 500 sums. That's older, and goes to the optimizer.
- **All 501 tests pass,** and it's pushed.

## 2026-12-26, 00:42: grouping by the row of a table

- **`GROUP BY c.name, c.city` after a join** groups by the number of the customer's row now, so the texts aren't compared for each order. 72 synthetic queries together take 4.6 instead of 12.3 s of CPU time. TPC-DS's Q4 takes 251 instead of 593 ms, and Q11 157 instead of 394, which were two of our slowest compared with DuckDB. ([Details](research/20261224-joins-plan.md#grouping-by-the-row-of-a-table))
- **Next to merge:** a fix for a rare crash with `ROLLUP`. It's on `main` since 22:55, was only seen with tiny tables in tests, and never gives a wrong result.
- **All 500 tests pass,** and it's pushed.

## 23:57: window functions, and all of TPC-DS

- **Window functions are complete:** ranks, `lag` and `lead`, running totals, sliding frames with `ROWS`, `RANGE` and `GROUPS`, `EXCLUDE`, `IGNORE NULLS`, `QUALIFY`, and named windows. ([How they work](research/20261225-windows-and-rollup-plan.md#windows-as-built))
- **All 99 queries of TPC-DS run,** with the same results as in DuckDB.
- **The latest row for each key,** such as `row_number() ... = 1`, never sorts the other rows. Each thread only keeps the best ones while reading.
- **The size of a sliding frame hardly matters,** because every row is only added up once or twice.
- **The crash with `stddev`** from the last entry is fixed.
- **All 499 tests pass,** and it's pushed. How fast windows are compared with the others is being measured.
- **`string_agg` and the small functions** have started, with a new agent.

## 23:37: joins over `UNION ALL`

- **A `UNION ALL` that's joined isn't stored first anymore.** In first numbers, such joins take 47 to 79 ms of CPU time instead of 171 to 204, and TPC-DS's Q54 27 instead of 67. ([Details](research/20261225-union-plan.md#as-built))
- **Small tables of a join are read at the same time,** if it's certain that they have to be stored anyway. For local files, that hardly helps so far.
- **A crash is still on `main`:** `stddev` of a `CASE` that can be null can panic for whole numbers far from 0. The random tests for windows found it, and the fix comes with them.
- **All 488 tests pass,** and it's pushed. One random test needed 2.7 GB for DuckDB's results, and now leaves out such large ones.

## 22:55: fast `ROLLUP`

- **`ROLLUP`, `CUBE` and `GROUPING SETS` read the table once now,** and make each subtotal from the groups before it. In first numbers, they're 2.5 to 5 times faster than in DuckDB. Medians and distinct counts work as well.
- **All 482 tests pass,** and it's pushed.

## 22:25: window functions over partitions, and faster builds

- **`sum(x) OVER (PARTITION BY k)` and the like work,** with `QUALIFY`, named windows and `FILTER`. 90 of TPC-DS's 99 queries run. Ranks and running totals are close.
- **Builds take a third of the CPU time,** after three small changes that a [review of the codebase](research/20261225-codebase-review.md) had found. The code itself is in good shape.
- **The machine hung at 21:55,** because five builds had used up its memory. Large jobs run one at a time now, with a limit.
- **Plans that you agreed to today:** [`string_agg`](research/20261225-string-agg-plan.md), the [optimizer](research/20261225-optimizer-plan.md), [`WITH RECURSIVE`](research/20261225-recursive-plan.md), and [lists](research/20261225-lists-plan.md).
- **All 478 tests pass,** and it's pushed.

## 20:35: the first run of SQLStorm

- **No wrong result for sure** in 166 queries that nobody here has seen. 153 return the same as DuckDB, and 13 have a `LIMIT` over equal rows, where both can be right. The script checks these more closely from now on.
- **175 of 400 queries run.** Most of the others need window functions, and after that, `string_agg` is what's missing most.

## 20:25: the join order isn't overfitted

- **You asked whether it's overfitted to the Join Order Benchmark,** and it doesn't look like it. On TPC-DS, which it was never tuned on, it's 7% away from the best order that we found, and 11% on the Join Order Benchmark itself. Half of that one is still missing. The [numbers](research/20261224-joins-plan.md#is-it-overfitted-to-the-join-order-benchmark).
- **The first step of window functions is done,** and is put together with `ROLLUP` at the moment.

## 20:20: `ROLLUP`, and SQLStorm as a test

- **`ROLLUP`, `CUBE`, `GROUPING SETS` and `grouping()` work,** with the same results as DuckDB and PostgreSQL. They're slow so far, and the next step makes them fast. 84 of TPC-DS's 99 queries run.
- **`scripts/sqlstorm.py run 1000`** tries random queries that we've never seen, in our engine and in DuckDB. Only a tenth of them may ever be read, so that we can't overfit to them.
- **You agreed to the [plan for the optimizer](research/20261225-optimizer-plan.md).** Before that starts, an agent looks for cleanups of the code that are really worth it.
- **All 473 tests pass,** and it's pushed.

## 19:30: a plan for an optimizer, and a warning

- **The [plan](research/20261225-optimizer-plan.md) is ready for you.** The second version has your feedback in it.
- **On 108 queries that we've never seen, we're slower than DuckDB in 27.** They're from [SQLStorm](https://github.com/SQL-Storm/SQLStorm), a benchmark with thousands of queries written by a language model. So our own benchmarks look better than we are in general. Most of the slow ones join some tables and then group, and DuckDB groups before the join.
- **The agent for the slower queries** leaves plans to the optimizer now, and works on how queries run.

## 18:50: all benchmarks

**We're faster than both DuckDB and DataFusion in 591 of 608 queries,** about the same in 3, and slower in 14. On average, it's 2.5x. The [note](research/20261225-benchmark-results.md) has everything.

| Added up | DuckDB | DataFusion | Ours |
|---|---|---|---|
| ClickBench, 43 queries | 5.05 s | 6.26 s | 1.36 s |
| TPC-H, 22 | 0.81 s | 1.12 s | 0.46 s |
| TPC-DS, 78 | 2.30 s | 4.52 s | 1.67 s |
| Join Order Benchmark, 113 | 9.37 s | 94.98 s | 4.67 s |

- **DuckDB is compiled for this CPU now,** as you suggested. It hardly matters: 2% on average. `x % 7` got 1.56x faster, `round` 1.27x slower.
- **Slower are mostly queries of TPC-DS,** 11 of the 14. The worst is Q95, with 60 ms against 27. For eight of the 14, there's an idea why. The other six weren't looked at.
- **Nothing older got slower** since last night, as far as this machine can show.
- **The run was stopped once,** because the machine ran out of memory. The benchmark kept too much in memory itself, which is fixed.

## 15:25: keys of joins that fail cost nothing anymore

- **`ON a.text::BIGINT = b.id`** is as fast as with `TRY_CAST`. In the case that was slow before, it takes 4.6 ms of CPU time instead of 76. A value that can't be cast is an error, but only for rows that we get to anyway, as Kuba decided. The others do the same. ([Details](research/20261224-joins-plan.md#all-kinds-of-joins-as-built))
- **All 464 tests pass, and it's pushed.**
- **Next:** the last report of the agent for JSON, and then the benchmarks.

## 14:56: three agents are done, and nearly everything is in

- **Comparing JSON follows DuckDB and PostgreSQL now.** `n->'x' > 5` fails if the value can't be a number, and `n->'x' = 'abc'` says to use `->>`. Joins on a number in JSON, such as `n->'id' = t.id`, are normal joins and don't go through all pairs anymore.
- **Paths into JSON are up to twice as fast** if a query needs several fields of the same object. In JSON files, reading stops as soon as it has them.
- **`INTERSECT` and `EXCEPT` with a small side** take 33 ms of CPU time instead of 300, against 75 in DataFusion.
- **`median` with 100 groups** takes 45 ms instead of 121, and `TRY_CAST` from text 27 instead of 42. Both were ties with DataFusion before.
- **`LATERAL` with a `LIMIT` for each outer row** doesn't run out of memory anymore, and is faster than DuckDB on all seven queries that were measured.
- **About 180 mistakes were put into the code on purpose,** for joins, subqueries and functions. Tests cover nearly all of the ones that matter now.
- **Two bugs in DuckDB, and one in both DuckDB and DataFusion,** are new in our [list](research/other_engine_bugs.md).
- **All 462 tests pass, and it's pushed.**

**What's left:** the agent for JSON changes when keys of joins fail, as Kuba decided. After that, the benchmarks run on a quiet machine.

## 12:59: `LATERAL` with fewer rows, and tests for the gaps

- **`LATERAL` and subqueries in `ON` only run for rows that pass the outer `WHERE`,** also if a condition uses a query further out. A random query with three levels went from 4.2 to 0.8 s.
- **`LATERAL` works within brackets** after other tables.
- **Tests for seven gaps.** The subquery agent had put 58 mistakes into its code on purpose, and seven that matter weren't noticed. One of them was this morning's bug with `NOT IN`. All seven are noticed now.
- **`ORDER BY x + 0` takes the column,** if `x` is also an alias, as in PostgreSQL.
- **All 445 tests pass, and it's pushed.**

## 12:32: `UNION`, `INTERSECT` and `EXCEPT`

- **All three work,** also with `ALL`, `BY NAME`, in subqueries, and with 1,000 sides. **78 of TPC-DS's 99 queries run now,** 17 more than before. The other 21 need window functions or `ROLLUP`.
- **A `UNION ALL` of two halves costs as much as the whole table,** because its rows aren't stored. With a `LIMIT`, later tables aren't read at all. ([Details](research/20261225-union-plan.md#as-built))
- **`GROUP BY` over a join with very many pairs doesn't run out of memory anymore.** A query that failed with our limit of 8 GB takes 2.2 s, and DuckDB 6.8. ([Details](research/20261223-grouping-results.md#when-memory-gets-scarce))
- **`SELECT 1 WHERE 5 IN (SELECT x FROM t)` works.** Without any table on the left, it had always failed.
- **All 442 tests pass, and it's pushed.**

**Decided with Kuba since 11:20:**

- **Comparing JSON** follows DuckDB and PostgreSQL. `n->'x' > 5` will fail if the value can't be a number, and text is read as JSON, so `= 'abc'` will be an error and `= '"abc"'` match. That's being built.
- **A cast that fails in a join condition** will be an error, as everywhere else.
- **PostgreSQL is the gold standard** for what queries mean. It's part of our [table of differences](research/20261223-sql-semantics.md) now, with a list of what quietly differs. `ORDER BY x + 0` was changed to match it.
- **[Window functions and `ROLLUP`](research/20261225-windows-and-rollup-plan.md)** come next, once everything else is finished and benchmarked.

## 11:21: sums with an inequality, and JSON step 2

- **Aggregates with an inequality,** such as `(SELECT sum(t.x) FROM t WHERE t.y < o.y)`, don't go through all pairs anymore. With 1M rows and 5,000 outer ones, that's 29 ms instead of 3.2 s, and DuckDB takes 15.5 s. ([Numbers](research/20261225-subqueries-plan.md#a-single-inequality-as-built))
- **Casts and comparisons for JSON:** `(n->'x')::INTEGER`, `n->'x' > 5`, `IN`, `BETWEEN`, `json_type`, `json_array_length`, `json_exists` and `json_valid`. The wrong values with `ORDER BY` are fixed. ([Details](research/20261225-json-type-plan.md#the-second-step-as-built))
- **All 434 tests pass.**
- **Everything up to the entry from 10:58 is on GitHub** since Kuba's OK at about 11:18.
- **`WITH RECURSIVE` is on hold.** (Kuba)

## 10:58: fast ranges, a faster median, and a fix

- **Joins with a range are fast now,** such as `l.v BETWEEN s.id AND s.id + 2`: 18.6 s of CPU time before, 0.27 s now, and 12.1 s in DuckDB. On the five queries that were measured, we take 1.9 to 46 times less than DuckDB. ([Numbers](research/20261224-joins-plan.md#faster-ranges))
- **The crash in the order of joins is fixed,** and so is one for subqueries over three levels, where the innermost one uses both others. Both are still on GitHub, where such a query fails, but never returns something wrong.
- **The median of a whole column** takes 24 ms of CPU time for 10M floats, against 67 in DataFusion and 289 in DuckDB.
- **All 429 tests pass.** I only merge locally since 10:15, because each push needs your OK again.

**What's coming:**

- **Sums with an inequality,** which is in the next test run. With 1M rows and 5,000 outer ones, it went from 3.2 s to 29 ms, and DuckDB takes 15.5 s.
- **Comparisons and casts for JSON** are built, but I found wrong values with `ORDER BY` when I tried them by hand. The fix is being tested.
- **`UNION`, `INTERSECT` and `EXCEPT`** are being built.
- **Two queries that take too much memory:** `GROUP BY` over a join with very many pairs, and `LATERAL` with a `LIMIT`. Both are being worked on.

## 10:12: `median`, and a wrong result that's fixed

- **`NOT IN` within another `NOT IN` lost rows if there were nulls.** For example, `SELECT count(*) FROM e WHERE x NOT IN (SELECT 5 FROM b WHERE b.x NOT IN (SELECT y FROM e))` counted 155 instead of 200 rows. It was on GitHub since 08:48, when `NOT IN` with a subquery came. The subquery agent found it with random queries, and it's fixed now.
- **`median` works,** also with `DISTINCT` and in groups, with 1.9 to 14 times less CPU time than in DuckDB on 8M rows. **One case is still too slow:** over a whole column of 10M floats, DataFusion takes 67 ms, and we take 200 to 400. The functions agent has that down to 24 ms, which comes with one of the next merges.
- **The last few kinds of subqueries work,** such as `(SELECT sum(a.x) FROM b)`, where the sum belongs to the outer query.
- **All 11 new TPC-H queries are faster than in both others:** they take 1.4 to 2.7 times less CPU time than the better of DuckDB and DataFusion. ([Numbers](research/20261225-subqueries-plan.md#all-other-subqueries-as-built))
- **TPC-H's Q6 didn't get slower after all.** On a single core, the old and the new version take the same time. The 30% were from the busy machine.
- **The faster range joins have to wait.** My full test run found that a query can crash while its order of joins is chosen, if it has a semi join without an equality and a `FULL JOIN` after several inner joins. GitHub has that bug as well since 08:01, but it's rare, and it's never a wrong result. The fix is there, and goes through all tests next.
- **Also next:** comparisons and casts for JSON, such as `n->'x' > 5`, with 4 to 14 times less CPU time than DuckDB on 14 queries. And sums with an inequality, such as `(SELECT sum(t.x) FROM t WHERE t.y < o.y)`: with 1M rows and 5,000 outer ones, a first version takes 29 ms, and DuckDB 15.5 s.

## 09:11: a type for JSON, step 1 of 3

- **Nested JSON has a type of its own now,** and you can get values out: `n->'x'`, `n->>'x'`, `n.x.y`, `n['x']`, `n->'$.list[1]'`, in any depth. It works in filters, groups, joins and subqueries.
- **`text::JSON`** works as well, and checks that the text is valid.
- **Reading JSON files without nested fields** is as fast as before, within 0.6%.
- **A choice for you to look at:** `n->>'x'::INTEGER` casts the field for us, while DuckDB casts `'x'`. With brackets, both do the same.
- **Next for JSON:** comparing fields that have several types, such as `m = 5`, and casts right from the field.

**Not merged yet, but close:**

- **Range joins** such as `l.v BETWEEN s.id AND s.id + 2` went from 18.6 s of CPU time to 0.27 s, and DuckDB takes 12.1. On the five queries that were measured, we take 2 to 46 times less than DuckDB now.
- **`median`** works, with 1.9 to 14 times less CPU time than in DuckDB.

[How the JSON type works](research/20261225-json-type-plan.md#the-first-step-as-built)

## 08:48: subqueries, and all of TPC-H

- **All 22 TPC-H queries run,** and all of them return the same as DuckDB. So do 61 of TPC-DS's 99, which are part of the tests now. The other 38 need `UNION` and the like (23), window functions (11), or `ROLLUP` (4).
- **Subqueries work nearly everywhere:** as values, with `EXISTS`, `IN`, `ANY` and `ALL`, in `ON`, as `LATERAL`, with a `LIMIT` for each outer row, nested to any depth, and also if they're only connected by an inequality.
- **5,000 random queries** match DuckDB, each run in four different ways.
- **Three rare kinds** are still missing, and `(SELECT a.x)` without a `FROM` crashes. All of that is written and being tested.
- **To check: TPC-H's Q6 may have got slower today,** by 5% in one measurement and 30% in another. The machine is too busy to say, so that's being measured more carefully.
- **Next:** `median`, which works and is in its last test run, and then `UNION`, `INTERSECT` and `EXCEPT`.

[How it works](research/20261225-subqueries-plan.md#all-other-subqueries-as-built)

## 08:24: `stddev` and the variance

- **`stddev`, `variance` and their variants work,** for whole numbers, decimals and floats, also with `DISTINCT` and in groups. All tests pass, and it's pushed.
- **They're more exact than the usual way** if values are close together but far from 0. For values around a billion, the error is 3e-13 instead of 5e-8. For whole numbers and decimals, the sums are exact unless the values are more than 2^32 apart.
- **How fast whole queries are** hasn't been measured yet.
- **Next to merge:** all other subqueries. That merge is being tested now. `median` is written, and its agent is testing it.

[Details](research/20261225-more-functions-plan.md#how-they-work)

## 08:01: the joins are right, and everything is pushed

- **Three wrong results in the new joins are fixed.** Besides the one with `EXISTS`, there were two where outer joins lost rows in special cases. All three were found by random tests, which got a lot harder: 1,439 random queries pass, each in 17 different orders, compared with DuckDB.
- **None of these was ever on GitHub.** Now everything is: all kinds of joins, casts from text, and our own zstd.
- **14 of TPC-H's 22 queries run,** with Q13 as the newest one. In the subquery agent's version, it's all 22, and 59 of TPC-DS's 99. That comes next.
- **Something to look at:** `ON a.x * 2 > b.y` calculates with 64 bits now, so it doesn't overflow like other calculations with 32-bit integers. An error would depend on the order of the join. A test had to change for that.
- **Next to merge:** `stddev` and the variance, which are done. `median` is being tested.

## 07:28: our own zstd is in

**Whole queries on zstd files take 1.34 times less CPU time than with the C library,** and none takes more. That holds at all compression levels that were tried, and for files from DuckDB and PyArrow.

- **We're ahead of DuckDB and DataFusion on all 33 queries,** by 1.38 to 2.82x. With the C library, some were ties.
- **The trick:** up to four blocks at once on one core. Within a block, each step has to wait for the one before, so the CPU has time for others. The same idea made our first Snappy version fast.
- **The C library is only used in tests now.**
- **A bug in our register allocator came up on the way:** a constant that only unreachable code uses could overwrite a parameter. It's fixed, and 390,000 random programs passed after that.

[All results](research/20261225-zstd-plan.md#results)

It's on `main`, but not pushed, because of the wrong result in the joins that's described below. The fix for that is being tested.

## 06:58: all kinds of joins, and casts from text

- **`LEFT`, `RIGHT`, `FULL`, `SEMI`, `ANTI` and `NATURAL JOIN` work,** in any mix, with any conditions. So do joins without an equality, such as `ON a.x < b.x`.
- **Most of them are faster than in both other engines,** by up to 3.2x. Inner joins didn't get slower.
- **We lose where there's no equality:** `ON a.x < b.x` takes us 52 ms, and DuckDB 30. The agent is working on that now.
- **Casts from text work,** also as `TRY_CAST`. The error names the value that couldn't be converted.
- **One bug found while merging:** a kernel for decimals could read 32 bytes before its own table, for text with exactly 16 digits before the point. Results were right, but it could have crashed. It's fixed.

**It isn't pushed yet, for two reasons:**

- **A wrong result in the new joins,** which the subquery agent's random tests found. If a table is marked by two joins with the same key, and one of them also has a range, rows with null there can lose their match in the other one. For example, with two `EXISTS` in the same `SELECT`. The fix is being tested.
- **One test fails,** but that's a mistake in the test, which sometimes can't make up another order for a join of nine tables.

## 06:26: an hour lost

**The machine ran out of memory, and nothing moved from 05:33 to 06:25.** I had started a fifth agent. Together, they ran six compilers and several large tests at once, which is too much for 15 GB. Builds of two minutes took 50.

That was my mistake, and I also noticed it late. Now only two builds or large tests run at the same time, and the others wait for their turn. Nothing is lost except for the time.

**Where things are:**

- **Subqueries:** all 22 TPC-H queries run in the agent's version, and 52 of TPC-DS's 99, all with DuckDB's results. That waits for the joins.
- **Joins:** all kinds work, also without an equality. The agent is testing, and merging the newest `main`.
- **Casts from text** are done, and being tested for `main`.
- **zstd:** our own decompressor is close to done.
- **The JSON type** has just started.

## 05:03: subqueries, `WITH`, `VALUES` and `SELECT 42`

**Every subquery that doesn't depend on the outer query works now:**

- **As a value,** such as `x > (SELECT avg(x) FROM t)`, also within each other. 40 levels are tested.
- **`EXISTS`,** and `FROM (SELECT ...)` with groups, `DISTINCT`, `ORDER BY` and `LIMIT`.
- **`WITH`,** also if a name is used several times. Then it's only calculated once.
- **`SELECT 42`** and `VALUES (1, 'a'), (2, 'b')`.

**How it works:** such a value is calculated first, and the rest is compiled after that, as if you had typed the number. So it can even skip row groups.

- **13 of TPC-H's 22 queries run,** after 11 before. I compared all 13 with DuckDB again, and they're the same.
- **All 362 tests pass,** among them 600 random queries with up to five levels.
- **Not measured yet:** whether very short queries got slower. The agent does that next.
- **Next:** `IN (SELECT ...)`, and subqueries that depend on the outer query. Most of the code is there already, but it needs the other kinds of joins first, which are close to done.

## 04:36: joining strings, `upper` and `lower`, and good news about zstd

- **`||`, `concat`, `upper`, `lower` and casts to text work,** also as keys, in filters, and after grouping. All 353 tests pass, and it's on `main`. How fast they are isn't measured yet.
- **One exception to our rules for errors:** `SELECT 'a' || (x + 1) ... ORDER BY y LIMIT 10` fails if `x + 1` overflows in any row, and not only in the 10 that are returned.
- **Our own zstd decompressor beats the C library.** Whole queries on zstd files are 1.33x faster on average, in a rough measurement with one thread. It decodes up to four blocks at the same time, because within a block, each step has to wait for the one before. It isn't merged yet: measurements with all cores and more tests are missing.
- **Joins:** outer, semi and anti joins already run in the agent's version, but aren't tested enough yet.
- **Next from the functions agent:** casts from text, which the JSON type needs.

## 03:57: the first functions, and subqueries are getting there

- **`abs`, `round`, `floor` and `ceil` work,** for whole numbers, decimals and floats. A filter such as `abs(x) < 5` can skip row groups, because it becomes a range. All 346 tests pass, and it's on `main`.
- **Subqueries that don't depend on the outer query** already run in the agent's version, up to five levels deep. 600 random queries gave no wrong result compared with DuckDB. They're not on `main` yet, because the full tests are still running there.
- **All kinds of joins** can be described in plans now, and the agent is building how they run.
- **`||`, `upper`, `lower` and casts to text** are nearly done.

## 03:06: joins are fast now

**We're faster than DuckDB and DataFusion on all 36 join queries,** by 1.3 to 4.4x. Some of them, in ms:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| 10M rows, all match one of 1M | 34 | 39 | 13.8 |
| Text keys | 204 | 240 | 100 |
| Two tables with 10M rows each | 155 | 162 | 115 |
| TPC-H's Q9 | 79 | 82 | 39 |

- **Our order is now at most 1.23 times slower than the best one** that we found, for TPC-H and the synthetic queries. A few were twice as slow before. The fix was simple: files say in their footers which keys they have, so tables with the same key can skip what the others don't have, before anything is read.
- **Your idea of merging filters into one kernel** was tried for lookups in small tables. It's up to twice as fast if most rows pass, but not all, and up to twice as slow if few do. So it isn't built. ([Numbers](research/20261224-joins-plan.md#tried-but-not-built))
- **All 340 tests pass.** I also read through the part where threads fill the same hash table without locks, and found nothing wrong.

These times are from a busy machine, so they're rough. [More about how it works](research/20261224-joins-plan.md#tables-and-lookups-as-built)

**Two new agents started:** one for the other kinds of joins (`LEFT JOIN` and so on, and joins without an equality), and one for subqueries. With zstd and the functions, that's four at once.

## 02:57: Parquet files with zstd can be read

- **It works everywhere where Snappy does:** both versions of pages, dictionaries, nulls, all types, and S3, though that was only tested with our own small server. The random Parquet files in the tests now have zstd as well.
- **With the C library for now,** which is one more dependency, `zstd-safe`. Its agent now measures how much time decompressing takes, and then tries our own.
- **Not measured yet:** how fast these queries are, and whether those with Snappy are as fast as before. They go through one more check per piece of a page, so I don't expect a difference.

## 02:25: everything on the list has a plan

- **[JSON type](research/20261225-json-type-plan.md):** `n->'x'`, `n.x`, `n->>'x'`, casts and comparisons, always as `JSON`. It should also work where DuckDB fails, for example `m = 5` if some rows have text in `m`.
- **[`UNION`](research/20261225-union-plan.md), `INTERSECT` and `EXCEPT`,** together with `SELECT 42`. `UNION ALL` won't store any rows. The others are groupings.
- **Found on the way:** DataFusion gets `INTERSECT ALL` and `EXCEPT ALL` wrong. ([Bugs](research/other_engine_bugs.md#datafusion))

You haven't seen the details of either, nor those for the functions and zstd below. If something looks wrong, it's easiest to change before it's built.

## 02:24: the order of joins is merged

- **The Join Order Benchmark takes 16.9 seconds** for all 113 queries, against 22.8 in DuckDB. We're faster on 97 of them.
- **Not perfect yet:** for 13 of 146 test queries, our order takes more than 1.5 times as long as the best one. Some of that should change with the faster lookups, so it's measured again after that merge.
- **All 327 tests pass,** and `main` is pushed.

[How it works, and all numbers](research/20261224-joins-plan.md#the-order-as-built)

## 02:18: two new agents

- **Functions:** `||`, `upper`, `lower`, `round`, `abs`, `median`, `stddev`, and casts to and from text. ([Plan](research/20261225-more-functions-plan.md))
- **zstd:** first with the C library, then a try at our own. ([Plan](research/20261225-zstd-plan.md))

Neither touches the joins, so they don't have to wait. The agent for the join tables and lookups is still running as well.
