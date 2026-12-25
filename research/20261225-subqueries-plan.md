# Subqueries: detailed plan

For the last part of [step 4](../current_status.md#4-distinct-counts-functions-and-subqueries). Kuba asked for this plan on 2026-12-25.

**Status: a suggestion from Claude.** Kuba hasn't agreed to anything here yet. What's to decide is at the [end](#choices).

Simple subqueries in `FROM`, which only choose, calculate and filter rows, will be [merged into the query around them](20261224-joins-plan.md#choices), and an agent is building that right now. This plan is about all others.

## In short

- **A subquery becomes a table.** It runs before the query around it needs it, and its result is stored like one of the small tables of a join. Nothing ever runs once per row.
- **If it's a single value that doesn't depend on the outer query,** it becomes a constant. The rest is only compiled after that, so it's as fast as if someone had typed the number.
- **If it does depend on the outer query,** what connects the two becomes the key of a join.
- **Tables of the outer query that are finished filter the subquery,** as they do for each other in [joins](20261224-joins-plan.md#tried-on-real-data). So it only calculates what's needed.
- **No optimizer has to compare costs for that.** Our joins decide between two stages, when real numbers are known, and a subquery is one more stage.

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

- **All that depend on the outer query have an equality with it,** such as `l_partkey = p_partkey`. Only `EXISTS` has other conditions next to it, always a `<>`, in Q21 of TPC-H, and in 16 and 94 of TPC-DS.
- **After this, all of TPC-H runs.** Of TPC-DS, it's at most 61 of 99 queries. The others also need window functions, `UNION` or `ROLLUP`.

Sources: `tpch_queries()` and `tpcds_queries()` in DuckDB 2.0.1, sorted by a script and by reading them

## What the papers say

Until now, we only knew the abstract of the first one. It has two follow-ups by the same group. We read all three as a whole.

- **Running a subquery for each row is hopeless.** With 6M rows in `lineitem`, HyPer took 158 seconds for TPC-H's Q4 in this way, and 7 ms without. ([Neumann and Kemper 2015](https://dl.gi.de/items/137d6917-d8fe-43aa-940b-e27da7c01625), section 5)
- **Their method works for every query.** First, collect all different values that the outer query passes to the subquery. Then join them with the subquery's tables, and calculate everything for all of these values at once, by grouping by them. At the end, join the result with the outer query. (section 3)
- **There's a shortcut if the connection is an equality.** With `l_partkey = p_partkey`, the subquery can group by its own `l_partkey`, and doesn't need the values from outside at all. The catch is that it then calculates groups that nobody needs. So "the query optimization has to compare the costs of both alternatives". (section 4)
- **Subqueries within subqueries can go wrong** if they're handled from the inside out. The values of all levels are then combined with each other. Umbra ran out of 120 GB of memory for one such query, and needed 33 ms after a change. ([Neumann 2025](https://dl.gi.de/items/b9df4765-d1b0-4267-a77c-4ce4ab0ee62d), sections 2.3 and 5) This doesn't happen with the shortcut (our conclusion), because the values from outside aren't joined.
- **Two more kinds of joins are needed:** one that returns whether there's a match instead of removing rows, for `EXISTS` within an `OR`, and one that fails if there are several matches. ([Neumann, Leis and Kemper 2017](https://dl.gi.de/items/c5f7c49f-1572-490e-976a-cc4292519bdd), sections 3.2 and 3.3)

**DuckDB uses the method from 2015,** according to the paper from 2025. DataFusion can't run some of these queries ([tried](#what-the-other-two-do)).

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

**If a subquery is in another one,** the innermost goes first. A condition that refers to a query even further out just moves up by one level, and is then a condition of the query in between.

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

**So the rule needs one addition:** a subquery waits for another table only if nothing in it [can fail](#what-has-to-be-right), and if all of this is true. Otherwise, it runs right away.

1. They share a key, so the table can filter it.
2. At most about a third of that table's rows are left, after its own conditions and other tables.
3. That's fewer rows than the subquery would read.

In Q18, no table has any conditions, so the subquery runs first. Then its 57 orders filter everything else, which is the best that can happen.

- **The numbers for that are the ones that the rule [has anyway](20261224-joins-plan.md#which-table-comes-last):** footers, samples, and finished tables. How many groups a subquery is going to have isn't needed, which is good, because that's hard to know before.
- **The filter is only there for speed,** so it can be turned off while the subquery runs if it removes too little, like the [Bloom filter](20261224-joins-plan.md#the-tables) in front of a hash table.

### Matches in both directions

**For a semi join, either side can be the small one:**

- **The subquery is smaller,** as in Q16 with its 4 suppliers. It's stored, and the outer rows are looked up in it. That's a filter like any other.
- **The outer query is smaller,** as in Q4: 57,218 orders are left, but the subquery has 3.8M rows. Then the orders are stored, and the subquery's rows are looked up in them, and **mark** the ones that they find. After that, the query goes on with the orders that are marked, or for an anti join, with the others.

Marking takes one bit for each different key, because that's what a lookup finds. If there are other conditions, such as `<>` in Q21, it takes one for each row.

**Q21 as an example,** with suppliers who were the only one to deliver late in an order. `lineitem` is in there three times:

1. Store the 400 or so suppliers from Saudi Arabia.
2. Read `lineitem`, and store the rows from these suppliers that were late.
3. Read it again, and mark the stored rows whose order has another supplier.
4. Read it a third time, and mark those with another supplier who was late as well.
5. Read `orders`, and look up the stored rows that have the first mark, but not the second one.

**This needs one new ability: reading a stored table again,** as if it was a file. Outer joins need it as well, for rows without a match, and so does a `WITH` that's used twice.

## What has to be right

- **`count` of nothing is 0.** A key without any rows isn't in the subquery's table at all. So the join has to return 0 for `count`, and null for everything else. The first published rules got this wrong, which became known as the count bug. ([Neumann 2025](https://dl.gi.de/items/b9df4765-d1b0-4267-a77c-4ce4ab0ee62d), section 6)
- **`NOT IN` with a null.** If there's a null in the list, no row passes, and a row with a null only passes if the list is empty. For a subquery that runs first, both are known before the rest is compiled, so it costs nothing. If it depends on the outer query, it's an anti join with the condition `y = x OR y IS NULL OR x IS NULL`.
- **`IN` as a value** can also be null, and not only true or false.
- **Errors in groups that nobody needs.** With a filter, the subquery doesn't calculate them, and without, it does. Whether a query fails mustn't depend on such decisions. So errors in a subquery always count, as if it ran on its own, and it's only filtered by outer tables if nothing in it can fail. That's similar to sums of groups today, which count even if `HAVING` would remove the group.
  - **The price:** in files without statistics, such as JSON and CSV, nearly every sum could fail. So subqueries over these don't get the filter.
- **A single value with several rows** is an error. If it doesn't depend on the outer query, that's always the case, even if no row needs the value. Both other engines do the same.

### What the other two do

**DuckDB 2.0.1 and DataFusion 56.0.0 return the same values for everything that both can run,** so we do the same. We tried 52 small queries on 2026-12-25, with nulls, empty results and several matches. The differences:

| | DuckDB | DataFusion | Suggested for us |
|---|---|---|---|
| A single value for each row, without an aggregate | Works, fails if there are several | Error | Works, as in DuckDB |
| `ORDER BY ... LIMIT 1` for each outer row | Works | Error | [An error for now](#what-stays-an-error) |
| A single value, connected by `t.k < o.k`, alone or next to an equality | Works | Error | An error for now |
| In `ORDER BY`, or in an aggregate such as `sum((SELECT ...))` | Works | Error | Works |
| `FROM a, (SELECT ... WHERE x = a.x)` without `LATERAL` | Works | Error | Works, and with `LATERAL` as well |
| `SELECT * FROM (SELECT ... ORDER BY x)` | Sorted | Not sorted | Sorted, see [choices](#choices) |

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

## What stays an error

- **Joins without any equality,** as [before](20261224-joins-plan.md#sql). That includes subqueries whose only connection is something like `t.x < o.x`.
- **A single value with an equality and other conditions,** such as `t.k = o.k AND t.y < o.y`. This needs the general method from the paper: storing the outer rows, collecting their different values, joining those with the subquery, and joining the result with the stored rows. Everything for that is there after this plan, but no query of the two benchmarks needs it.
- **`ORDER BY` with `LIMIT` for each outer row.** This needs the best rows of each group, which is a kind of aggregate that we don't have.
- **`WITH RECURSIVE`, `UNION`, window functions,** and `x > ALL (...)`.

## Who builds what

1. **The kinds of joins first,** which come next [anyway](20261224-joins-plan.md#who-builds-what). For subqueries, that agent needs more on its list than what's in the plan for joins:
   - semi and anti joins in both directions, with marks
   - other conditions next to the key, checked for each match until one fits
   - whether there's a match, as a column
   - failing if there are several matches
   - reading a stored table again
2. **Subqueries on their own,** by a second agent that can start at the same time: names across levels, results as tables, constants, groups and limits in `FROM`, and `WITH`. It mostly changes the front end and how a query is run, and the first one mostly the joins themselves. Once both are done, Q11, 13, 15, 16 and 18 run.
3. **Subqueries that depend on the outer query,** after that: finding the keys, waiting for the right tables, and errors in groups. Then Q2, 4, 17, 20, 21 and 22 run as well.

## Testing

- **Random queries against DuckDB,** with all kinds from the table above, up to three levels deep, with nulls, empty tables, and keys without a match.
- **Every subquery runs both ways,** alone and filtered by the outer tables, and semi joins in both directions. The results have to be the same, and so do the errors.
- **TPC-DS as a test for correct results,** if Kuba agrees. Its queries look different from ours, and DuckDB generates the data.

## Goals

- **All 22 TPC-H queries run,** and the 11 new ones are faster than in both DuckDB and DataFusion. These are their times in ms, best of 5 or 6 runs on the same busy machine:

  | | Q2 | Q4 | Q11 | Q13 | Q15 | Q16 | Q17 | Q18 | Q20 | Q21 | Q22 |
  |---|---|---|---|---|---|---|---|---|---|---|---|
  | DuckDB | 26 | 44 | 21 | 108 | 35 | 24 | 76 | 89 | 48 | 113 | 32 |
  | DataFusion | 51 | 58 | 32 | 119 | 103 | 30 | 253 | 214 | 91 | 217 | 31 |

- **Running a subquery the way that the rule chose** takes at most 1.5 times as long as the better one, also on synthetic data with any share of needed keys.
- **Queries without subqueries don't get slower.**

## Choices

For Kuba to decide:

1. **The approach:** subqueries become tables and constants, and the rule for joins decides when each one runs. There's no fallback that runs a subquery for each row, so what we can't transform is an error.
2. **Leaving out the general method** from the paper for now, because no query in the two benchmarks needs it. The alternative is a fourth step right after the others.
3. **Errors in a subquery always count,** also in groups that the outer query doesn't need. The alternative is to only count those that a row really uses, as for conditions. That would be friendlier, but every calculation in a subquery would have to remember for each group whether it failed.
4. **`SELECT * FROM (SELECT ... ORDER BY x)` returns sorted rows,** as in DuckDB, if the outer query only filters and calculates. With joins or groups in between, the order is lost. DataFusion ignores the `ORDER BY`.
5. **TPC-DS as a test,** and maybe as a benchmark later. The data takes 371 MB at the smallest size.
6. **Two agents at the same time** for the first two steps, once the running ones are merged.

## Loose ideas

From Claude, without any commitment:

- **Reading a table once for several subqueries.** Q9 of TPC-DS has 15 single values from the same table, and Q21 of TPC-H reads `lineitem` three times.
- **Grouping instead of `<>`:** whether an order has another supplier can be seen from its smallest and largest one. So Q21 wouldn't have to compare any pairs.
- **Using the outer rows for the subquery:** Q17 reads the same rows of `lineitem` twice, once for the average and once to compare with it.
