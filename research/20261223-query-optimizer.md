# Query optimizer

What we know so far about the optimizer. There's no separate one yet: [what exists](#what-exists) is spread over several parts of the compiler. The order of joins has its own [plan](20261224-joins-plan.md), and there's a [plan](20261225-optimizer-plan.md) for all the rest, which Kuba agreed to on 2026-12-25.

**How to read this:** *Plan* is what we agreed on, and *Loose ideas* are things we might try, with no commitment. *Facts* have a source. Decisions are in [clarifications.md](../clarifications.md).

## What exists

**Checked on 2026-12-25,** in the code and with queries.

| What | Where in `crates/compiler/src` |
|---|---|
| Merging simple subqueries into the query around them | `front_end/tables.rs`, `program.rs` |
| Moving filters into subqueries that can't be merged | `program.rs` |
| Removing columns that nobody needs, from the end of a statement backwards | `program.rs` |
| Filtering a subquery by the keys of a table outside | `narrow.rs` |
| Outer joins that can be inner ones, and semi joins written in other ways | `joins/tree.rs` |
| Moving conditions to single tables, and what follows from them for others | `joins/split.rs`, `joins/implied.rs` |
| The order of joins, while the query runs | `joins/rule.rs` |
| Skipping parts of files, and bounds of values | `build/filter.rs` |

**Which filters are moved down.** Each query was compared with the same one filtered by hand, on TPC-H at scale 1, in ms on a busy Graviton5:

| | As written | By hand | DuckDB, as written |
|---|---|---|---|
| A filter on a key in `HAVING` | 53 | 3 | 4 |
| On a `WITH` with groups that's used twice | 65 | 4 | 3 |
| Around a subquery with groups | 1.6 | 1.5 | 8 |
| On one key of a join, for the other table | 3.2 | 2.7 | 7 |

- **The first two are missing.** They come with step 2 of the [plan](20261225-optimizer-plan.md#steps).
- **These work as well:** through `UNION ALL`, `UNION`, `DISTINCT`, a `WITH` that's used once, below a `LEFT JOIN`, and what all parts of an `OR` have in common.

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
