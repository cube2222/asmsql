# `UNION`, `INTERSECT` and `EXCEPT`: detailed plan

Kuba asked for `UNION` on 2026-12-25, and agreed that `INTERSECT` and `EXCEPT` come with it. Queries without a table, such as `SELECT 42`, are in here as well, because they're often used together.

**Status:** not started. Kuba is away and hasn't seen the details, which are from Claude. It should come after the [subqueries](20261225-subqueries-plan.md), which make results usable as tables.

## What they do

DuckDB 2.0.1 and DataFusion 56.0.0 agree on nearly all of this (tried on 2026-12-25), so we do the same:

- **`UNION ALL`** returns the rows of all queries one after the other. **`UNION`** returns each different row once, where null is equal to null, 0 to -0, and `NaN` to itself.
- **`INTERSECT` and `EXCEPT`** also return each different row once. With **`ALL`**, it counts how often a row is in both. If it's in the first query 3 times and in the second one twice, `INTERSECT ALL` returns it 2 times, and `EXCEPT ALL` once. DataFusion [gets this wrong](other_engine_bugs.md#datafusion).
- **`INTERSECT` comes before the others,** which go from left to right. Brackets change that, and queries in brackets can have their own `ORDER BY` and `LIMIT`.
- **`ORDER BY` and `LIMIT` at the end** are for the whole result, and use the names of the first query.
- **Types** are combined for each column: `INTEGER` with `BIGINT`, whole numbers with decimals and floats, and dates with timestamps. A null fits everything. A different number of columns is an error.
- **`BY NAME`** matches columns by their names, and missing ones are null.

**Where they don't agree:** a date with a number is an error in DuckDB, and works in DataFusion. Ours is an error, because it's probably a mistake. Numbers with text become text in both, and in ours as well, once there are [casts to text](20261225-more-functions-plan.md).

## How it works

**`UNION ALL` needs nothing that stores rows.** Each query has its own pipeline over its own tables, and all of them pass their rows on to the same place:

```
SELECT k, sum(v) FROM (SELECT k, v FROM a WHERE v > 5 UNION ALL SELECT x, y * 2 FROM b) GROUP BY k

a → filter      → group by k ─┐
                              ├→ the same groups → merge → result
b → calculate   → group by x ─┘
```

- **What comes after goes into each query,** as for [simple subqueries](20261224-joins-plan.md#simple-subqueries): the filter, the calculations, and the keys. So each one only reads what's needed, and skips row groups by its own statistics.
- **What's known about a column** is the larger range of all of them. They need the same layout for groups and rows, so the pipelines are made together.
- **With `LIMIT`,** the later ones don't start if the first one had enough rows. The order of the rows is the order of the queries, and then that of the files.
- **With joins in some of them,** the last stage of each one passes on its rows in the same way.

**All others are groupings** over the rows of both sides, with a number for the side that they're from:

| | Rows of the result |
|---|---|
| `UNION` | One for each group |
| `INTERSECT` | One, if there's a row from both sides |
| `EXCEPT` | One, if there are only rows from the first side |
| `INTERSECT ALL` | As many as the side with fewer rows has |
| `EXCEPT ALL` | As many as the first side has more than the second one |

So they get everything that [grouping](20261223-grouping-results.md) has: small tables per thread, partitions, and strings. Only repeating a row in the result is new.

**Another way for `INTERSECT` and `EXCEPT`** is a semi or anti join on all columns. If one side is much smaller, that's faster, because the larger one isn't grouped. The rule for joins could decide that. First we measure whether it matters.

## Queries without a table

`SELECT 42` gets a table with one row and no columns, and `VALUES (1, 'a'), (2, 'b')` one in memory with these rows. Everything after that stays as it is, also `SELECT count(*)`, which is 1, and `WHERE`.

## Testing

- **Random queries against DuckDB:** 2 to 5 queries put together in all ways, with different types, nulls, and rows that repeat, over tables in memory and files, and as subqueries in larger ones.
- **`LIMIT` stops early,** and counts what's read.

## Goals

- `UNION ALL` over two halves of a table takes as long as a query over the whole table.
- The others are faster than in DuckDB and DataFusion.
