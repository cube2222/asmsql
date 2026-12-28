# More aggregates, and the best row of each group

**Goal:** the aggregates that everyday queries use and that don't work yet. And "the latest row for each customer" without sorting: `row_number() OVER (PARTITION BY k ORDER BY t DESC) = 1`, where we lead the least among window functions.

## What others do

Tried on 2026-12-28 with PostgreSQL 18, DuckDB 2.0.1 and DataFusion 56:

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `arg_max(a, b)`, `max_by` | - | Leaves out rows where either is null. The first one wins | - | Like DuckDB |
| `first(a)`, `last(a)` | - | By row, also null | Only with `first_value` | Like DuckDB, in the order of the table |
| `any_value(a)` | First that isn't null | The same | The same | The same |
| `bool_and`, `bool_or` of only nulls | Null | Null | Null | Null |
| `every`, `count_if` | Only `every` | Only `count_if` | - | Both |
| `percentile_cont`, `percentile_disc` with `WITHIN GROUP` | Yes | Yes | Only `cont` | Both |
| `quantile_cont`, `quantile_disc`, `quantile` (which is `disc`) | - | Yes | Only `cont` | All |
| Several at once, with a list of fractions | A list | A list | - | A list |
| `mode`, two values that come equally often | The smallest | Either | - | The smallest |
| `corr` where one side is always the same, or of a single row | Null | `NaN` | Null | Null |
| `approx_count_distinct`, `approx_quantile` | - | Yes | As `approx_distinct` | All of these names |

**`row_number() = 1` in DuckDB 2.0.1** never sorts if there's one key in `ORDER BY`, with nulls last, and if the partition only has columns (`topn_window_elimination.cpp`):

- **Up to two columns** besides the partition: a grouping with `max`, or with `arg_max`.
- **More of them:** the grouping only finds the number of the best row, and then the table is read again, with a semi join on these numbers. That's also possible over a filter, and over a join if all columns are from one table. Its hash table has a file and a row number for each group.
- **Something that's calculated,** or a table that can't be read again: all columns go into a single value (`struct_pack`), and are taken out after that.
- **Two keys, or `NULLS FIRST`:** the whole window, with sorting.
- **`DISTINCT ON`** has an `arg_min` for each column, and each of them makes its own copy of a sort key as text. That works with any order.
- **Equal keys:** any row wins, and it changes between runs.

**Our window is already good.** With few groups, threads [only keep the best rows](../architecture/grouping-and-sorting.md) before anything is sorted. So the guess that we have to catch up was mostly wrong. With 10M rows and 8 cores, in ms:

| Groups | Order in the file | Columns | DuckDB | Our window |
|---|---|---|---|---|
| 100 | Random | 2 | 18 | 7.3 |
| | | 10 | 84 | 36 |
| | | 50 | 516 | 269 |
| 100,000 | Random | 2 | 41 | 25 |
| | | 10 | 156 | 114 |
| | | 50 | **645** | 803 |
| 4.3M | Random | 2 | 86 | 43 |
| | | 10 | 351 | 112 |
| | | 50 | 1133 | 761 |
| 100 | By time | 10 | **57** | 123 |
| 100,000 | By time | 10 | 130 | 131 |
| 4.3M | By time | 10 | 371 | 122 |

We're behind if the rows are in the order of time, which is common for events: then every row is better than all before. And with many columns, because we carry all of them.

## Design

1. **What we have already under another name,** only in the front end: `bool_and` is `min`, `bool_or` is `max`, `count_if(x)` is `count(*) FILTER (WHERE x)`, and `every` is `bool_and`.
2. **One new state, the best row:** a group keeps the best key so far, and the values of that row. A row that isn't better only costs one comparison.
   - **It's used for** `arg_max`, `arg_min` and their other names, `first`, `last`, `any_value`, `DISTINCT ON`, and `row_number() = 1` in `QUALIFY` or around a subquery, if nothing else needs the number.
   - **Several of them share it** if they have the same key. So with `row_number() = 1`, all columns of the row come along.
   - **Two rows with the same key:** the first one in the file wins, as [decided](../clarifications.md#windows) for `row_number()`. The place of the row is a part of the key for that. If it costs more than 10%, any of them wins, except for `first` and `last`.
   - **Large rows:** with many columns, or long texts, the group may only keep the place of the row. The columns are read once it's known which rows win. For that, the table has to be one that can be read again.
3. **Quantiles** are like the median: `Aggregate::Middle` gets the place that it looks for. Several quantiles of the same column share one sort, or one selection. With few groups, the [sample for the median](../research/20261228-generating-code.md#other-functions) works for any place.
4. **`corr`, `covar_pop`, `covar_samp`, `regr_slope`, `regr_intercept` and `regr_r2`** need sums of both columns and of their product. As with `stddev`, they go by the distance from the average, so that large numbers don't lose digits.
5. **`bit_and`, `bit_or`, `bit_xor` and `product`** are simple states.
6. **`mode`** groups by the key and the value first, and then keeps the best row by the count.
7. **Approximate ones return the exact result at first,** which is as good as an approximation can be. Our exact ones are fast. Only where DuckDB's approximation is faster than that, a sketch such as HyperLogLog is worth it. That's measured first.

**Where we go further:**

- **The values stay in the row of the group,** packed into as few bits as the statistics allow, like rows that we sort. The key comes first, then the place, and then the values. So a row is better if its numbers are larger, and that's a single comparison for any number of keys. DuckDB has a state for each column, with the key in all of them.
- **Values are only calculated for rows that are better,** and expressions over them only once a group is complete.
- **Large rows are only read once it's known which ones win.** DuckDB does that as well, but looks up each row of the table in a hash table. We have a bit for each row, so row groups, pages and batches without any winner are never touched. And it also works with several keys and with `DISTINCT ON`.
- **Skipping rows early:** if a table is sorted by time, row groups with the newest rows come first, and later ones often can't have a better row for any group. That only works if all groups are known, such as from a join with the customers. It's an idea for later.

**Left out:** `skewness` and `kurtosis` are rare. `histogram` needs `MAP`, which is step 11. `arg_max(a, b, n)` and `max(a, n)` return lists of the best values, and can come after the best row works.

## Steps

1. The names in 1, and `any_value`.
2. The best row for `arg_max` and `arg_min`, then `first` and `last`.
3. `row_number() = 1` and `DISTINCT ON`. Measured against our window and DuckDB, with 100, 100,000 and 5M groups, and with 2, 10 and 50 columns.
4. Quantiles.
5. The rest.

**Tests:** all of them as groups, without groups, with `FILTER` and `DISTINCT`, as window functions where that makes sense, over joins, with only nulls, and with no rows. `row_number() = 1` gets compared with the window that it replaces, in the random tests for windows.

## Choices

- **`any_value`, `first` and `last` take an `ORDER BY`,** as in DuckDB: `first(a ORDER BY b)`. `last` is `first` in the opposite order, so if rows have the same key, it's the last one in the table.
- **In a window with an order or a frame,** `first(a)` is the same as `first_value(a)`.
- **No grouping before joins** for these, because the texts and places of rows would have to survive that.
- **Large rows are read again only right before a query runs** (`read_best_rows_later`). Before that, it's still a window, so that other tables can filter its rows first, as for any window.
- **128 bits of other values** is where that starts. From 20 to 350 bits, both ways differ by at most 10 ms with 10M rows: with many groups, keeping the values is better, and with few, reading them again.
- **Rows of a join are sorted from 1,024 bits on.** With 10 columns, groups take 8 to 27% less time than sorting. But with 47 columns and 4.3M groups, they needed more than the limit of 16 GB, and sorting didn't. No optimization may make a query fail.
- **Without groups, `arg_max(y, x)` first looks for the largest `x`,** and then for its row. That skips most of the file twice.
- **`DISTINCT ON (a) ... ORDER BY b` works,** as in DuckDB. PostgreSQL and DataFusion want `a` first in the order. The result is the same where they allow it.
- **`count_if` is 0 without any rows.** It's null in DuckDB.

## Measurements

10M rows, 8 cores, best of several runs, in ms. "Before" is our `main`, which sorts. The queries are in `local/experiments/best_row`.

| `row_number() = 1`, groups | Order in the file | Columns | DuckDB | Before | Now |
|---|---|---|---|---|---|
| 100 | Random | 2 | 18 | 7.3 | 6.1 |
| | | 10 | 84 | 36 | 22 |
| | | 50 | 516 | 269 | 155 |
| 100,000 | Random | 2 | 41 | 25 | 14 |
| | | 10 | 156 | 114 | 44 |
| | | 50 | 645 | 803 | 298 |
| 4.3M | Random | 2 | 86 | 43 | 31 |
| | | 10 | 351 | 112 | 76 |
| | | 50 | 1133 | 761 | 416 |
| 100 | By time | 2 | 24 | 15 | 13 |
| | | 10 | 57 | 123 | 14 |
| 100,000 | By time | 2 | 47 | 35 | 21 |
| | | 10 | 130 | 131 | 28 |
| 4.3M | By time | 2 | 103 | 52 | 38 |
| | | 10 | 371 | 122 | 85 |

| | Groups | DuckDB | Ours |
|---|---|---|---|
| `DISTINCT ON`, 10 columns | 100 | 188 | 20 |
| | 100,000 | 457 | 40 |
| | 4.3M | 1045 | 97 |
| `arg_max(a, t)` | None | 22 | 1.7 |
| | 100 | 28 | 11 |
| | 100,000 | 59 | 20 |
| | 4.3M | 106 | 38 |
| Four of them, two with text | None | 88 | 3.9 |
| | 100 | 97 | 44 |
| | 100,000 | 201 | 82 |
| | 4.3M | 408 | 107 |

**`GROUP BY` with `max`, `count` and `sum`** takes as long as before: 10.3 ms instead of 11.6 with 100 groups, and 20.0 with 100,000 in both. 25 queries of `scripts/compare`, and similar ones with groups, sorting and texts, took between 0.81 and 1.08 times as long as on `main`. Two other jobs were running during that, so the differences are probably noise.

**Not measured:** what it costs that the place of a row always decides between equal keys.

**State:** steps 1 to 3 work, and the [architecture page](../architecture/grouping-and-sorting.md#the-best-row-of-each-group) says how. Steps 4 and 5 are open. (2026-12-28)
