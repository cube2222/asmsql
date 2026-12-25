# `WITH RECURSIVE`: detailed plan

Kuba asked for this plan on 2026-12-25.

**Status:** proposed, with three [questions](#questions). It's built after the [optimizer](20261225-optimizer-plan.md), at the same time as [lists](20261225-lists-plan.md). (Kuba) The design is from Claude.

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

## Questions

1. **What's allowed in the second part?** I'd do the same as PostgreSQL for aggregates and the inner side of outer joins, which is an error. DuckDB's result for `max(n)` never ends, and that's easy to miss. But I'd allow the name twice, as DuckDB does, because it's clear what it means.
2. **Another type in the second part:** I'd make it an error that suggests a cast, as PostgreSQL and DataFusion do. DuckDB rounds 1.5 to 2 there.
3. **Is it fine to leave out `SEARCH`, `CYCLE` and `USING KEY`?** None of the open queries has a cycle clause or needs one.
