# The optimizer

How a statement becomes several queries, what makes them faster, and which one runs next. `EXPLAIN <query>` shows the plan before anything runs, as a tree. `asmsql --record "<query>"` has the steps of each part as they ran, with what the rules have changed before it, and `EXPLAIN ANALYZE` has both.

## The main idea

- **A statement is planned again after each part that has run,** because exact numbers are known by then. Most engines plan everything up front, by estimates that are [often far off](https://www.vldb.org/pvldb/vol9/p204-leis.pdf). [Databricks](https://www.vldb.org/pvldb/vol17/p3947-bu.pdf) also plans again between parts.
- **Small rules change the plan.** Nothing compares the costs of whole plans.
- **What may not pay off is tried up to a limit.** That bounds what a wrong guess costs.

## How a statement runs

```sql
SELECT c_name, n
FROM customer LEFT JOIN (
  SELECT o_custkey, count(*) AS n, max(o_totalprice) AS largest FROM orders GROUP BY o_custkey
) AS t ON c_custkey = o_custkey
WHERE c_mktsegment = 'BUILDING' AND c_acctbal > (SELECT 0.99 * max(c_acctbal) FROM customer)
```

```
part 0: 0.99 * the largest c_acctbal       → a constant
part 1: customer, filtered                 → stored: 291 rows
part 2: orders, looked up in part 1, count → stored: 200 rows
part 3: part 1 joined with part 2          → the result
```

The numbers are from [TPC-H's tables](../development.md#data-and-tools) at scale factor 1.

1. **The front end makes a program,** a list of queries that read each other's results: the constant, `t`, and the result. Each has a **plan**, a chain of operators from its tables to its columns.
2. **Rules change these queries,** until none of them finds anything to do. Nobody reads `largest`, so it isn't calculated.
3. **The planner picks the next part,** a query whose inputs are all there. Constants come first, then tables that may filter a subquery, and then the subquery that probably has the fewest rows. If it has none, the others may not have to run.
4. **The runtime runs it.** A stored result takes the place of its query. After a constant, the front end starts over, as if somebody had typed it. Even the columns can depend on one: for `PIVOT t ON year USING sum(x)`, a list of all years runs first.
5. **The rules run again,** now with exact numbers, until a part returns the result. Here, planning again takes about 0.1 ms each time.

**Text that can fail gets a part of its own** if a `LIMIT` or `QUALIFY` leaves out rows, as in `SELECT 'a' || (x + 1) ... ORDER BY y LIMIT 10`. The first part returns `x` for the ten rows, and the second one makes their text, because [an error in any other row doesn't count](../sql-semantics.md#errors). Numbers don't need that, because they're calculated after sorting. But rows that `OFFSET` skips without an order are made like all others, so there it's the same for them. And the sides of a `UNION ALL` leave to the query what can fail. (`late.rs`)

**Part 1 is an attempt.** Nobody knows yet how many customers are left, so it stops at 50,001, just over a third of the table. If the first [20th of its rows](../../crates/runtime/src/first.rs) shows that there will be too many, it stops right there. With 291, they filter `orders` before it's grouped, and part 3 uses the same rows again. Too many would be thrown away, and all of `orders` grouped.

## Facts and needs

**`Facts` go up,** from the tables to the result:

- **Certain:** the most rows that there can be, the smallest and largest value of each column, and whether it has nulls
- **Estimated:** about how many rows there are

They come from the footers of Parquet files, or a sample of JSON and CSV. Stored results have exact ones, and before that, hardly more than the types is known.

**`Needs` go down,** from the result to the tables. They say what all readers of a query need of it together:

- **Columns.** All others are neither calculated nor read.
- **Rows:** the conditions of all readers, combined with `OR`.
- **Duplicates:** whether it matters how often a row comes. It doesn't below `DISTINCT`, `max` or `EXISTS`.

## The rules

Each rule is a function that looks at one query. `rules.rs` has two lists: `UP` goes by what a query reads, and runs from the tables to the result. `DOWN` goes by needs, and runs the other way.

| Name for `--without` | What it does |
|---|---|
| `merging` | Runs a query together with the one that it reads |
| `moving conditions` | Checks them before grouping, windows and joins, and within subqueries |
| `removing unused columns` | And aggregates that nobody needs |
| `filtering by a small table` | Filters a subquery, or a side of `INTERSECT` or `EXCEPT` |
| `leaving out joins` | Outer joins that add nothing, or just the key of another one, and `DISTINCT` over different rows |
| `only looking for first matches` | If duplicates don't matter |
| `a table between others` | If a subquery is all that connects two tables, see [joins](joins-and-subqueries.md#how-subqueries-run) |
| `grouping before joins` | Groups tables whose rows would come many times otherwise, see [joins](joins-and-subqueries.md#grouping-before-the-joins). It runs right before a query does, and isn't in these lists |
| `a table without rows` | Doesn't read what would only be joined with it |
| `using a single row as constants` | For tables and results with one row |
| `reading a union in place` | Doesn't store the sides of a `UNION ALL` first |
| `leaving out sides` | Those without any row that's needed |
| `grouping for the best rows` | Finds `row_number() = 1` and `DISTINCT ON` [without sorting](grouping-and-sorting.md#the-best-row-of-each-group) |
| `running all rounds at once` | Doesn't plan each round of a recursion (`recursion.rs`) |

Two more rules prepare joins, and always run.

**Not in these lists:** the [order of joins](joins-and-subqueries.md), `min`, `max` and `count` from footers (`extremes.rs`), and recursions without an end (`endless_after` in `recursion.rs`, and `endless.rs`).

**Every plan has the same form,** and rules rely on that:

```
[Filter] [Aggregate [Filter]]... [Window [Filter] | Sort] [Limit] Project
```

After a join, there's no filter, because its conditions are a part of the join. Debug builds and tests check that (`plan/form.rs`).

## Sources that are slow, or can't be read twice

Reading a table again [isn't always cheap, or even possible](../clarifications.md#planning-and-running-queries). So each table says (`source.rs`):

- **Whether it can be read again.** If not, all of its rows are stored first, unless the statement only scans this one table once. So far, only tests have such a source.
- **Whether it's slow,** as JSON, CSV and everything on S3 is. Then rows that are needed twice are stored, and joined tables around a subquery aren't attempted.

## What's decided while the query runs, and from what

- **What's left to do at all:** results without rows, or with a single one
- **Whether some tables are grouped before a join:** exact numbers of rows, and the pairs that a join has made so far
- **Whether a table filters a subquery:** its exact number of rows, and how many [different values](../../crates/compiler/src/plan/different.rs) the key can have. For `date_trunc('month', d)`, that's the number of months, and not of days
- **Whether a result from `WITH` is used again:** the rows and columns that it has
- **When to stop planning each round of a recursion:** the time for the rounds so far
- **Within a part:** see [joins](joins-and-subqueries.md), [grouping and sorting](grouping-and-sorting.md), and [reading files](reading-files.md)

## What's compiled at runtime

The optimizer has no kernels of its own, but it decides what [generated code](overview.md) can know:

- **Each part gets its code when it runs,** and only for itself. So constants from earlier parts are in the code, and the exact range of stored values decides whether 32 bits are enough, and which overflow checks are left out.
- **Planning again throws no code away,** because what's left has none yet. Only parts that ran in vain do, such as attempts with too many rows.
- **Kernels that others can use** are kept for the whole process, such as for decoding or looking up keys.
- **Rounds of a recursion share their code** if they run at once. Otherwise, each one is compiled again.

Only within a part, measured time chooses between compiled versions, such as for [grouping before the lookups](joins-and-subqueries.md).

## Seeing and repeating decisions

`--without "moving conditions"` switches off one optimization, and `--groups-first always` or `never` decides about grouping before a join. Tests can force more with `OptimizerOptions` and `JoinOptions`, such as any order of joins.

## How to add a rule

1. Write a method of `Planner` that gets the number of a query. Change its plan with `set_plan`, and only return `true` if it's different now, or the rules won't come to an end.
2. Add it to `UP` or `DOWN`. It sees what earlier rules have changed.
3. Give it an `Optimization`. Random tests then also run without it.
4. Test what becomes of a statement, with `program` and `shape` in `optimizer/mod.rs`.
5. Add queries to `needed_rows.rs`, which compares them with DuckDB. If it's a choice, `record.rs` can test that it's the right one.

## What must never break

- **Estimates only decide about speed.** What's certain also decides about results, such as how many bits a sum gets.
- **Facts never decide about positions in memory,** or the size of a buffer. A broken file can lie, and that may only make results wrong.
- **Readers of a shared result still check their own conditions,** because it can have rows that only others need.
- **A query makes every column that others read.** Otherwise, they'd read memory that isn't there.
- **Rules and the front end call themselves for each level of an expression.** There's enough of the stack for that, because `front_end/depth.rs` counts the levels first. What has a name in `SELECT` counts again if something uses that name. Conditions with `AND` or `OR` in between are a list, so they're all on one level.
- **Whatever goes from one query to those that it reads remembers which it has seen.** With names from `WITH` that use each other twice, 40 levels already have a trillion ways to the first one. The front end makes each subquery only once for the same reason.
- **Errors may [disappear](../clarifications.md#errors), but never appear.** So calculations that can fail can't move to where they run for more rows, unless there's another way to run after that.

## What it can't do well

- **Parts run one after the other,** even independent ones.
- **Files don't say which columns are unique.** So some joins stay that could be left out.
- **How much a filter removes is a guess** when choosing between subqueries.

## Where things are

- `crates/compiler/src/program.rs`: programs
- `crates/compiler/src/plan/`: plans, facts, and `change.rs` for changing plans
- `crates/compiler/src/optimizer/`: the planner in `mod.rs`, `needs.rs`, and the rules
- `crates/runtime/src/program.rs`: runs the parts
- `crates/runtime/tests/queries/`: `needed_rows.rs`, `record.rs`, `once.rs`
