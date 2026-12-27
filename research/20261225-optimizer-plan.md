# Optimizer: detailed plan

Kuba asked for this plan on 2026-12-25, and to go beyond what others do instead of only following them.

**Status:** Kuba agreed to the second version on 2026-12-25. It's done since 2026-12-27. Step 6 needed nothing more: a part of it came with step 4, and [larger samples](20261223-query-optimizer.md#tried-larger-samples) don't pay off. What exists is in the [optimizer note](20261223-query-optimizer.md#what-exists), and what it brings in the [results](20261225-benchmark-results.md#after-the-first-half-of-the-optimizer). So far, there's only an [experiment](#what-its-worth) that isn't merged. The design is from Claude, unless it says something else.

## In short

- **All rules are in one place,** which looks at the whole statement. We had most of the usual ones before, but spread over the compiler, and each one only saw its own part. ([What exists](20261223-query-optimizer.md#what-exists))
- **A query is planned again and again while it runs.** After each finished part, we know exact numbers instead of estimates. And within a long part, we measure what's fast, and switch.
- **A wrong decision must stay cheap.** Trying something may cost a few percent, and never more.
- **How long planning may take depends on the query.** Up to 1 or 2 ms are mostly fine if the query gains more than that (Kuba), and a query of 10 s can get much more.
- **Sources say what they can do.** Files are cheap to read twice, but a remote PostgreSQL isn't. So no decision may rely on that without asking.
- **It's tested on 44,000 queries that we didn't write,** from [SQLStorm](#how-we-dont-overfit), most of which we never look at. A first sample on a busy machine looked bad, with 27 of 108 queries slower than in DuckDB. On a quiet one, with windows and `string_agg`, it's [5% of 859](20261225-benchmark-results.md#on-queries-that-weve-never-seen), and 3% are more than 1.5x slower. So what's left are a few large gaps, of up to 80x.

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

**A second sample,** later on the same day, with the script and 400 other queries: 175 run, and 166 were compared, now with all values. 153 return the same. The other 13 have a `LIMIT`, where both can be right if several rows are equal, so that has to be checked again. We were slower in 14% of them. But DuckDB had little memory in that run, so this isn't better proof than the first one.

**Four open queries where DuckDB is much faster.** Three are from 317 with `string_agg` or new functions that an agent ran on 2026-12-26. 18 of them took us too long, but in the other 15, DuckDB was slower, or failed as well. The last one is from the [careful benchmark](20261225-benchmark-results.md#on-queries-that-weve-never-seen):

| | DuckDB | Ours | Why, from reading the query |
|---|---|---|---|
| tpch/26230 | 113 ms | over 10 s | A condition about `part` and `supplier` together, which no row passes. It's a `LIKE` on text that `WITH` puts together. We probably only check it after a join with `<`, which has billions of pairs. |
| tpcds/34955 | 132 ms | 1,003 | A subquery with `LIMIT 1` in the condition of a join |
| job/26895 | 482 ms | 1,260 | Groups by a number, and by long texts that depend on it |
| job/28498 | 14 ms | 1,229 | Puts the texts of all movies together, although only a few are left after the joins. The rows outside should filter what's grouped, as in TPC-DS's Q95. |

The optimizer has solved most of this since 2026-12-27: job/28498 takes 1.6 ms, and job/26895 141.

**One that's still open,** tpch/32149, takes DuckDB 94 ms, and ours was stopped after 5.4 s. An agent found it with `WITH RECURSIVE`, but that isn't the reason:

```sql
SELECT ... FROM small AS s
LEFT JOIN (SELECT k, sum(...) FROM a JOIN b ... GROUP BY k) AS t ON t.k IN (SELECT k FROM c JOIN d ... WHERE ...)
```

The condition of the `LEFT JOIN` is only about its right side. So it could filter `t` before the join, which makes no difference for the result. Where the time goes, nobody has looked at yet.

**A third sample, on a quiet machine,** shows a better picture: on 2026-12-26, we were slower in only 5% of 859 queries, and 3.1 times as fast [on average](20261225-benchmark-results.md#on-queries-that-weve-never-seen). So the optimizer is less urgent than it looked, but the few large gaps are still there.

**What was missing on 2026-12-25,** counted in the 4,713 [open queries](#how-we-dont-overfit), where one can miss several:

| | Queries |
|---|---|
| Window functions | 43.8% |
| `string_agg` | 18.5% |
| `WITH RECURSIVE` | 10.5% |
| `array_agg` | 1.7% |
| `replace`, `trim`, `concat_ws`, `current_date`, `left`, `position`, `lpad` and others | 0.1 to 1.1% each |

`WITH RECURSIVE` and window functions may be more common there than in practice, because some of the prompts asked for them.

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
| TPC-DS's Q14, the same | 468 | 231 | 300 |
| An `INTERSECT` of three joins with many duplicates, which each side drops first | 123 | 61 | 141 |
| TPC-DS's Q22, a `ROLLUP` over texts of `item`, grouped by item first | 137 | 35 | 102 |

The last three were added on 2026-12-26, on a quiet machine.

Source: `local/experiments/optimizer/variants.py`, which has 16 of these pairs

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
- **Leis et al. expect a combination** of planning before and while a query runs.

### Planning again while a query runs

**After a part is finished:**

- **Databricks does it in production,** for all queries. Single queries of the TPC benchmarks got up to 25x faster, and whole benchmarks up to 1.7x. If a finished part has no rows, everything that depends on it disappears, and parts that aren't needed anymore are cancelled. ([Xue et al. 2024](https://www.vldb.org/pvldb/vol17/p3947-bu.pdf), sections 1, 4.3 and 5.2)
- **In SQL Server,** it took 40 real queries from 2,589 to 1,771 s. If the stored rows go right into the hash table that the join needs anyway, that only costs about 1%. ([Neumann and Galindo-Legaria 2013](https://dl.gi.de/server/api/core/bitstreams/21ab6b60-03a3-460f-ae89-3b8775c9f1e7/content), section 6)
- **Going by a complete first plan is a mistake,** because that one can be wrong already. Taking small parts of the query first, and planning again after each, came within 4% of an optimizer that knows all numbers. ([Zhao et al. 2023](https://people.iiis.tsinghua.edu.cn/~huanchen/publications/querysplit-sigmod23.pdf), introduction)

**In the middle of a part:**

- **SkinnerDB** has no estimates at all. It changes the join order many times each second, puts the results of all orders together, and prefers those that got further. That needs an engine built for it. ([Trummer et al. 2019](https://arxiv.org/abs/1901.05152), introduction)
- **POLAR** adds other orders for the lookups to DuckDB, and sends most rows through the best one. It's up to 9x faster, and never more than 7% slower, because it has a budget for trying. ([Justen et al. 2024](https://www.vldb.org/pvldb/vol17/p1350-justen.pdf), abstract and section 2)

**A trap:** exact numbers for one plan make all plans look better that nobody has measured yet. IBM called that "fleeing from knowledge to ignorance". So we should compare measurements with measurements. (Leis et al. 2025, section 4.4)

## Where we can go further

| | Others | Ours |
|---|---|---|
| **What's decided while it runs** | The join order, or how a join works | Everything that depends on data |
| **From what** | Numbers of rows | Rows, facts such as unique keys, and measured time |
| **When** | After a part, or in the middle of one | Both |
| **Code** | Interpreted, or compiled once | Compiled for what's known by then |

**Why this suits us:** our joins store all tables but one, one after the other, so the exact numbers cost nothing. Planning only takes 0.1 ms. And code is compiled for each part when it starts, so it can use everything that's known at that moment.

Whether nobody else does it like that, we haven't checked beyond the engines and papers in this note.

## Before the query runs

### Facts and needs

A statement is a list of [queries that read each other's results](20261225-subqueries-plan.md), where later ones read earlier ones.

**Facts go up, from the tables.** They are always true for the rows of a query:

- which columns together are unique, and which ones are decided by others, such as the name of a customer by its number
- bounds of values, whether they can be null, and the most rows that there can be. These exist.
- columns that are constant, such as the `'s'` that tells the sides of a `UNION ALL` apart
- conditions that all rows pass

**Needs go down, from the result.** It's what a query has to deliver, for all of its uses together:

- **which columns.** That exists.
- **which rows:** the conditions of all uses, combined with `OR`
- **whether duplicates matter.** They don't below `DISTINCT`, `IN`, `EXISTS`, `min`, `max`, `count(DISTINCT)`, and set operations without `ALL`. They do below `sum`, `count`, `avg`, `LIMIT` and window functions.
- **how many rows,** for a `LIMIT`, and whether their order matters

**Ideally, that's one walk up and one down.** But that isn't a goal in itself. (Kuba) If something changes that another rule could use, both run again, until nothing changes or the [time for planning](#how-long-planning-may-take) is over.

### What follows from them

| Optimization | From | Exists |
|---|---|---|
| Filters go through subqueries, groupings, `UNION`, windows, and into a `WITH` | which rows | yes |
| `HAVING` on keys is checked before grouping | which rows | yes |
| A join only looks for the first match, if nothing else is needed of the table | duplicates, columns | yes |
| A `LEFT JOIN` whose columns nobody reads disappears | columns, unique keys | yes |
| `DISTINCT` over rows that are unique already disappears | unique columns | yes |
| Keys of a grouping that others decide aren't compared | decided columns | not as a rule of its own, see below |
| A side of a `UNION ALL` that can't have any rows disappears | constant columns, conditions | yes |
| Sorting in a subquery disappears if nobody needs the order | order | partly |

**Keys that others decide** aren't a rule of their own. Files don't say which columns are unique, so we'd only know it for our own results. And if the table with such keys is stored, [grouping by its rows](20261224-joins-plan.md#grouping-by-the-row-of-a-table) does the same, once we've seen that its keys are unique. What's missing is the case where that table comes last. (2026-12-26)

**A lesson about first matches:** the first version turned inner joins into semi joins if a single match was enough. But a semi join fixes which of the two tables comes last, and that made some queries 1.5 times slower. So they stay inner joins now, which stop at the first match in any order. Only if each pair also has to pass a condition such as `a.x <> b.y`, it's still a semi join, because that's over twice as fast there.

**Loose idea:** `min(x)` and `max(x)` without reading everything, also if a footer [doesn't say that its values are exact](20261223-file-formats.md#smallest-and-largest-values-are-only-bounds). As for `ORDER BY x LIMIT 1`, the row group with the best bound comes first, and all others that can't be better than what was found are skipped. (Claude)

**Loose idea:** filters that go on through several tables. In TPC-DS's Q72, one list of days has only 365 rows left. It could filter a second list of days, and that one the 11.7M rows of `inventory`. Such chains are [rare](20261224-joins-plan.md#tried-but-not-built), but the gain can be large. (Claude)

**Loose idea:** the order of several sorts for window functions. The widest key should be sorted first if nothing needs it after that, because then the rows of the next sort are narrower. In some queries, the order of two sorts makes a difference of 1.2 to 1.8 times. (Claude)

**Each optimization is a small function of its own,** which reads facts and needs and changes the plan. All of them are in `crates/compiler/src/optimizer/`, and what exists already moves there.

**Some things come first,** because everything else relies on them: constants are calculated, simple subqueries are merged, outer joins become inner ones where that's the same, and joins that have to run on their own are split off. The last one happens twice today.

**Errors may disappear, but never appear.** If a row or group isn't needed, it depends on the plan whether its error is noticed. Kuba wants this leeway in general. The other direction is from Claude: a query that would work as it's written must not fail because of an optimization. For example, sums before a join take 128 bits, because some of them may not be needed.

## While the query runs

### After each part

**A part is something that ends with a stored result:** a table for a join, a grouping, a sort, or a sample. After each one, the rest is planned again, and what we learned becomes facts:

| Learned | What it can change |
|---|---|
| Exact number of rows | The order of joins, and whether a table filters others. That exists for joins |
| No rows at all | Everything that's joined with it disappears, and isn't even read |
| Smallest and largest values | Row groups are skipped, and calculations get narrower. That exists for keys of joins |
| Keys are unique | Lookups stop at the first match, and a join can't make more rows |
| Only one value in a column | It's a constant |
| How many rows share a key | Whether to group before the join |
| Nanoseconds for each row | How long the rest will take, and so how much planning is worth |

- **A `WITH` once, or for each use,** is decided like that as well: for each use if it's only a cheap scan, or if the uses need few of the same rows.
- **A result can also be passed on without storing it.** That's faster for large ones, but then its exact numbers aren't known before the rest is planned. It's an [experiment](20261226-stored-results.md#plan-two-experiments) for later, so nothing here should assume that every part ends with a stored result.
- **What to run next is chosen for what we'd learn from it,** too. If two plans are close, and a small part would settle it, that one runs first. All plans need it anyway, so it's not wasted.

### What the work on joins taught us

From the agent that worked on the slower queries until 2026-12-26. The parts without a number are its judgement:

- **Today's rule only decides about the next table.** What it assumes about later stages is a guess that leaves out filters. Relying on that gave worse orders, when small tables were read at the same time. So a plan needs an estimate and its filters for every stage.
- **All uses of a `WITH` have to be looked at together:** whether it's calculated once or for each use, and which filters get in. In TPC-DS, that matters for Q4, Q11, Q27 and Q31.
- **Q95 needs two things:** that only existence matters, and a subquery that's filtered by the rows that are left outside. With the first one alone, it's still slower than DuckDB, even if the query is written that way by hand.
- **Which table comes last also decides how to group,** because [grouping by rows](20261224-joins-plan.md#grouping-by-the-row-of-a-table) only works for stored tables. So both have to be chosen together, and grouping before a join as well.
- **Decisions cost something too.** A sample costs about as much as storing 150,000 rows, and finding rows with the same values about as much as storing 4 rows for each of them. Today, each decision counts that on its own, so a query with several parts pays several times. There should be one budget for the whole query.
- **Some exact numbers are free after each table:** its rows, the most rows with the same key, and the ranges of its keys. Decisions that used these instead of estimates held.
- **Where today's decisions are,** apart from the code that runs them: `Joins::at_once`, `Run::at_once`, `Joins::worth_grouping`, `Asked::grouped_rows`, and `Options::enough_known`.

### Within a part

**The last part is often most of the work,** such as reading the largest table, looking up the others, and grouping. It consists of thousands of morsels, and each one only adds to the same groups or rows. So **each morsel can take another way,** and the result stays the same.

- **Start with the best guess,** and measure the time for each row.
- **If another way could be better, try it on a few morsels.** For example, another order of the lookups, or grouping before the join.
- **Compare measured times,** and not numbers of rows. So caches, long strings and expensive filters are included. That also avoids the trap above, because both were measured.
- **Keep looking from time to time,** because data changes in the middle of a table, such as with older and newer rows.
- **A budget limits it:** trying things may take at most 5% of the time so far. In a query of a few milliseconds, there's nothing to try.

We do this already for the order of filters, whether to filter first, and how to group. It's the [loose idea](../current_status.md#loose-ideas) of racing variants, for whole plans.

**What it needs from the engine:** groups and stored rows have to look the same for all ways of a part. So how groups are laid out is fixed when it starts.

### Grouping before a join

```sql
SELECT p_name, sum(l_quantity) FROM part JOIN lineitem ON p_partkey = l_partkey JOIN partsupp ON ... GROUP BY p_name
```

Here, `lineitem` can be grouped by `l_partkey` first. Then there's one row for each part instead of 30, which is looked up in the other tables, and the sums are put together at the end.

- **It's a large gain or a large loss.** For [Fent and Neumann 2021](https://vldb.org/pvldb/vol14/p2383-fent.pdf), it made TPC-H's Q13 over 2x faster, and Q17 over 10x slower. (An agent read this.) DuckDB decides it from estimates.
- **It's the best first example for trying.** Our `GROUP BY` already starts with a small table for each thread, and stops grouping if few rows share a group. The same works in front of a join.
- **The other half is for the largest table:** if the keys are columns of a table that's looked up, grouping by the number of its row is enough, and its texts are only read at the end. That's [built](20261224-joins-plan.md#grouping-by-the-row-of-a-table) since 2026-12-26.

### How long planning may take

- **At the start,** we only know the sizes of tables. A quick plan is always made. That takes about 0.3 ms today, and up to 1 or 2 ms are [mostly fine](#goals).
- **For anything beyond that, about 2% of the time that the rest will take** is a rule of thumb. So a query that needs another 10 s can spend 200 ms on larger samples, or on comparing more plans, and one that needs 5 ms doesn't take larger samples.
- **Planning grows evenly with sums now:** 90 take 1.0 ms, and 500 take 5.9. (2026-12-27) Before, it was 9.0 for 500, because each sum was compared with all others. What still grows too fast are joined subqueries: 10 take 0.7 ms, and 30 take 3.0. Nobody has looked for the reason. For all 99 queries of TPC-DS together, planning takes 70 ms, and running them 1,790.
- **Planning doesn't stop the other threads.** While one plans, the others work on something that's needed in any case.

### Seeing and repeating decisions

- **Every decision is recorded:** what was known, what was chosen, and what came out. That's a part of the [debug logs](../current_status.md#loose-ideas) that Kuba suggested.
- **Decisions can be forced.** Otherwise, a query that's slow or wrong once couldn't be repeated.

## Sources that aren't files

Kuba may want to read from remote databases such as PostgreSQL later. Nothing of that is built now, but these decisions keep it possible.

**What would hurt us there:** today, we read a table again whenever that's cheap for a file. For example, for samples, for the keys that filter a subquery, and when a query starts again after an error, as some joins and subqueries do. With a remote table, that's slow, it puts load on somebody else's database, and the data may have changed in between.

1. **A source says what it can take over,** and the optimizer asks: columns, conditions, a limit, an order, groupings, joins within the same database, and looking up a list of keys. OctoSQL does that for conditions, and returns those that it couldn't pass on. ([its interface](https://github.com/cube2222/octosql/blob/main/physical/physical.go))
2. **It's asked for each expression,** and what's left stays with us. In ClickHouse's extension for PostgreSQL, a query takes about 80 ms if all of it is passed on, and minutes if a single part isn't. ([ClickHouse 2026](https://clickhouse.com/blog/postgres-fdw-pushdown-negotiation), read by an agent)
3. **Only what means exactly the same is passed on.** Comparing text depends on the language settings of the other database, for example. PostgreSQL only sends functions to another PostgreSQL that always return the same. ([its documentation](https://www.postgresql.org/docs/current/postgres-fdw.html), section "Remote Query Optimization", read by an agent)
4. **A source says whether it returns the same data again.** Files do. PostgreSQL does within one transaction, and other connections can [join its snapshot](https://duckdb.org/2022/09/30/postgres-scanner). If not, a table is only read once, and facts from another moment don't count.
5. **Reading has a price:** the time until the first row, the time for each row, and whether samples are possible. Statistics from a remote database are only estimates, and never facts.
6. **Trying things never causes more requests.** We only try different ways on rows that have arrived already.
7. **Waiting isn't work.** Ten small remote tables one after the other would take ten times as long as all at once. So parts that don't need each other start together. S3 already needs that, and so do small local files.

**The largest gain is there as well:** once a filtered table is finished, we know exactly how many keys it has. With 500 of them, we can ask the other database for just these rows, and with 5 million, we read all of its table. Others have to estimate that before they start. It's what [idea.md](../idea.md) asks for with large external tables, but in batches, and not once for each row.

**For now, that means:** the optimizer gets this from the source, for memory, Parquet, JSON, CSV and S3. And tests have a source that's slow, counts requests, can only do some things, and refuses to be read twice.

## How we don't overfit

[SQLStorm](https://github.com/SQL-Storm/SQLStorm) has 17,000 queries for TPC-H's tables, 15,000 for TPC-DS's, and 12,000 for the Join Order Benchmark's, all written by a language model. Its authors, who also made the Join Order Benchmark, want to make overfitting harder with it. It's under the MIT license.

**It can be overfitted to as well,** in spite of its size. It only has three databases here, and one model wrote all queries. They often join tables without any filter and return the top 10, which may be rare in practice. So:

- **We only look at a tenth of the queries.** It's always the same one, so many runs don't show more of them. For all others, we only see totals, also for the slowest ones. If the tenth gets faster and the rest doesn't, that's overfitting.
- **The closed queries are in an archive** that only the script unpacks, so that no agent finds them by accident, such as with `grep`.
- **A wrong result or a crash is the only reason to look at another one.** It then moves to the open part, which is recorded in `scripts/sqlstorm_opened.txt`.
- **The 304 queries of the first sample are open as well,** because we looked at some of them before there were rules.
- **No constant is chosen with it.** These come from varied synthetic data, as [before](../clarifications.md#benchmarks-and-correctness).
- **Each optimization needs a reason without SQLStorm,** and has to help, or at least not hurt, in the other benchmarks.
- **Another database stays untouched until the end:** SQLStorm's own, with real data from Stack Overflow and 18,000 other queries. We only measure it when a large step is finished, and don't change anything for it.

**Not all queries make sense.** Its authors looked at 100 of them. 53 were right, 34 nearly right, and 13 wrong, such as with missing conditions for a join.

**How long it takes.** In our sample, a query took 0.13 s on average in our engine, with those that fail right away:

| | Ours | DuckDB |
|---|---|---|
| 1,000 queries, for regular use | about 2 minutes | a few minutes, but only once, because we keep its times and results |
| All 44,000, once each, with what runs today | about 1.6 hours | about 1.4 hours |

So all of them are something for a night, now and then, mostly to check results.

**Two more kinds of tests:**

- **Every optimization can be switched off,** also single ones. Random queries then have to return the same with any of them. That finds mistakes without another engine. [Rigger and Su](https://arxiv.org/abs/2007.08292) found 51 bugs in optimizers of other databases with a similar idea. (abstract only)
- **Decisions while a query runs are made at random,** also bad ones, and change after every morsel. The result has to stay the same.

## Steps

| | What | Why in this order |
|---|---|---|
| **0** | A script that runs SQLStorm and compares results and times with DuckDB | Shows what matters, before anything is built |
| **1** | The new structure, with facts and needs, and with what sources can do. Everything that exists moves there, and nothing gets faster. Items 4 to 6 of the [review](20261225-codebase-review.md#as-a-part-of-the-optimizers-first-step) belong to it | The largest risk, so without anything new |
| **2** | Which rows are needed: `WITH`, `HAVING`, sides of a `UNION ALL` | There's an experiment that works |
| **3** | Duplicates, unique and decided columns | Needs the structure |
| **4** | Planning again after each part, with everything that was learned, and a record of all decisions | Today that only exists for joins |
| **5** | Trying different ways within a part. Grouping before a join is the first one | Probably the largest gain on unseen queries |
| **6** | Time for planning that depends on the query, and choosing parts for what we learn | Fine-tuning, once the rest works |

- **A single agent builds it, and nobody else changes code meanwhile,** because it touches code everywhere. (Kuba) It starts after window functions, `ROLLUP`, the slower queries, [`string_agg`](20261225-string-agg-plan.md) and the cleanups.
- **After step 3 and step 5,** all benchmarks run, and the closed part of SQLStorm.

## Goals

- **On the closed part of SQLStorm, slower than DuckDB in at most 5%** of the queries, and never by more than 1.5x, except for very short ones. The first half of this is reached already on 2026-12-26, before the optimizer: 5% of 747 are slower, but 3% by more than 1.5x.
- **All 16 pairs of the experiment** take at most 1.2 times as long as written by hand. 15 do since 2026-12-27, and most of them are within 3%. TPC-DS's Q22 takes 1.32 times as long, 21 instead of 16 ms, because both ways of grouping are measured first. DuckDB takes 29.
- **Trying things never costs more than 5%,** also with data that's made to mislead it. That's not quite reached: over 24 kinds of keys, grouping before a join cost up to 8%, and more than 4% in two of them. (2026-12-27)
- **Planning is worth its time.** Kuba thinks that even 1 to 2 ms would mostly be fine, and that we shouldn't leave out something useful just to be faster than that. (2026-12-26) It's an analytical tool, so it hardly matters if a query of 1 ms takes 2, as long as longer ones get noticeably faster. (Kuba, 2026-12-26) Before, the goal was at most 0.3 ms at the start for half of TPC-DS's queries.
- **Nothing returns other results.**

## Not included

- **E-graphs, or a search through many plans by costs.** We [decided](20261223-query-optimizer.md#rules-first-e-graphs-maybe-later) against e-graphs for now, and the papers say that estimates matter more than searching.
- **A source for PostgreSQL itself.**
- **Several join orders for parts of the same table,** for values that come very often. ([He et al. 2025](https://arxiv.org/abs/2510.25684), only the introduction) It would fit to trying different ways, so maybe later.
- **Remembering anything from one query to the next.**

## Choices

Kuba decided on 2026-12-25:

1. **SQLStorm is used,** as long as we don't overfit to it.
2. **Errors may disappear** because of an optimization, in general.
3. **Two walks aren't a must.** Planning should take a reasonable time, and quality matters more.
4. **Planning again while a query runs** is worth going further with, also from measured performance, and by running one part before planning another one.
5. **Remote databases** have to stay possible.
