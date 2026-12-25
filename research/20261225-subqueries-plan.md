# Subqueries: detailed plan

For the last part of [step 4](../current_status.md#4-distinct-counts-functions-and-subqueries). Kuba asked for this plan on 2026-12-25.

**Status:** Kuba agreed to it on 2026-12-25, including all of the [choices](#choices). It's the second version. The first one left some kinds of subqueries out, but Kuba wants it done properly right away, with support for everything that DuckDB can do. [Subqueries on their own](#subqueries-on-their-own-as-built) are built, and so are [those that depend on the outer query](#all-other-subqueries-as-built). The way for a [single inequality](#a-single-inequality-as-built) is there as well. What's left is measuring everything.

Simple subqueries in `FROM`, which only choose, calculate and filter rows, are [merged into the query around them](20261224-joins-plan.md#simple-subqueries) already. This plan is about all others.

## In short

- **A subquery becomes a table.** It's calculated for all outer rows at once, and then joined with them.
- **If it's a single value that doesn't depend on the outer query,** it becomes a constant. The rest is only compiled after that, so it's as fast as if someone had typed the number.
- **If it's connected by an equality,** that becomes the key of the join. Tables of the outer query that are finished can filter it.
- **For all others, there's a general method** that always works. It first collects the different values that the outer rows have.
- **No optimizer has to compare costs.** Our joins decide between two stages, when real numbers are known, and a subquery is one more stage.

### Why not once per row

Taken literally, a subquery that depends on the outer query is calculated again for each outer row. In TPC-H's Q4, that would mean looking for lines of an order in all of `lineitem`, 57,218 times:

```sql
SELECT ... FROM orders WHERE ... AND EXISTS (SELECT * FROM lineitem WHERE l_orderkey = o_orderkey AND l_commitdate < l_receiptdate)
```

As a join, `lineitem` is read once, and each row is looked up in a table of all these orders. The result is the same. Several databases do the first if they don't find a way to do the second. We don't plan to have that at all, because the general method always finds one.

**One case for later** is an external database that's too large to read, where Kuba wants [separate lookups](20261223-operators-architecture.md#subqueries-and-lateral-joins). The general method fits that as well: it knows all the different values, which could then be sent in batches.

## What queries need

All subqueries in TPC-H, and in TPC-DS as a second opinion, because its queries weren't in our plans so far:

| Kind | TPC-H | TPC-DS |
|---|---|---|
| A single value, on its own | 11, 15, 22 | 6, 9, 14, 24, 44, 54, 58 |
| A single value for each outer row | 2, 17, 20 | 1, 6, 30, 32, 41, 81, 92 |
| `IN`, on its own | 16, 18, 20 | 14, 23, 33, 45, 56, 58, 60, 70, 83, 95 |
| `EXISTS` for each outer row | 4, 21, 22 | 10, 16, 35, 69, 94 |
| One of these within an `OR` | - | 10, 35, 45 |
| In `FROM` with groups, or `WITH` | 13, 15 | More than half of them |

- **All that depend on the outer query have an equality with it,** such as `l_partkey = p_partkey`. Only `EXISTS` has other conditions next to it, always a `<>`, in Q21 of TPC-H, and in 16 and 94 of TPC-DS. So for everything beyond that, we need test queries of our own.
- **After this, all of TPC-H runs.** Of TPC-DS, it's at most 61 of 99 queries. The others also need window functions, `UNION` or `ROLLUP`.

Sources: `tpch_queries()` and `tpcds_queries()` in DuckDB 2.0.1, sorted by a script and by reading them

## What the papers say

Until now, we only knew the abstract of the first one. It has two follow-ups by the same group. We read all three as a whole.

- **Running a subquery for each row is hopeless.** With 6M rows in `lineitem`, HyPer took 158 seconds for TPC-H's Q4 in this way, and 7 ms without. ([Neumann and Kemper 2015](https://dl.gi.de/items/137d6917-d8fe-43aa-940b-e27da7c01625), section 5)
- **Their method works for every query.** First, collect all different values that the outer query passes to the subquery. Then join them with the subquery's tables, and calculate everything for all of these values at once, by grouping by them. At the end, join the result with the outer query. (section 3)
- **There's a shortcut if the connection is an equality.** With `l_partkey = p_partkey`, the subquery can group by its own `l_partkey`, and doesn't need the values from outside at all. The catch is that it then calculates groups that nobody needs. So "the query optimization has to compare the costs of both alternatives". (section 4)
- **Subqueries within subqueries can go wrong** if they're handled from the inside out. The values of all levels are then combined with each other. Umbra ran out of 120 GB of memory for one such query, and needed 33 ms after a change. ([Neumann 2025](https://dl.gi.de/items/b9df4765-d1b0-4267-a77c-4ce4ab0ee62d), sections 2.3 and 5) So we go from the outside in, [as Umbra does now](#subqueries-within-subqueries).
- **Two more kinds of joins are needed:** one that returns whether there's a match instead of removing rows, for `EXISTS` within an `OR`, and one that fails if there are several matches. ([Neumann, Leis and Kemper 2017](https://dl.gi.de/items/c5f7c49f-1572-490e-976a-cc4292519bdd), sections 3.2 and 3.3)

### Who can do what

| | Turns into joins | Otherwise |
|---|---|---|
| CockroachDB, SQL Server | Most, with a list of rules for rewriting | Once per row (CockroachDB calls that an apply join) |
| Materialize | Nearly everything, with the general method, which they found on their own | An error, as their engine can't run anything once per row |
| Umbra, DuckDB | Nearly everything, with the general method | Not known to us. In DuckDB, we didn't find a case |

Kuba remembered something about CockroachDB and turning any subquery into a join. That's probably an [article by one of Materialize's developers](https://scattered-thoughts.net/writing/materialize-decorrelation) from 2021, which compares them. According to it, both CockroachDB and SQL Server get stuck with some queries that have `DISTINCT`, groups, or several rows for a single value. The fix is the same as in the paper from 2015: keep the different values of the outer rows, and join with them at the end. That DuckDB and Umbra use this method is from the paper from 2025.

## How it works

### What a subquery becomes

| In the query | Becomes |
|---|---|
| `x > (SELECT avg(y) FROM t)` | **A constant.** Without any row, it's null, and with several ones, the query fails |
| `EXISTS (SELECT ... FROM t)` that doesn't depend on the outer query | A constant as well, and one row is enough to know it |
| `x IN (SELECT y FROM t)` | **A semi join:** rows stay if they have a match, and are never copied |
| `EXISTS (SELECT ... WHERE t.k = o.k)` | The same, with `k` as the key |
| `NOT IN`, `NOT EXISTS` | An anti join, which keeps the rows without a match |
| `x > (SELECT avg(y) FROM t WHERE t.k = o.k)` | **A table with groups,** and a join with it, see below |
| `FROM (SELECT ... GROUP BY ...)`, also with `DISTINCT` or `LIMIT` | A table in the join, or simply the start of the query if there's no other table |
| `WITH` that's used several times | A table that's calculated once, and read several times |
| Any of these in an `OR`, a `CASE` or in `SELECT` | The same joins, but they keep all rows, and add a column: the value, or whether there was a match |

**For example, Q17** asks for sales of a part that were smaller than 20% of its average:

```sql
SELECT sum(l_extendedprice) / 7.0 FROM lineitem, part
WHERE p_partkey = l_partkey AND p_brand = 'Brand#23' AND p_container = 'MED BOX'
  AND l_quantity < (SELECT 0.2 * avg(l_quantity) FROM lineitem WHERE l_partkey = p_partkey);

-- becomes
SELECT sum(l_extendedprice) / 7.0
FROM lineitem, part, (SELECT l_partkey AS k, avg(l_quantity) AS a FROM lineitem GROUP BY l_partkey) s
WHERE p_partkey = l_partkey AND p_brand = 'Brand#23' AND p_container = 'MED BOX'
  AND s.k = p_partkey AND l_quantity < 0.2 * s.a
```

- **Only aggregates are calculated inside.** Everything around them, such as `0.2 *`, moves to the outer query. There, it can also use columns of both.
- **From here on, it's an ordinary join** of three tables with the same key.

Subqueries can also be [within other subqueries](#subqueries-within-subqueries), to any depth.

### Only what's needed

**A finished table can filter the subquery's tables,** because its key is also what the subquery groups by. In Q17, the 204 parts that are left filter `lineitem` before it's grouped. That's what the papers do by joining with the outer values, but we already have it: joins let every finished table [filter all others with the same key](20261224-joins-plan.md#tried-on-real-data).

**How much that saves depends on the query:**

| | Rows that the subquery reads | Its groups | Rows needed for the outer query | Groups needed |
|---|---|---|---|---|
| Q2, lowest price of a part in Europe | 158,960 | 117,422 | 642 | 460 |
| Q17, average of a part | 6.0M | 200,000 | 6,088 | 204 |
| Q20, sales in 1994 | 909,455 | 543,210 | 9,741 | 5,843 |
| TPC-DS 32, discounts in 90 days | 41,948 | 8,914 | 12 | 4 or fewer |
| TPC-DS 41, items by manufacturer | 18,000 | 989 | 952 | 67 |
| TPC-DS 1, average of a store | 55,820 | 12 | All of them | 12 |
| Q18, orders with more than 300 pieces | 6.0M | 1.5M, but 57 after `HAVING` | All of them | 1.5M |

**In time, the difference is much smaller than in rows,** because our grouping is fast. We ran the subqueries on their own, written by hand, in ms:

| | Alone | With the filter |
|---|---|---|
| Q2 | 7.2 | 6.4 |
| Q17 | 19.8 | **12.5** |
| Q20 | 17.7 | 18.7 |
| TPC-DS 32 | 4.5 | 4.6 |
| Q18 | **19.1** | 26.3 |

And with synthetic data, for a subquery that groups 10M rows by 1M keys, if the outer query needs only some of the keys:

| Keys | Alone | 0.1% needed | 1% | 10% | 30% | 50% | 80% | All |
|---|---|---|---|---|---|---|---|---|
| Whole numbers, close together | 33 | 13 | 13 | 17 | 24 | 28 | 34 | 37 |
| Whole numbers, far apart | 40 | 19 | 18 | 28 | 42 | 53 | 62 | 72 |
| Text | 79 | 40 | 43 | 54 | 77 | 105 | 143 | 170 |

- **The filter pays off if at most about a third of the keys are needed,** and is up to 2.6 times as fast. If all are needed, it takes up to 2.2 times as long.
- **The real limit is probably a bit higher.** The times with the filter include reading and storing the outer table, which the query has to do anyway. Those without it don't include storing all the groups.
- **So a wrong choice isn't a disaster,** unlike for the [order of joins](20261224-joins-plan.md#the-order), where the worst one took at least 38 times as long.

Best of 12 runs for the first table, and of 36 for the second one, for whole processes that start in 1.6 ms. Measured on a busy Graviton5 with 4 cores and an unfinished version of the new lookups, so these are rough. The scripts weren't kept.

**So the rule needs one addition:** a subquery waits for another table only if all of this is true. Otherwise, it runs right away.

1. They share a key, so the table can filter it.
2. At most about a third of that table's rows are left, after its own conditions and other tables.
3. That's fewer rows than the subquery would read.

In Q18, no table has any conditions, so the subquery runs first. Then its 57 orders filter everything else, which is the best that can happen.

- **The numbers for that are the ones that the rule [has anyway](20261224-joins-plan.md#which-table-comes-last):** footers, samples, and finished tables. How many groups a subquery is going to have isn't needed, which is good, because that's hard to know before.
- **The filter is only there for speed,** so it can be turned off while the subquery runs if it removes too little, like the [Bloom filter](20261224-joins-plan.md#the-tables) in front of a hash table.

### The general method

The shortcut only works if every value from outside is equal to something inside. This one also needs `o.y`:

```sql
SELECT id, (SELECT sum(t.x) FROM t WHERE t.k = o.k AND t.y < o.y) FROM o WHERE ...
```

1. **Store the outer rows,** after all of their other conditions and joins.
2. **Collect the different values** that the subquery needs from them, here pairs of `k` and `y`. They become a small table.
3. **Join the subquery's tables with it,** and group by these values.
4. **Join the result with the stored outer rows.** Here, null has to match null, because a null is one of the different values.

- **It never calculates anything twice,** and nothing that no row needs.
- **It's slower than the shortcut,** because the outer rows have to be stored, even if they are the largest table. So it's only for queries that need it.
- **It needs little that's new:** reading stored rows again, distinct values, groups and joins. The first one comes [below](#matches-in-both-directions).
- **`ORDER BY` with `LIMIT` for each outer row** works in the same way. The best rows are kept for each of these values, instead of for the whole query.

### Subqueries within subqueries

**They have to work to any depth,** also as values in expressions. (Kuba) For example, over four levels, where the innermost one refers to the outermost query:

```sql
SELECT id, (SELECT sum(b.y) FROM b WHERE b.k = a.k AND b.z >
             (SELECT avg(c.z) FROM c WHERE c.m = b.m AND c.w <
               (SELECT max(d.w) FROM d WHERE d.k = a.k AND d.n = c.n)))
FROM a
```

**Going in:** each level is the outer query for the next one, and only passes on the values that really occur.

1. The different `k` in `a` go to `b`.
2. The rows of `b` with one of these have pairs of `k` and `m`, which go to `c`. That level doesn't need `k` itself, but the next one does, so it's carried along.
3. The rows of `c` with one of these pairs have pairs of `k` and `n`, which go to `d`.

**Coming back out:** `d` is grouped by `k` and `n`, and joined with the rows of `c`. These are grouped by `k` and `m`, and joined with those of `b`, and so on.

- **Every level is an ordinary query,** with its own joins and its own rule. So nothing has to know how deep it is.
- **The shortcut is only for subqueries that refer to nothing but the query directly around them.** Otherwise, the levels in between calculate combinations that never occur. We tried both by hand in DuckDB with this query and small random tables. Both gave the right result, but the shortcut made 394,813 instead of 144,190 rows on the third level, and 12,341 instead of 1,948 groups. That's the [problem from the paper](#what-the-papers-say).
- **A subquery that depends on nothing** is a constant, no matter how deep it is, and only runs once.
- **If one fails,** and it runs again only for what's needed, the same goes for all levels in it.
- **Our SQL parser stops** between 15 and 20 levels, with an error. That's a setting, and DuckDB managed 40, so we'll raise it.

### Without an equality

**DuckDB can run these, but slowly,** because it goes through all pairs of rows. We can't yet, because our joins need an equality. In ms, for 1M rows in the subquery's table, whole processes that take 68 ms to start:

| Subquery | Outer rows | DuckDB | The way below, also in DuckDB |
|---|---|---|---|
| `sum(v) ... WHERE t.a <= o.a` | 1,000 | 2,744 | - |
| The same | 5,000 | Over 8,000 | 130, for `sum`, `count`, `min` and `max` together |
| With `t.g = o.g` as well | 5,000 | 136 | - |
| `EXISTS (... WHERE t.a > o.a AND ...)` | 5,000 | Over 8,000 | - |

**So with a single inequality, we don't go through pairs:** (Claude's idea, checked with DuckDB on 1M rows, with the same results)

1. Sort the different values from outside.
2. For each row of the subquery's table, find its place among them. For `t.a <= o.a`, that's the first value that's large enough.
3. Group by that place, as usual.
4. Go through the places in order, and add each one to the next. What's there at the end is the sum for every value.

Only the few values from outside are sorted, and the large table is read once. It works for all aggregates whose groups can be merged, which ours can, and together with equalities. Such queries are common, for example for running totals or the latest price before a point in time.

**`EXISTS` with a single comparison** is even simpler. There's a row with `t.a > o.a` if the largest `a` is larger. So it only needs the largest or smallest value for each key, or both for `<>`. That also covers Q21, and 16 and 94 of TPC-DS.

**Everything else goes through pairs,** such as two inequalities on different columns, or `OR` between a value from inside and one from outside. The smaller side is stored, and sorted by one of the inequalities if there is one. Then each row of the other side only has to be compared with a part of it, which is found with a binary search. DuckDB has [special joins](https://duckdb.org/2022/05/27/iejoin) for two inequalities, which are 20 to 30 times as fast as all pairs. We can look at that later.

This is for all joins, and not only for subqueries. So `a JOIN b ON a.x < b.x` and joins without any condition will work as well.

### Matches in both directions

**For a semi join, either side can be the small one:**

- **The subquery is smaller,** as in Q16 with its 4 suppliers. It's stored, and the outer rows are looked up in it. That's a filter like any other.
- **The outer query is smaller,** as in Q4: 57,218 orders are left, but the subquery has 3.8M rows. Then the orders are stored, and the subquery's rows are looked up in them, and **mark** the ones that they find. After that, the query goes on with the orders that are marked, or for an anti join, with the others.

Marking takes one bit for each different key, because that's what a lookup finds. If there are other conditions, it takes one for each row.

**Q21 as an example,** with suppliers who were the only one to deliver late in an order. `lineitem` is in there three times:

1. Store the 400 or so suppliers from Saudi Arabia.
2. Read `lineitem`, and store the rows from these suppliers that were late.
3. Read it again, and mark the stored rows whose order has another supplier.
4. Read it a third time, and mark those with another supplier who was late as well.
5. Read `orders`, and look up the stored rows that have the first mark, but not the second one.

Steps 3 and 4 only have to know the smallest and largest supplier of each order, as [above](#without-an-equality).

**This needs one new ability: reading a stored table again,** as if it was a file. Outer joins need it as well, for rows without a match, and so does a `WITH` that's used twice.

## What has to be right

- **`count` of nothing is 0.** A key without any rows isn't in the subquery's table at all. So the join has to return 0 for `count`, and null for everything else. The first published rules got this wrong, which became known as the count bug. ([Neumann 2025](https://dl.gi.de/items/b9df4765-d1b0-4267-a77c-4ce4ab0ee62d), section 6)
- **`NOT IN` with a null.** If there's a null in the list, no row passes, and a row with a null only passes if the list is empty. For a subquery that runs first, both are known before the rest is compiled, so it costs nothing. If it depends on the outer query, it's an anti join with the condition `y = x OR y IS NULL OR x IS NULL`.
- **`IN` as a value** can also be null, and not only true or false.
- **Errors in groups that nobody needs.** Say the subquery sums up sales for each part, and the sum of part 7 is too large. If the outer query is only about red parts, and part 7 is blue, nobody asked for its sum. Taken literally, it would never be calculated. But if the subquery runs for all parts at once, it is.
  - **Only errors count that an outer row needs,** as for [conditions](20261224-expressions-results.md#rules-for-errors). Otherwise, it would depend on our choices for speed whether a query fails.
  - **How:** if a subquery fails, it runs again with the general method, so only for values that outer rows really have. Only if that fails as well, the query does. So queries that don't fail pay nothing for this.
  - **Speed comes first.** (Kuba) This rule fits that, because it allows every filter, and never needs a check for each row. If it ever stands in the way of something faster, the rule goes.
  - **The other two aren't consistent here.** DuckDB fails, but not if there's also a condition such as `k < 50`, which it can move into the subquery. ([Bugs](other_engine_bugs.md#errors-that-no-row-needs))
- **A single value with several rows** is an error. If it doesn't depend on the outer query, that's always the case, even if no row needs the value. Both other engines do the same.

### What the other two do

**DuckDB 2.0.1 and DataFusion 56.0.0 return the same values for everything that both can run,** so we do the same. We tried 52 small queries in both on 2026-12-25, with nulls, empty results and several matches. DataFusion rejects many of them:

- single values without an aggregate, or without an equality
- `ORDER BY ... LIMIT 1` for each outer row
- subqueries in `ORDER BY`, or in an aggregate such as `sum((SELECT ...))`
- `FROM a, (SELECT ... WHERE x = a.x)` without the word `LATERAL`

**DuckDB is the goal, so we tried 40 kinds of subqueries there.** It runs all but `(k, x) = (SELECT k, y ...)`. With this plan, we'd run 35 of the other 39:

| | |
|---|---|
| **Connected by** | Equalities, inequalities, `<>`, `OR`, two levels up, and values from outside within an aggregate or `GROUP BY` |
| **As** | A value, `EXISTS`, `IN`, also with tuples, `> ALL`, `<= ANY`, and `LATERAL`, also with `LEFT JOIN` |
| **With** | `DISTINCT`, groups, `ORDER BY` with `LIMIT` and `OFFSET`, `WITH`, and other subqueries |
| **In** | `SELECT`, `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT`, aggregates, `CASE`, and `ON` of all joins |
| **Not these four** | `UNION`, window functions, `WITH RECURSIVE` and arrays. We didn't have them at all then. The first two exist since the same day, and the same method works for them, with the outer values as one more key |

The scripts for this weren't kept.

## How it fits into the engine

- **Plans:** the tables of a join are either real ones, or queries of their own, each with the kind of the join. Everything else in a plan stays as it is.
- **The rule** sees a subquery as one more table. Before it can run, its own tables have to be read, which is a query like any other, with its own rule.
- **Results are stored in columns,** as the tables of a join are. Their exact number of rows, and the smallest and largest value of each column, are known by then. So the outer query gets narrow sums and exact bounds, as for finished tables today.
- **If a subquery's result is the largest table,** it comes last, like any other. Then its stored rows are read instead of a file.
- **Nothing is stored if a grouping goes on into another one.** For Q13, which groups groups, that's [built already](20261224-distinct-plan.md#how-it-works).
- **Conditions move inside where that's possible:** those on what a subquery groups by become its filter, and those on its aggregates its `HAVING`.
- **Unused columns** are never calculated, also in a `WITH`, which gets the columns that any of its uses needs.
- **Memory** of stored results counts towards the limit of the query, and is given back after the last use.

## Who builds what

**Two agents at the same time,** once the running ones are merged. (Agreed) One mostly changes the joins themselves, and the other one the front end and how a query is run:

| | Joins | Subqueries |
|---|---|---|
| **1** | **Kinds of joins,** which come next [anyway](20261224-joins-plan.md#who-builds-what): outer, semi and anti joins, in both directions and with marks. Other conditions next to the key. Whether there's a match, as a column. Failing if there are several. Null that matches null. Reading a stored table again | **On their own:** names across levels, results as tables, constants, groups and limits in `FROM`, and `WITH` |
| **2** | **Joins without an equality,** by going through pairs, and with binary search | **With an equality:** finding the keys, and waiting for the right tables. Then all of TPC-H runs |
| **3** | **A single inequality** for aggregates | **The general method,** also for subqueries that refer to a query further out, and running again after an error |
| **4** | | **The rest:** the best rows for each outer row, `ALL` and `ANY`, and subqueries in `ON` of outer joins |

Subqueries within subqueries are part of every step for the second agent, as far as that step goes. Each step is merged on its own. Step 2 for subqueries needs step 1 for joins, and step 3 needs step 2.

## Subqueries on their own, as built

**Built** on 2026-12-25. Everything that doesn't depend on the outer query works: single values and `EXISTS` anywhere in an expression, `FROM` with groups, `DISTINCT` and `LIMIT`, `WITH`, `VALUES`, and queries without a table, such as `SELECT 42`. 600 random queries with up to five levels, and six with 40, gave the same results as DuckDB.

- **A statement is a program of several queries.** Each one can use the results of others, either as a constant or as a table. They run one after the other, and share one memory limit.
- **Constants are put in by the front end.** The runtime calls it again whenever it knows another value. So a value from a subquery is treated as if someone had typed it, also for skipping row groups. Mistakes in the query are still found before anything runs.
- **Queries become one where that's possible,** for example if a subquery in `FROM` is the only table. Then a grouping goes on into the next one, without storing anything.
- **`WITH`:** simple ones are merged wherever they're used. Others run once, with the columns that any of their uses needs.
- **Conditions of the outer query move into the subquery,** and columns and aggregates that nothing needs are neither read nor calculated.
- **An unused `WITH`** may name a table that doesn't exist, as in DuckDB.
- **Errors:** if a condition of the outer query removes a group by its key, an error in that group doesn't count, as [planned](#what-has-to-be-right).

**Not measured yet:** how fast they are, and whether very short queries got slower.

## All other subqueries, as built

**Built** on 2026-12-25: single values, `EXISTS`, `IN`, `ANY` and `ALL`, in every place, at any depth, and connected with the outer query in any way. Also `LIMIT` for each outer row, `LATERAL`, also without the word, and subqueries in `ON`.

- **All 22 TPC-H queries run,** and 61 of TPC-DS's 99 did with this. The other 38 needed `UNION` and the like (23), window functions (11) or `ROLLUP` (4), and run since the same evening. All return the same rows as DuckDB.
- **5,000 random queries** gave the same results as DuckDB, each in four ways: with and without filters from outside, for all keys or only for the outer values, and with the tables in other orders.
- **Each subquery adds columns to the rows of the query around it,** such as its value, or whether it has a match. Everything after that sees them as normal columns.
- **Filters from outside:** a table with a condition is read first if it isn't larger than the subquery's own tables. If at most a third of its rows are left, its keys filter the subquery, as [planned](#only-whats-needed). If there turn out to be more, that stops right there, and the subquery runs without the filter.
- **If a subquery fails for a key that maybe nobody needs,** the statement is planned again, and it only runs for the values that outer rows have. What was calculated before that is kept.
- **A result that's used several times** is calculated once, without conditions from any of its uses.

**What the filters save, a first look:** CPU time of whole processes in ms, on a busy machine:

| | Without | With |
|---|---|---|
| Q2 | 34 | 26 |
| Q17 | 121 | 88 |
| Q20 | 80 | 53 |

On synthetic data, it's up to 3 times less if 0.1% of the keys are needed, and about the same from 30% on.

**Added later on the same day,** because DuckDB can do them as well:

- a subquery in `ON` of a `FULL JOIN` that is about both sides
- a `FULL JOIN` within a subquery whose condition uses the outer query
- an aggregate that's only about the outer query, such as `(SELECT sum(a.x) FROM b)`. As in standard SQL, it belongs to that query
- a subquery without a table that uses the outer query, such as `(SELECT a.x)`

**A wrong result, fixed on the same day:** `NOT IN` within another `NOT IN` lost rows if there were nulls. To know about nulls, the outer one gets a copy of its subquery, and what's known about nulls in there wasn't copied.

**The 11 new TPC-H queries against the other two,** in ms of CPU time for one run on all cores. It's from a busy Graviton5 with 4 cores, the best of 4 to 9 rounds taking turns, and without the time that DuckDB and DataFusion take to start:

| | Ours | DuckDB | DataFusion | Less than the better one |
|---|---|---|---|---|
| Q2 | 19 | 40 | 49 | 2.1x |
| Q4 | 57 | 78 | 89 | 1.4x |
| Q11 | 15 | 31 | 33 | 2.1x |
| Q13 | 75 | 276 | 200 | 2.7x |
| Q15 | 32 | 80 | 156 | 2.5x |
| Q16 | 23 | 40 | 38 | 1.7x |
| Q17 | 81 | 157 | 421 | 1.9x |
| Q18 | 115 | 219 | 408 | 1.9x |
| Q20 | 46 | 109 | 148 | 2.4x |
| Q21 | 165 | 240 | 332 | 1.5x |
| Q22 | 18 | 42 | 37 | 2.1x |

By elapsed time, ten of them were 1.1 to 2.1 times faster, and Q4 wasn't measured. That's what people notice, but it says less on a busy machine.

**Queries without subqueries didn't get slower.** TPC-H's Q6 takes 29.4 ms of CPU time on a single core, and took 29.9 before. Planning takes 2.5 to 8 µs longer.

**`LATERAL` with a `LIMIT` for each outer row** goes through all pairs, but doesn't keep them all. Once all threads together have 256 MB of rows, or the query uses more than half of its memory limit, each thread sorts what it has, and only keeps the first ones of each outer row. Doing that from the start saved more memory, but took 50% more CPU time. CPU time and the most memory, on a busy Graviton5 with 4 cores:

| | Ours | DuckDB |
|---|---|---|
| 5,000 rows on both sides, 12.5M pairs, first 2 | 149 ms, 410 MB | 621 ms, 76 MB |
| 16,000 rows, 128M pairs | 1.1 s, 1,035 MB | 3.6 s, 80 MB |
| 100,000 rows, a key and a range, first 2 | 134 ms, 229 MB | 305 ms, 150 MB |
| The same, only the latest one before | 128 ms, 229 MB | 175 ms, 114 MB |
| Within a key, by another column, first 3 | 9 ms, 34 MB | 50 ms, 86 MB |

- **Memory stops growing** at about 1 GB, also with 1.25 billion pairs.
- **Conditions of the outer query run first,** so that the subquery only sees rows that are needed.

`LATERAL` on the right of a `RIGHT JOIN` or `FULL JOIN` doesn't work in DuckDB either.

**What's left,** from the last report of the agent that built them:

- **Not supported:** three rare kinds, for which nobody has checked DuckDB yet. All of them are in a subquery that depends on another one: a condition of a `FULL JOIN` with a subquery about both sides, a `FULL JOIN` whose left side already used values from outside, and `LATERAL` within brackets that uses a query further out. `(k, x) = (SELECT k, y ...)` isn't supported either, as in DuckDB.
- **Some things read their tables twice:** subqueries in `ON` that run for outer values, and `LATERAL` within brackets.
- **Three levels with `LATERAL` in the middle** can be slow: one random query takes 0.4 to 0.8 s over tables with 200 rows.
- **58 mistakes were put into the code on purpose.** 49 were noticed, and seven more are since then. The other two can't give wrong results. The last few changes, about `LATERAL`, haven't been tested in this way.

## A single inequality, as built

**Built** on 2026-12-25, as [planned](#without-an-equality). The time hardly depends on the number of pairs anymore. Best elapsed times in ms, for `(SELECT sum(t.x) FROM t WHERE ...)` with 1M rows in `t`, on a busy Graviton5 with 4 cores:

| Condition | Outer rows | Through pairs | Now | DuckDB |
|---|---|---|---|---|
| `t.y < o.y` | 100 | 70 | 18 | 332 |
| | 1,000 | 602 | 21 | 2,791 |
| | 5,000 | 3,174 | 29 | 15,525 |
| `t.k = o.k AND t.y < o.y`, 20 keys | 1,000 | 94 | 28 | 388 |
| | 5,000 | 329 | 30 | 1,491 |
| | 20,000 | Not enough memory | 62 | 6,771 |
| The same with 2,000 keys | 20,000 | 88 | 56 | 161 |

- **It isn't only for subqueries.** The compiler recognizes any grouping by all columns of a table that's joined by a range with a single end, and by any number of equalities.
- **How it works:** the table with the outer values is stored and sorted. Each row of the other one is only added to the first row that it counts for. Once all threads are merged, each group is added to the next one, in order.
- **It's used from 8 outer rows per key on.** Going through pairs is faster below that, with 23 against 36 ms for 2 rows per key. If the average is lower, but a few keys have most of the rows, it's used as well. In one such case, that took 28 instead of 689 ms of CPU time.
- **It isn't used** for `DISTINCT` and `median`, whose states can't be added up, for ranges with two ends, and if an aggregate also needs a column of the outer table.
- **Tests:** 720 random queries, each compared with DuckDB, with going through all pairs, and in a random order.

## Testing

- **Random queries against DuckDB,** with all kinds from the table above, with nulls, empty tables, and keys without a match.
- **Nested to any depth:** random queries have up to five levels, with any kind within any other, in every place where an expression can be. Each level can refer to any query around it, and not only to the next one. A few fixed ones have 40 levels.
- **Every subquery runs in all possible ways:** alone, filtered by the outer tables, and with the general method, and semi joins in both directions. The results have to be the same, and so do the errors.
- **The 35 kinds** from [above](#what-the-other-two-do), each on random data.
- **TPC-DS as a test for correct results.** (Agreed) Its queries look different from ours, and DuckDB generates the data. Kuba asked not to focus on transactional workloads. TPC-DS hardly has any: its 99 queries are for reports and analysis. Only a separate part, which we leave out, inserts and deletes rows. ([Specification](https://www.tpc.org/tpc_documents_current_versions/pdf/tpc-ds_v2.8.0.pdf), sections 0.1 and 1.1)

## Goals

- **All 22 TPC-H queries run,** and the 11 new ones are faster than in both DuckDB and DataFusion. These are their times in ms, best of 5 or 6 runs on the same busy machine:

  | | Q2 | Q4 | Q11 | Q13 | Q15 | Q16 | Q17 | Q18 | Q20 | Q21 | Q22 |
  |---|---|---|---|---|---|---|---|---|---|---|---|
  | DuckDB | 26 | 44 | 21 | 108 | 35 | 24 | 76 | 89 | 48 | 113 | 32 |
  | DataFusion | 51 | 58 | 32 | 119 | 103 | 30 | 253 | 214 | 91 | 217 | 31 |

- **Everything that DuckDB can do with subqueries,** as far as we have the feature at all, and to any depth. (Kuba)
- **Without an equality,** we're also faster than DuckDB, and with a single inequality, the time doesn't grow with the number of pairs.
- **Running a subquery the way that the rule chose** takes at most 1.5 times as long as the better one, also on synthetic data with any share of needed keys.
- **Queries without subqueries don't get slower.**

## Choices

Kuba agreed to all of these on 2026-12-25:

1. **Subqueries always become joins,** and never run [once per row](#why-not-once-per-row). That suits analytical queries better than what CockroachDB does. (Kuba)
2. **The general method is included from the start,** and so is everything that DuckDB supports. Claude had suggested leaving it out at first.
3. **The way for a [single inequality](#without-an-equality)** is included as well.
4. **Whatever is fastest decides about [errors that no row needs](#what-has-to-be-right).** Kuba has no strong opinion on what should happen with them, but doesn't want them to stand in the way of optimizations.
5. **`SELECT * FROM (SELECT ... ORDER BY x)` returns sorted rows,** as in DuckDB, if the outer query only filters and calculates. With joins or groups in between, the order is lost. DataFusion ignores the `ORDER BY`.
6. **TPC-DS as a test** for correct results. The data takes 371 MB at the smallest size.
7. **Two agents at the same time,** once the running ones are merged.

## Loose ideas

From Claude, without any commitment:

- **Reading a table once for several subqueries.** Q9 of TPC-DS has 15 single values from the same table, and Q21 of TPC-H reads `lineitem` three times.
- **The latest row before a point in time,** without going through all pairs. For `s.id < t.id ORDER BY s.id DESC LIMIT 2`, the stored rows of a key are sorted by `s.id` already. So each outer row only has to copy the last two of its range. That's only good if the inner table is the smaller one, because it has to be stored and sorted. If it's larger, such as all prices for a few trades, the outer rows can be stored instead, and each inner row is only added to the first one that it counts for, as for sums with an inequality. That needs an aggregate for the row with the largest value. Kuba hasn't seen this idea yet.
- **Using the outer rows for the subquery:** Q17 reads the same rows of `lineitem` twice, once for the average and once to compare with it.
