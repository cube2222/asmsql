# Query optimizer

What we know so far about the optimizer. There's no separate one yet: [what exists](#what-exists) is spread over several parts of the compiler. The order of joins has its own [plan](20261224-joins-plan.md), and there's a [plan](20261225-optimizer-plan.md) for all the rest, which Kuba agreed to on 2026-12-25.

**How to read this:** *Plan* is what we agreed on, and *Loose ideas* are things we might try, with no commitment. *Facts* have a source. Decisions are in [clarifications.md](../../clarifications.md).

## What exists

Since 2026-12-26, all of it is in `crates/compiler/src/optimizer/`. How it works is in the [plan](20261225-optimizer-plan.md), and at the top of `mod.rs`:

- **Rules** are small functions that look at one query of a statement, and change it if that makes it better. They run until nothing changes anymore.
- **Facts go up,** from the tables to the result: the most rows that there can be, bounds of values, and whether they can be null.
- **Needs go down,** from the result to the tables: which columns, which rows, and whether it matters how often a row comes.
- **After each part of a statement has run,** the rest is planned again with what's known by then.

| Rule | Where |
|---|---|
| Queries run together instead of storing a result | `merge.rs`, `inline.rs`. For subqueries in `FROM`, still `front_end/tables.rs` |
| Columns and aggregates that nobody needs | `columns.rs` |
| Conditions are checked as early as possible, also `HAVING` and `QUALIFY` about keys, and for a `WITH` that's used several times | `conditions.rs` |
| Joins stop at the first match, and outer joins or `DISTINCT` disappear, if that makes no difference | `duplicates.rs` |
| Sides of a `UNION ALL` are read in place, or not at all | `sides.rs` |
| Nothing is read if something else has no rows | `empty.rs` |
| Tables with a single row become constants | `single.rs` |
| A small table filters a subquery, or a side of `INTERSECT` | `narrow.rs` |
| `min`, `max` and `count` from footers | `extremes.rs` |
| The tables around a subquery run first, if they could filter it | `outer_first.rs` |
| Text from several tables is filtered before their rows are combined with all rows of others | `pairs.rs` |
| Outer joins become inner ones, conditions for single tables, and the order of joins | `joins/` |
| Skipping parts of files, and bounds of values | `build/filter.rs`, outside of the optimizer |

**Each rule that only makes things faster can be switched off,** and random queries have to return the same without it.

**Every plan has the same form,** and rules rely on that: `[Filter] [Aggregate [Filter]]... [Window [Filter] | Sort] [Limit] Project`, with no filter right after a join, because its conditions are a part of the join. Tests check this after the rules have run, and for each part before it starts (`plan/form.rs`). That came in after two mistakes on 2026-12-27, where a rule had removed something between two filters, and one of them got lost. The check doesn't cover whether facts are right, or what happens within pipelines.

### What runs first

- **A part that can filter others comes first.** Otherwise, it's the one that probably has the fewest rows, because others may not have to run at all if there are none. How many rows a filter leaves is only a guess here, a tenth. That's only about which of several subqueries runs first. For the order of joins, the filter runs on a [sample](20261224-joins-plan.md#the-order-as-built).
  - **Loose idea:** take a sample there as well, if there really is a choice between large parts, and use it again for the order of joins. (Kuba, 2026-12-27) We don't expect much from it, because all parts usually have to run anyway.
- **A filtered table is tried before a subquery that it could filter,** and stops if it has too many rows. The limit is a third of the subquery's groups, or an eighth if it has fewer than 2,000. With 10 million rows, filtering was worth it for up to 7% of 500 groups, 20% of 1,000, and 33% of 2,000 to 16,000. With wide keys, it's closer to 25%.
- **Several joined tables around a subquery run first** if that takes at most a twentieth of the time that the subquery is expected to take. If it was in vain, it isn't tried again.
- **A wrong estimate can make a query slower, but never its result wrong.** Whatever a result depends on is either proven, or checked while the query runs, with a way back.

### Grouping before a join

`SELECT p.name, sum(l.quantity) FROM lineitem AS l JOIN part AS p ... GROUP BY p.name` can group `lineitem` by the part first. Then only these groups have to be looked up.

- **Each thread changes between both ways,** and measures them. It goes on with the faster one, and tries the other for 8 of its batches now and then. That may take a twentieth of the time.
- **It's only tried** if the query is expected to take at least 80 ms of CPU time, and the table has 400,000 rows or more. For shorter ones, trying costs more than it gains.
- **It's not possible if a value can fail,** because a row without a match must not cause an error, and not if a key is text.
- **Corrected on 2026-12-27:** at first, threads could lose groups here if one had more than 128 bytes, so results were wrong without an error. The tests have large tables and full hash tables for this now.
- **How good the choice is:** over 24 kinds of keys, at most 8% slower than never grouping first, and up to 14% faster. For TPC-DS's Q22, it's half the time.

### Looking at decisions

- **`sqlasm --record`** prints everything that was decided while a query ran, with its time.
- **`--without <optimization>`** leaves one out, and `--groups-first always` or `never` forces that choice.

### Tried: larger samples

With samples of 4 and 16 times the size, 786 queries with joins took 1.4 and 4.8% longer in total, and also the 31 queries over 300 ms didn't get faster. In the data of TPC-H and TPC-DS, a single join order changed in 580 queries. So the samples stay as they are. That may be different for queries that take many seconds, over much larger data. (An agent measured this on 2026-12-27)

Source for all numbers here: measurements by the agent that built it, on a Graviton5 with 4 cores

## Unused fields are never read

**Plan.** It's important to Kuba that the optimizer correctly removes unused fields from data source scans, so that we don't scan columns that a query doesn't use at all. (Kuba, 2026-12-23)

**Where we are.** For the queries we support, this already works, but not because of an optimizer. A pipeline only lists the columns that its steps ask for, and only those are read from a file. `SELECT count(*)` without a filter reads none. The test `only_used_columns_are_read` counts the reads. The one exception is a Parquet file's footer, which describes all columns and is always read as a whole.

**For joins,** the columns that the rest of the query needs are collected first, and each table only reads its own part of them, together with its keys and conditions. (`needed` in `crates/compiler/src/joins/mod.rs`)

**For subqueries** that can't be merged, `remove_unused` in `crates/compiler/src/program.rs` goes backwards from the result of the statement, and only keeps the columns that a later query needs. So `SELECT *` in the middle of a statement doesn't read everything. (since 2026-12-25)

### How OctoSQL does it

Kuba's earlier engine has three rules for this, which remove unused fields from data sources, from projections, and from aggregates in a `GROUP BY`. All rules run over and over until none of them changes anything, so removing a field in one place can make another one unused.

Its check for whether a field is used shows what's easy to get wrong:

- **The query's own output** counts as a use.
- **`DISTINCT`** uses all of its input's fields, because they decide which rows are equal.
- **`GROUP BY` keys** always stay, even if nothing reads them, because they decide what the groups are.
- **Subqueries in expressions** can use fields from outside, and their own output counts as used.
- **Not solved there:** a field that is only used by a predicate still counts as used after the predicate was pushed down into the data source. A comment in the code says that it shouldn't.

It helps with JSON too: OctoSQL only converts the fields that are left in the plan. ([File formats](20261223-file-formats.md#octosqls-json-reader))

Source: `optimizer/optimize.go` and `remove_unused_*.go` in [OctoSQL](https://github.com/cube2222/octosql)

### Other engines

- **DataFusion** describes its projection pushdown as two passes: one visits the plan and collects state, and the second one uses it to change the plan. ([Query optimizer guide](https://datafusion.apache.org/library-user-guide/query-optimizer.html))
- **DuckDB 2.0.1** lists 47 optimizer passes, among them `unused_columns`, `column_lifetime` and `late_materialization`. We only looked at the names. (`SELECT * FROM duckdb_optimizers()`)

## Rules first, e-graphs maybe later

**Plan.** The optimizer starts out with rules, plus a proper way to choose the join order. For the latter, we have a [plan](20261224-joins-plan.md#which-table-comes-last) since 2026-12-24, which doesn't search through orders. [idea.md](../idea.md) had left open whether to use rules, e-graphs, or both. Claude suggested deferring e-graphs in the first conversation, because raw files often lack good statistics, so adapting while a query runs may matter more than a better search. Kuba also sees e-graphs as mostly off the table for now.

**Loose idea.** Come back to e-graphs, with [egg](https://github.com/egraphs-good/egg) or [egglog](https://github.com/egraphs-good/egglog), if rules turn out to be too limiting.

An optimizer with rules changes the plan step by step, so the order of the rules matters. An e-graph keeps all versions of a plan that the rules can produce, and picks the cheapest one at the end. This is called equality saturation.

**Facts.**

- **egg** is a Rust library. It can also attach an analysis to each group of equal expressions, for what rewrite rules alone can't express. ([Willsey et al. 2021](https://arxiv.org/abs/2004.03082), abstract only)
- **egglog** combines this with Datalog, a language for deriving facts from rules. ([Zhang et al. 2023](https://arxiv.org/abs/2304.04332), abstract only)
- **It has been tried for SQL.** RisingLight, an educational database in Rust, has an optimizer built on egg with about a thousand lines. It covers predicate pushdown, column pruning, join order and a cost function. ([Article by its authors](https://rustmagazine.org/issue-2/write-a-sql-optimizer-using-egg))
- **It can take longer than our queries do.** The same article says that queries with many joins, as in TPC-H, easily lead to a combinatorial explosion, because egg expands everything without looking at costs. They got it to about 100 ms per query by applying the rules in stages. A later talk says "tens of milliseconds". ([Talk](https://pldi23.sigplan.org/details/egraphs-2023-papers/13/Building-an-SQL-Optimizer-with-Egg)) For comparison, our benchmark queries without groups [took 2 to 18 ms](20261223-first-slice-results.md#against-duckdb-and-datafusion) in total, even before the faster Snappy.
- **Rules can fight.** If two rules want the opposite order for the same two operators, each undoes the other's work in every pass. DataFusion's guide asks to give one of them precedence. ([Query optimizer guide](https://datafusion.apache.org/library-user-guide/query-optimizer.html#rule-precedence))

## Already in other notes

These would also be up to the optimizer, and are mostly loose ideas:

- pushing filters into the scan, including [ones that change while the query runs](20261223-operators-architecture.md#scan-predicates-that-change-at-runtime)
- the [order of predicates](20261223-operators-architecture.md#filter)
- [subqueries and lateral joins](20261223-operators-architecture.md#subqueries-and-lateral-joins): when to decorrelate them, and when to keep them for point lookups
- [choosing between variants](20261223-compiling-queries.md#loose-ideas) by running them, because raw files rarely have good statistics

## Open questions

- Which optimizations need to compare costs, and which are always an improvement?

**Answered since then:**

- **An unused field whose calculation could fail may be removed,** as in `SELECT a FROM (SELECT a, 1 // b AS x FROM t)`. Errors may disappear because of an optimization. (Kuba, 2026-12-25)
- **How long optimizing may take,** and what replaces estimates for files without statistics, is in the [plan](20261225-optimizer-plan.md#how-long-planning-may-take).
