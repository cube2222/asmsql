# `WITH RECURSIVE`: detailed plan

Kuba asked for this plan on 2026-12-25.

**Status:** Kuba agreed to it on 2026-12-25, with his [choices](#choices). It's built after the [optimizer](20261225-optimizer-plan.md), at the same time as [lists](20261225-lists-plan.md). (Kuba) The design is from Claude.

## What queries use

In the 4,713 open queries of [SQLStorm](20261225-optimizer-plan.md#how-we-dont-overfit), 495 say `WITH RECURSIVE`:

- **201 never refer to themselves,** so they aren't recursive. They only need the keyword to be accepted, which comes with the [small functions](20261225-string-agg-plan.md#the-other-functions) already.
- **All of the other 294 use `UNION ALL`.** 229 have a column that counts the levels, and 100 stop at some level. 13 put a path together as text.

Typical uses, from Claude's experience: trees such as employees with their managers or parts of parts, connections in a graph, and series of numbers or days.

## What others do

**The rule is the same everywhere.** The first part runs once. Then the second part runs again and again, and each time, the name stands for the rows of the round before. It ends when a round has no rows. With `UNION` instead of `UNION ALL`, rows that came before are left out, so it also ends in a graph with cycles. ([PostgreSQL](https://www.postgresql.org/docs/current/queries-with.html), section 7.8.2)

Tried on 2026-12-25 with PostgreSQL 18.7, DuckDB 2.0.1 and DataFusion 56.0.0:

| In the second part | PostgreSQL | DuckDB | DataFusion |
|---|---|---|---|
| An endless recursion with a `LIMIT` outside | Stops | Stops | Stops |
| `max(n)` over the recursion | Error | Works, and goes on with null forever | The same |
| The name twice, such as in a join | Error | Works | Error |
| On the right side of a `LEFT JOIN` | Error | Works | Works |
| Another type, such as `n + 0.5` for an integer | Error, suggests a cast | Rounds without a word: 1, 2 | Error, suggests a cast |

**How fast DuckDB is:** version 2.0 keeps hash tables of tables that don't change between rounds, and runs small rounds on a single thread. For 1M connections between 100,000 points, that took a query from 4.05 to 0.095 s. ([DuckDB, 2026](https://duckdb.org/2026/08/25/how-duckdb-runs-recursive-ctes-faster), read by an agent) On our machine, a million rounds with one row each take it 5.2 s, or 5 µs each. That was with four agents running, so it's rough.

## How it works

1. **The second part is a query like any other,** in the [program](20261225-subqueries-plan.md) of a statement. One of its tables is the last round. So joins, filters and everything else work at once.
2. **Its code is compiled once.** The rows of a round always have the same types. But their bounds aren't known, because `n + 1` grows, so calculations are checked for overflow.
3. **Tables that don't change are stored once,** with their hash tables, and all rounds look up in them.
4. **With `UNION`,** all rows so far are in a hash table, as for `DISTINCT`. Only new ones go into the next round.
5. **All rows go into the result,** round after round. An outer `LIMIT` stops the recursion.

**Each round decides for itself,** with the [optimizer's](20261225-optimizer-plan.md#while-the-query-runs) planning between parts:

- **Few rows:** look them up in the stored table, on a single thread, without waking the others.
- **Many rows:** as a normal join, with all threads.
- **What was measured in the last rounds** helps with the next one.

### Recursion as a loop

**If the second part only calculates and filters, the whole recursion becomes a loop in machine code.** That's the case for series of numbers or days. There's nothing to schedule between rounds, so a round could take some nanoseconds instead of microseconds. The same may work for a single thread that looks up a few rows in a finished hash table, which would be the usual walk through a tree. As far as we know, DuckDB doesn't do that, because it isn't compiled.

## As built

**Everything in the plan works** since 2026-12-27. First, each round was a query of its own, and since the same day, most recursions run as a queue.

### Rounds that are planned

That's for recursions that need whole rounds, such as those with `DISTINCT`, a window function, or their own name twice in the second part. It's also how the others start, see below.

- **The second part is a template.** Nothing but types is known about the last round there. For each round, the planner makes a copy that reads the stored last round with its exact numbers, and rules can change it again. What doesn't depend on the last round runs once, and stays stored.
- **With `UNION`,** a round only has the rows that aren't there yet. That reads all rows in each round, so many rounds are slow here.
- **A `LIMIT` outside stops an endless recursion,** also with a filter, a join, `DISTINCT` or `EXISTS` in between. It's tried whenever there are twice as many rows as the last time. An error in a later round only counts if the rows before it weren't enough.
- **A calculation that can fail is always done,** also if nobody needs its result. Otherwise, `SELECT count(*)` over a recursion that only ends with an overflow would never end. That's an exception to the [rule about errors](../../clarifications.md#code-generation).
- **What Claude chose:** the name within a subquery in an expression, such as in `NOT IN`, and on the right side of `EXCEPT`, is an error as in PostgreSQL. `DISTINCT` and window functions in the second part are about a single round. A decimal gets 18 digits right away, and a plain `NULL` in the first part takes its type from the second one.
- **Tested with** random trees and graphs, and with 209 open recursive queries of SQLStorm: 169 ran, 147 return the same as DuckDB, and none returns something else. For the other 22, there was nothing to compare with.

### All rounds as a queue

**If each new row only needs a single one of the last round, it makes no difference where a round ends.** That's the case if the second part reads the recursion once, and only filters, calculates and looks up other tables. So all rows are a queue:

```text
                     ┌──────── new rows ─────────┐
                     ↓                           │
rows: [ done │ next ones ]  ──→  filters, lookups, calculations
```

- **The code is compiled once,** and the other tables stay there with their hash tables. Nothing but types is known about the rows, so all calculations are checked.
- **A few rows run on a single thread,** without waking up others. More than about 0.2 ms of work is split between all of them, and the new rows come in the same order as with rounds.
- **With `UNION`,** a hash table that stays has the numbers of all rows so far, with 8 bytes for each.
  - From 32,768 new rows on, all threads find out at the same time which of them are known. A single one then adds the others in order.
- **All rows are stored in chunks of 128K,** as in every other stored table. So they never have to be copied to a larger place, which had taken up to 1.6 times the memory.
- **All limits are in `RoundOptions`,** so that random tests with small tables also get to the ways for large ones.
- **Series,** where the second part only filters and calculates, go from one round to the next within generated code.
- **At the start, rounds are planned one by one,** until they took as long as storing the other tables probably would. Otherwise, few rows over a large table would take up to 7 times as long. The price is up to 1.95 times the time of the better way, in the worst of 14 queries.
- **Conditions from outside** about a column that every round passes on as it is are checked in the first part already.

**A recursion that certainly never ends is an error right away.** If its second part doesn't use any column of the last round, every row makes the same number of new ones, so there's never a round without any. That's only checked where each row comes from a single one of the last round, and not if something outside could have enough rows, such as a `LIMIT` or `EXISTS`. Before, such a query only ended at the memory limit, after about half an hour with 7.8 GB (calculated), because nothing is stored if nobody reads a column. Kuba agreed to that on 2026-12-27, as long as there are no false positives.

**So it's only an error if the result really needs the rows** (`optimizer/endless.rs`). Nothing of this starts before a recursion has turned out to have no end:

- **If nothing could match,** because the tables that are joined with it have no rows left, the recursion is left out.
- **If only a value depends on it,** as in `CASE WHEN x > 5 THEN (SELECT count(*) FROM r) END`, only rows that need the value fail.
- **What's left:** a few rare forms where PostgreSQL still has a result. A constant from the recursion that's compared (`x IN (SELECT 6 FROM r)`), a subquery that fails before it's known that no row needs it, `HAVING` over an outer join with the recursion, and a `max` that depends on the outer row by an inequality. In random queries that are made for this, that's 18 of 197 errors.
- **Tested with** 87 fixed queries, with PostgreSQL's results wherever it finishes, and 47,008 results of random ones.

**Strings count towards the limit since 2026-12-27.** Before, a recursion that doubles a text took 1.6 GB with a limit of 1,000 MB, and 1.1 GB since then (one run each).

Best of 9 runs in ms on a Graviton5 with 4 cores, from 2026-12-27:

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| A series, 100,000 rounds | 286 | 3,392 | 0.5 | over 500x |
| A chain, 5,000 rounds over 20,000 rows | 1,446 | 989 | 2.5 | about 400x |
| Many series at once | 36 | 17 | 5.2 | 3.3x |
| All descendants | 789 | 103 | 41.9 | 2.5x |
| Descendants of one | 406 | 32 | 7.0 | 4.6x |
| Paths through a tree | 872 | 153 | 29.9 | 5.1x |
| `UNION`, everything reachable in a graph | 116 | 23 | 8.4 | 2.7x |
| `UNION`, many small rings | 437 | fails | 19.1 | 23x |

**Only the chain was measured in all three at the same time.** The other times of DuckDB and DataFusion are older, and DuckDB took 0.79 times as long when a few of its queries ran again. So our lead may be about a fifth smaller there.

Source: `cargo bench -p cli -- "recursion, "`

### What isn't covered

From the last report of the agent that built it:

- **The order of rows can change from run to run,** if the recursion looks up rows in large tables. How many rounds are planned one by one at the start depends on measured time, and those return the rows of a join in another order. 12 runs of one query gave two different orders. So a `LIMIT` without `ORDER BY` can return other rows each time. We don't [promise an order](../../clarifications.md#order-of-rows) for joins, and Kuba decided on 2026-12-27 that this is fine here as well.
- **Recursions with the name twice,** or with `DISTINCT`, a window function or a `LIMIT` inside, are still planned round by round. What a round costs there wasn't measured.
- **The limits come from this machine,** such as 3 ns for storing a row. Nothing was tried on the M4 or macOS.

**On SQLStorm's open recursive queries,** none of the results differs from DuckDB's: 165 are the same, and for 59, there's nothing to compare with. 43 of these are on the data of the Join Order Benchmark, where DuckDB ran out of memory in most of those that the agent looked at. We're slower than DuckDB in three of them: tpch/30216, tpch/34176, and job/34468 (3.2 against 0.8 s). Another one, tpcds/24335, doesn't finish within 60 s, because of a `LEFT JOIN` and not of its recursion.

## Steps

1. **Right results:** rounds as separate queries, `UNION` and `UNION ALL`, `LIMIT`, and clear errors.
2. **Stored tables stay,** and small rounds run on one thread.
3. **Loops in machine code.**

## Testing

- **Random recursive queries against DuckDB:** trees, graphs with cycles, no rows, one row in each round, and one huge round.
- **A simple version** that runs each round as a query of its own, compared with the fast ones.
- **It has to stop:** with a `LIMIT`, when it's cancelled, and when memory runs out.

## Goals

- **Faster than DuckDB** on trees, on graphs with small and large rounds, and at least 20 times faster for series of numbers.
- **The time for a round** doesn't depend on the size of the tables, if it only has a few rows.

## Not included

- **`SEARCH` and `CYCLE`,** which PostgreSQL has for the order of rows and for cycles. They need lists for the paths, so they could come later.
- **`USING KEY`,** which only DuckDB has. Rows with the same key replace each other there, which helps with shortest paths.
- **Several recursive queries that refer to each other.**

## Choices

Kuba decided on 2026-12-25:

1. **Aggregates over the recursion, and having it on the inner side of an outer join,** are errors in the second part, as in PostgreSQL. In DuckDB, `max(n)` never ends. The name can be used twice, as in DuckDB.
2. **Another type in the second part** is an error that suggests a cast, as in PostgreSQL and DataFusion.
3. **`SEARCH`, `CYCLE` and `USING KEY`** are left out. None of the open queries of SQLStorm has them.
