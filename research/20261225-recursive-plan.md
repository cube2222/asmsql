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

**The first step works** since 2026-12-27: right results, with each round as a query of its own.

- **The second part is a template.** Nothing but types is known about the last round there. For each round, the planner makes a copy that reads the stored last round with its exact numbers, and rules can change it again. What doesn't depend on the last round runs once, and stays stored.
- **With `UNION`,** a round only has the rows that aren't there yet. That still reads all rows in each round, so many rounds are slow.
- **A `LIMIT` outside stops an endless recursion,** also with a filter, a join, `DISTINCT` or `EXISTS` in between. It's tried whenever there are twice as many rows as the last time. An error in a later round only counts if the rows before it weren't enough.
- **A calculation that can fail is always done,** also if nobody needs its result. Otherwise, `SELECT count(*)` over a recursion that only ends with an overflow would never end. That's an exception to the [rule about errors](../clarifications.md#code-generation).
- **What Claude chose:** the name within a subquery in an expression, such as in `NOT IN`, and on the right side of `EXCEPT`, is an error as in PostgreSQL. `DISTINCT` and window functions in the second part are about a single round. A decimal gets 18 digits right away, and a plain `NULL` in the first part takes its type from the second one.
- **Tested with** random trees and graphs, and with 209 open recursive queries of SQLStorm: 169 ran, 147 return the same as DuckDB, and none returns something else. For the other 22, there was nothing to compare with.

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
