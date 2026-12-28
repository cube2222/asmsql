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

**`row_number() = 1`:** DuckDB 2.0.1 already turns it into a grouping. Its `EXPLAIN` has no window for `SELECT * FROM t QUALIFY row_number() OVER (PARTITION BY k ORDER BY t DESC) = 1`, but the aggregate `arg_max_nulls_last`. We sort, so that's where we have to catch up.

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

- **The values stay in the row of the group,** with a layout that's made for the query. DuckDB packs all columns into a single value for this aggregate, and unpacks it after that. (That's a guess from its plan, and should be checked)
- **Large rows are only read once it's known which ones win,** see above. With 50 columns, that should save most of the work.
- **Skipping rows early:** if a table is sorted by time, row groups with the newest rows come first, and later ones often can't have a better row for any group. That only works if all groups are known, such as from a join with the customers. It's an idea for later.

**Left out:** `skewness` and `kurtosis` are rare. `histogram` needs `MAP`, which is step 11. `arg_max(a, b, n)` and `max(a, n)` return lists of the best values, and can come after the best row works.

## Steps

1. The names in 1, and `any_value`.
2. The best row for `arg_max` and `arg_min`, then `first` and `last`.
3. `row_number() = 1` and `DISTINCT ON`. Measured against our window and DuckDB, with 100, 100,000 and 5M groups, and with 2, 10 and 50 columns.
4. Quantiles.
5. The rest.

**Tests:** all of them as groups, without groups, with `FILTER` and `DISTINCT`, as window functions where that makes sense, over joins, with only nulls, and with no rows. `row_number() = 1` gets compared with the window that it replaces, in the random tests for windows.

**State:** designed, not started. (2026-12-28)
