# Optimizer: detailed plan

Kuba asked for this plan on 2026-12-25, and to go beyond what others do instead of only following them.

**Status:** proposed, and waiting for Kuba. There are three [questions](#questions). Nothing of it is built, apart from an [experiment](#what-its-worth) that isn't merged. The design is from Claude, unless it says something else.

## In short

- **We have most of the usual rules already,** but [spread over the compiler](20261223-query-optimizer.md#what-exists). Each one only sees its own part of a statement.
- **All of them become two walks over the whole statement:** one collects facts from the tables upwards, and the other one passes down what's really needed. A new optimization is then usually one more fact or need, and not one more pass.
- **What depends on the data is decided while the query runs,** from exact numbers and not from estimates. Planning takes 0.1 ms, so we can plan again whenever a part is finished.
- **A decision that turns out wrong must be cheap.** Where that's possible, a query tries something on its first rows, and stops if it doesn't pay off.
- **It's tested on 44,000 queries that we didn't write,** from [SQLStorm](#a-test-that-we-cant-overfit-to). A first sample shows that we need it: we're slower than DuckDB in 27 of 108 queries there, compared with 14 of 608 in our own benchmark.

## Why now

### On queries that we've never seen

We tried 304 random queries from SQLStorm on 2026-12-25, over the data of TPC-H, TPC-DS and the Join Order Benchmark. 127 of them run. Most of the others need window functions, which are being built. The others are `string_agg`, `WITH RECURSIVE`, and a few rare functions.

| Data | Compared | Against DuckDB, on average | Slower | All together |
|---|---|---|---|---|
| TPC-H | 43 | 1.4x faster | 13 | 10.2 instead of 12.9 s |
| TPC-DS | 48 | 1.7x | 13 | 2.4 instead of 2.7 s |
| Join Order Benchmark | 17 | (many have no rows) | 1 | 2.8 instead of 10.2 s |

- **The machine was busy,** and both engines ran at different times. So this is rough, but the largest gaps are 5x.
- **The number of rows was the same** in all 108. The values weren't compared yet.
- **What's slow is mostly one pattern:** several tables are joined with hardly any filter, then grouped, and only the first 10 groups are needed. DuckDB [groups rows before the join](#grouping-before-a-join) there. The worst query takes us 2.5 s, and DuckDB 0.5.

### What it's worth

The agent for the slower queries built a part of this as an experiment, or wrote the better query by hand. CPU time in ms:

| | Now | Better plan | DuckDB |
|---|---|---|---|
| A filter on a key in `HAVING` | 64 | 2 | 3 |
| A `WITH` that's used twice, with filters | 75 | 3 | 5 |
| TPC-DS's Q11, the same | 415 | 213 | 201 |
| `SELECT DISTINCT` over a join, 160 matches for each row | 380 | 41 | 1,868 |
| `count(DISTINCT)` over a join | 134 | 74 | 401 |
| TPC-DS's Q27, a `WITH` calculated once | 150 | 65 | 148 |

Source: `local/experiments/optimizer/variants.py`, which has 13 of these pairs

## What others do

### Many passes, one after the other

- **DuckDB 2.0.1 has 47,** and runs some of them twice. DataFusion 56 has 26 rules, and goes through all of them up to 3 times.
- **Only a few matter much.** We turned off one pass of DuckDB at a time, and ran TPC-DS:

| Without | CPU time | Queries over 1.5x slower |
|---|---|---|
| Moving filters, the join order, or unused columns | Didn't finish within 12 to 45 s, instead of about 3 | |
| Filters from one side of a join for the other | 1.19x | 17 of 99 |
| Filters into a `WITH` | 1.10x | 3 |
| 10 others, one at a time | 1.01 to 1.03x | 0 to 3 |

- **Four more** didn't finish within 12 s either: simpler outer joins, simpler expressions, and two ways to store less. That may only be because the machine was busy at that moment.
- **TPC-DS doesn't show everything.** Grouping before a join is one of the 10, with 1.03x there. But in one query of SQLStorm, DuckDB takes 0.6 s with it, and more than 2 without.

Sources: DuckDB's [`optimizer.cpp`](https://github.com/duckdb/duckdb/blob/v2.0.1/src/optimizer/optimizer.cpp), `SELECT * FROM duckdb_optimizers()`, and `optimizer.rs` in the crate `datafusion-optimizer`

### Conditions that move in all directions

[Levy, Mumick and Sagiv](https://patents.google.com/patent/US5659725) described in 1994 how to do this for a whole statement: first pull all conditions up, then push them down, and then remove those that are checked twice. Conditions can also go through a grouping. For example, `max(x) > 50` means that rows with `x <= 50` don't matter, if there's no other aggregate. An agent read parts of the patent. The [paper](https://www.vldb.org/conf/1994/P096.PDF) couldn't be downloaded.

### `WITH` that's used several times

- **Filter it by what any of its uses needs,** combined with `OR`. DuckDB and Orca do that. PostgreSQL 18.7 doesn't, which we tried.
- **Once or for each use:** neither is always right. In the 34 queries of TPC-DS where it mattered to Orca, calculating it for each use was 44% slower on average, and up to 4x. But never doing so cost up to 2x in Q11 and Q31. Orca decides by estimated costs. ([El-Helw et al. 2015](http://www.vldb.org/pvldb/vol8/p1704-elhelw.pdf), sections 6.3 and 10.3)

### Estimates are the weak point

- **Wrong estimates cause most bad plans,** and not the formulas for costs, or how many plans are tried. In SQLStorm, DuckDB and PostgreSQL are wrong by at least 100 times for most operators that have 8 or more others below them. ([Leis et al. 2025](http://www.vldb.org/pvldb/vol18/p5531-viktor.pdf), [Schmidt et al. 2025](http://www.vldb.org/pvldb/vol18/p4144-schmidt.pdf), section 4.2)
- **Running a part first, and then planning again,** works well in research. In SQL Server, it took 40 real queries from 2,589 to 1,771 s. If the stored rows go right into the hash table that the join needs anyway, that only costs about 1%. ([Neumann and Galindo-Legaria 2013](https://dl.gi.de/server/api/core/bitstreams/21ab6b60-03a3-460f-ae89-3b8775c9f1e7/content), section 6)
- **Going by a complete first plan is a mistake,** because that one can be wrong already. Taking small parts of the query first, and planning again after each, came within 4% of an optimizer that knows all numbers. ([Zhao et al. 2023](https://people.iiis.tsinghua.edu.cn/~huanchen/publications/querysplit-sigmod23.pdf), introduction)
- **Leis et al. expect a combination** of planning before and while a query runs. The engines that we compare with only do a little of that.

## Where we can go further

| | Others | Ours |
|---|---|---|
| **Structure** | Dozens of passes, each with its own walk | Two walks with everything at once |
| **Decisions about data** | From estimates, before the query runs | From exact numbers, once a part is finished |
| **Planning again** | Rarely, because it's expensive | After each part. It takes 0.1 ms |
| **What a finished part tells** | Mostly filters for joins | Number of rows, smallest and largest values, whether keys are unique, whether there are any rows at all |
| **Wrong decisions** | Stay until the end | Are noticed after the first rows, where possible |

**Why this suits us:** our joins store all tables but one, one after the other, and the order is already chosen while the query runs. So the exact numbers cost nothing. We'd extend this from the order of joins to all other decisions.

Whether nobody else does it like that, we haven't checked beyond DuckDB, DataFusion and these papers.

## How it works

### Two walks

A statement is a list of [queries that read each other's results](20261225-subqueries-plan.md), where later ones read earlier ones. That's the order for both walks.

**Up, from the tables: facts.** What's always true for the rows of each query:

- which columns together are unique
- which columns are decided by others, such as the name of a customer by its number
- bounds of values, and whether they can be null. That exists.
- the most rows that there can be. That exists.
- columns that are constant, such as the `'s'` that tells the sides of a `UNION ALL` apart
- conditions that all rows pass

**Down, from the result: needs.** What a query has to deliver, for all of its uses together:

- **which columns.** That exists.
- **which rows:** the conditions of all uses, combined with `OR`. If one use has none, there's none.
- **whether duplicates matter.** They don't below `DISTINCT`, `IN`, `EXISTS`, `min`, `max`, `count(DISTINCT)`, and `UNION`, `INTERSECT` and `EXCEPT` without `ALL`. They do below `sum`, `count`, `avg`, `LIMIT` and window functions.
- **how many rows,** for a `LIMIT`
- **whether the order matters**

### What follows from them

| Optimization | From | Exists |
|---|---|---|
| Filters go through subqueries, groupings, `UNION`, windows, and into a `WITH` | which rows | mostly |
| `HAVING` on keys is checked before grouping | which rows | |
| A join only looks for the first match, if nothing else is needed of the table | duplicates, columns | only for a direct `EXISTS` |
| A `LEFT JOIN` whose columns nobody reads disappears | columns, unique keys | |
| `DISTINCT` over rows that are unique already disappears | unique columns | |
| Keys of a grouping that others decide aren't compared | decided columns | |
| A side of a `UNION ALL` that can't have any rows disappears | constant columns, conditions | |
| Sorting in a subquery disappears if nobody needs the order | order | partly |

**Each optimization is a small function of its own,** which reads facts and needs and changes the plan. All of them are in one folder, `crates/compiler/src/optimizer/`, and what exists already moves there.

**Some things come before both walks,** because everything else relies on them: constants are calculated, simple subqueries are merged, outer joins become inner ones where that's the same, and joins that have to run on their own are split off. The last one happens twice today.

### Decided while the query runs

Planning only says what's possible. Which one it is, is decided from what's known at that moment:

- **The order of joins.** That exists.
- **A `WITH` once, or for each use:** if the uses need few of the same rows, or if it's only a cheap scan, then for each use.
- **Filtering a subquery by the tables around it.** That exists for a subquery that's used once. Q95 needs it for a `WITH` that's used twice: DuckDB only looks at the 147 orders that are left.
- **Grouping before or after a join,** see below.

**After each part, the rest is planned again** with what's known now. If a finished table has no rows, everything that's joined with it disappears. If its key turned out to be unique, a join by it can't make more rows. If all rows have the same value in a column, it's a constant.

### Grouping before a join

```sql
SELECT p_name, sum(l_quantity) FROM part JOIN lineitem ON p_partkey = l_partkey JOIN partsupp ON ... GROUP BY p_name
```

Here, `lineitem` can be grouped by `l_partkey` first. Then there's one row for each part instead of 30, which is looked up in the other tables, and the sums are put together at the end.

- **It's a large gain or a large loss.** For [Fent and Neumann 2021](https://vldb.org/pvldb/vol14/p2383-fent.pdf), it made TPC-H's Q13 over 2x faster, and Q17 over 10x slower. (An agent read this.) DuckDB decides it from estimates.
- **We can try it without much risk.** Our `GROUP BY` already starts with a small table for each thread, and stops grouping if few rows share a group. The same works in front of a join: if the first rows don't get fewer, the thread passes them on as they are. So a wrong guess only costs these first rows.
- **The other half is for the largest table:** if the keys are columns of a table that's looked up, grouping by the number of its row is enough, and its texts are only read at the end. The agent for the slower queries builds that already. By hand, it takes 131 instead of 528 ms of CPU time in one case.

## A test that we can't overfit to

[SQLStorm](https://github.com/SQL-Storm/SQLStorm) has 17,000 queries for TPC-H's tables, 15,000 for TPC-DS's, and 12,000 for the Join Order Benchmark's, all written by a language model. Its authors, who also made the Join Order Benchmark, want to make overfitting harder with it. It's under the MIT license. Before its authors used it, 116 of its queries crashed their own engine Umbra, and none did after.

- **Not all queries make sense.** Its authors looked at 100 of them. 53 were right, 34 nearly right, and 13 wrong, such as with missing conditions for a join.
- **For results:** compared with DuckDB, and with PostgreSQL where they differ. According to the paper, 5,664 of the 18,251 queries for its own data return something else in each engine, such as with a `LIMIT` and rows that are equal.
- **For speed:** a part of the queries stays aside. We only look at the total for these, and never at a single one. They show whether something helps in general.

**Every optimization can be switched off,** also single ones. Random queries then have to return the same with any of them, which finds mistakes without another engine. That's similar to what [Rigger and Su](https://arxiv.org/abs/2007.08292) did, who found 51 bugs in optimizers of other databases by rewriting queries so that these couldn't optimize them. (abstract only)

## Steps

| | What | Why in this order |
|---|---|---|
| **0** | SQLStorm as a test and a benchmark, with a part that stays aside | Shows what matters, before anything is built |
| **1** | The new structure with both walks. Everything that exists moves there, and nothing gets faster | The largest risk, so without anything new |
| **2** | Which rows are needed: `WITH`, `HAVING`, sides of a `UNION ALL` | There's an experiment that works |
| **3** | Duplicates, unique and decided columns | Needs the structure |
| **4** | Grouping before a join | Probably the largest gain on unseen queries |
| **5** | Deciding and planning again while a query runs | Needs all of the others |

- **Step 0 can start now,** because it changes nothing in the engine.
- **Steps 1 to 3 are for a single agent,** once the three that are running now are done. They change the same code.
- **Step 4 could go to a second one,** because most of it is in the runtime.

## Goals

- **On SQLStorm, slower than DuckDB in at most 5%** of the queries, and never by more than 1.5x, except for very short ones.
- **All 13 pairs of the experiment** take at most 1.2 times as long as written by hand.
- **Planning stays below 0.3 ms for half of TPC-DS's queries.** Today it's 0.1, and at most 0.8. Parsing takes about as long.
- **No older query gets slower,** and nothing returns other results.

## Not included

- **E-graphs, or a search through many plans by costs.** We [decided](20261223-query-optimizer.md#rules-first-e-graphs-maybe-later) against e-graphs for now, and the papers say that estimates matter more than searching.
- **Several join orders for parts of the same table,** for values that come very often. ([He et al. 2025](https://arxiv.org/abs/2510.25684), only the introduction)
- **Remembering anything from one query to the next.**

## Questions

1. **Can we use SQLStorm like this?** It's 270 MB of queries in `local/`, and we already have the data. Its own dataset, from Stack Overflow, would be another 1 GB, and has much more text. I'd add that one later.
2. **May an error disappear because of a filter?** Today, a sum that doesn't fit into 64 bits is an error, [even if `HAVING` would remove its group](../clarifications.md#code-generation). If a condition on a key is checked before grouping, that group is never added up, and there's no error. I'd allow that, as you did for joins. PostgreSQL moves such conditions as well.
3. **Should step 0 start right away?** I'd do that myself, next to the three agents.
