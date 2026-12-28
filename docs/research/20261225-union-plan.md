# `UNION`, `INTERSECT` and `EXCEPT`: detailed plan

Kuba asked for `UNION` on 2026-12-25, and agreed that `INTERSECT` and `EXCEPT` come with it. Queries without a table, such as `SELECT 42`, are in here as well, because they're often used together.

**Status:** all of it [works](#as-built) since 2026-12-25, also `UNION ALL` without storing rows. The details are from Claude, and Kuba hasn't commented on them.

## What they do

DuckDB 2.0.1 and DataFusion 56.0.0 agree on nearly all of this (tried on 2026-12-25), so we do the same:

- **`UNION ALL`** returns the rows of all queries one after the other. **`UNION`** returns each different row once, where null is equal to null, 0 to -0, and `NaN` to itself.
- **`INTERSECT` and `EXCEPT`** also return each different row once. With **`ALL`**, it counts how often a row is in both. If it's in the first query 3 times and in the second one twice, `INTERSECT ALL` returns it 2 times, and `EXCEPT ALL` once. DataFusion [gets this wrong](../other_engine_bugs.md#datafusion).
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

## As built

**Built** on 2026-12-25, in two steps: first with stored rows, and then without them for `UNION ALL`.

- **78 of TPC-DS's 99 queries ran with it,** 17 more than before, with the same rows as in DuckDB. The other 21 needed [window functions or `ROLLUP`](20261225-windows-and-rollup-plan.md), and run since the same evening.
- **Sides that only filter and calculate aren't stored.** Their batches go straight into the same groups, totals or rows, one table after the other. With a `LIMIT`, later tables aren't read once there are enough rows.
- **Everything else is stored first:** sides with groups, a sort, a limit or a join. Then all sides run completely, also with a `LIMIT`, so an error in a later one always counts.
- **In a chain without brackets,** each side is converted directly to the type that fits all of them, as in DuckDB. So `SELECT 1 UNION ALL SELECT 1.5 UNION ALL SELECT 'a'` starts with `1`, and not with `1.0`.
- **`ORDER BY`** only knows the names of the first side. DuckDB also takes those of the others.
- **1,000 sides** work.
- **Not supported:** JSON next to numbers or dates, and true or false next to numbers.

**A `UNION ALL` of two halves costs as much as the whole table,** which was the goal. CPU time in ms, for 20M rows in two files, on a busy Graviton5 with 4 cores:

| | Whole table | Two halves |
|---|---|---|
| Sums | 33.7 | 35.1 |
| 100 groups | 57.6 | 58.8 |
| 1M groups | 157 | 156 |
| The first 10 rows | 4 | 7.7 |

**Against the others,** CPU time in ms, with 20M rows on each side, and 5M for text:

| | Ours | DuckDB | DataFusion |
|---|---|---|---|
| `UNION ALL`, then groups | 342 | 1,522 | 1,386 |
| `UNION`, many different numbers | 380 | 936 | 1,215 |
| `UNION` of text | 271 | 673 | 642 |
| `INTERSECT` | 429 | 544 | 1,199 |
| `INTERSECT`, few rows on one side | 33 | 213 | 75 |
| `EXCEPT` | 420 | 1,495 | 1,194 |
| `EXCEPT`, few rows on the left | 102 | 647 | 136 |

- **For `INTERSECT` and `EXCEPT`, a small side filters the other one first,** if it turns out to have at most an eighth of its rows. That was measured with 36 queries over numbers and text. At an eighth, filtering is 1.06 to 1.35 times faster in all of them, and at a quarter it's a tie or slower.

**A `UNION ALL` that's joined** was slow at first, because it was stored. The last column is our time for the same join with only one of the two sides:

| | Ours | DuckDB | DataFusion | One side |
|---|---|---|---|---|
| Joined with 1,000 rows | 204 | 135 | 202 | 40 |
| The same, 5% match | 187 | 71 | 71 | 21 |
| Joined with 1M rows | 200 | 201 | 300 | 43 |
| Joins on both sides, then `UNION ALL` | 264 | 136 | 206 | 40 |

**Since the evening of 2026-12-25, these rows aren't stored anymore.** For a join, the union is one more kind of table: whoever scans it doesn't know that it's made of others. So it can be stored, looked up from, come last, or be sampled, and each side skips what it can with its own statistics.

- **A side is still stored first** if it has groups, joins, a sort or a limit, or if calculating one of its columns could fail.
- **It's 1.8 times faster in total,** and nothing got slower. Best of 10 runs in ms, with both versions taking turns on a quiet Graviton5 with 4 cores, from the agent that built it:

  | | Before | Now | CPU time |
  |---|---|---|---|
  | 20M rows, joined with 1,000 | 47.8 | 13.2 | 177 → 43 |
  | The same, 5% match | 52.7 | 12.7 | 192 → 44 |
  | Joined with 1M rows | 62.7 | 24.6 | 232 → 86 |
  | The same, 5% match | 55.4 | 15.5 | 203 → 56 |
  | Calculated columns | 78.8 | 49.8 | 289 → 187 |
  | With text | 10.7 | 5.2 | 36 → 17 |
  | A union that has to be stored | 13.5 | 12.8 | 47 → 46 |
  | A union of groups | 41.1 | 39.0 | 142 → 141 |
  | TPC-DS's Q54 | 27.5 | 12.7 | 69 → 25 |
  | TPC-DS's Q2 | 22.7 | 15.2 | 77 → 49 |
  | TPC-DS's Q71 | 15.3 | 15.4 | 33 → 32 |

- **Still open:** joins on both sides and then a `UNION ALL`, the last row of the table above. Such a side would store its other tables first, and then pass on the batches of its last one, as for groups. The larger part is that filters from the outer join have to get through the side's own join, which is something for the [optimizer](20261225-optimizer-plan.md).

**What didn't help:**

- **An anti join for `EXCEPT` with two large sides,** with 585 against 428 ms for grouping.
- **Filtering first if the smaller side has at least a quarter of the rows,** which was up to 1.8 times slower.

**Not measured:** many columns, mostly nulls, files from PyArrow, and `INTERSECT ALL` and `EXCEPT ALL`, where rows of the result are repeated in Rust.

**34 mistakes were put into the code on purpose,** also for the functions. 33 are noticed, three of them only since there are new tests, and the last one can't change a result.

## Queries without a table

`SELECT 42` gets a table with one row and no columns, and `VALUES (1, 'a'), (2, 'b')` one in memory with these rows. Everything after that stays as it is, also `SELECT count(*)`, which is 1, and `WHERE`.

## Testing

- **Random queries against DuckDB:** 2 to 5 queries put together in all ways, with different types, nulls, and rows that repeat, over tables in memory and files, and as subqueries in larger ones.
- **`LIMIT` stops early,** and counts what's read.

## Goals

- `UNION ALL` over two halves of a table takes as long as a query over the whole table.
- The others are faster than in DuckDB and DataFusion.
