# Functions over lists

The last part of step 11 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29. The first two steps are built, and so are the functions for vectors. What's left is at [the end](#whats-left).

**Goal:** calculate something for each value of a list, or from all of them, without taking the list apart into rows.

```sql
SELECT list_transform(prices, lambda p: p * 1.23), list_filter(tags, lambda t: t <> ''), list_sum(prices), list_sort(tags) FROM orders;
SELECT [p * 1.23 for p in prices if p > 0] FROM orders;
```

**What worked before:** making lists, `a[1]`, `a[2:3]`, `list_contains`, `x = ANY(a)`, `array_position`, `list_concat`, `array_to_string`, `unnest` and `ARRAY(SELECT ...)`.

## What others do

- **DuckDB** has all of them. Since 2.0, it's `lambda x: x + 1`. The older `x -> x + 1` is an error, because `->` also reads a field of JSON.
- **PostgreSQL** has no such functions. People write `ARRAY(SELECT x + 1 FROM unnest(a) AS u(x))`.
- **DataFusion 56** takes both ways to write a lambda, but only with another dialect, such as `SET datafusion.sql_parser.dialect = 'duckdb'`.

| In DuckDB 2.0.1 | |
|---|---|
| `lambda x, i: x + i` | `i` is the place, from 1 |
| `list_filter([1, NULL, 3], lambda x: x > 1)` | `[3]`, so null counts as no |
| `list_transform(NULL, ...)` | Null |
| `list_reduce([], ...)` | Error, and with a start value, that one |
| `list_reduce([1, NULL, 2], lambda a, b: a + b)` | Null |
| A lambda within another one, and columns of the row | Works |
| A subquery in a lambda | Error |
| `list_sum([1, NULL])`, `list_sum([])` | 1, null |
| `list_distinct([1, NULL, 1])` | `[1]`, without the null |
| `list_sort([3, NULL, 1, 2])` | `[1, 2, 3, NULL]` |

**We follow DuckDB,** and also take the arrow, because many queries still have it. If its left side is a column, it's JSON, and if it's a name that nothing has, or several in parentheses, it's a lambda.

## How it works

**Functions without a lambda** (`text/list/`) have a kernel each, which works right on the memory of a list. Its numbers are next to each other there, so there's nothing to flatten.

- **Sums, the smallest value and so on** (`fold.rs`) take 16 bytes at a time, and 64 in long lists. A null has a 0 in its place, so sums don't have to look for nulls.
- **Sorting** (`sort.rs`) merges. Four numbers at a time are sorted without a branch, and then runs of 4, 8, 16 and so on are merged from both ends at once. Texts are sorted by their first 8 bytes, together with their places.
- **Everything about sets** starts with sorted lists: `list_distinct`, `list_unique`, `list_mode`, `list_has_any`, `list_has_all` and `list_intersect`.

**With a lambda, all lists of a batch become a table** (`runtime/src/each_value.rs`), as casts of lists did before:

```
lists       values   places   rows         results   lists
[7, 8]      7        1        0            8         [8, 9]
[]      →   8        2        0       →    9     →   []
[NULL]      NULL     1        2            NULL      [NULL]
```

1. **The lambda is an expression over that table,** so it's compiled as any other one, with SIMD, filters and functions of text. Columns of the row are looked up by the row's number. Whatever doesn't depend on the value is only calculated once for each row, unless it can fail.
2. **That's a loop of its own.** The pipeline of the query gets a column that's made before it, like `s || t` or `repeat(s, n)`. So nothing else has to know about it.
3. **A list can be much longer than a batch.** Then its values come in several, and what's found so far stays in memory until the last one. That's about as much as the list itself.
4. **Several functions in a row become one:** `list_transform(list_filter(a, f), g)` is a single table with a filter. The new list is only made at the end, and also for `list_sum` of it. That costs about a nanosecond for each value, so there's no version without it.
5. **`list_reduce`** (`runtime/src/reduce.rs`) can't use SIMD within a list, because each step needs the one before. Instead, all lists of a batch take the same step at the same time.

**`unnest` stays as it is.**

## Where we go further

- **DuckDB also flattens lists,** but calculates one operation after the other, and makes a new list for each function. Here, everything up to the final list is a single kernel.
- **Only the lists that are needed:** if only `len(list_filter(...))` is asked for, nothing is stored.

## What has to work

- **With lambdas:** `list_transform`, `list_filter`, `list_reduce`, their other names (`apply`, `array_apply`, `array_transform`, `array_filter`, `array_reduce`), and `[... for ... in ... if ...]`.
- **Aggregates:** `list_sum`, `list_avg`, `list_min`, `list_max`, `list_count`, `list_any_value`, `list_first`, `list_last`, `list_median`, `list_mode`, `list_unique`, `list_string_agg`, and `list_aggregate(a, 'name')`.
- **Others:** `list_sort`, `list_reverse_sort`, `list_grade_up`, `list_reverse`, `list_distinct`, `list_has_any`, `list_has_all`, `list_intersect`, `list_zip`, `list_resize`, `flatten`, `array_append` and `array_prepend`, as far as they're missing.
- **For vectors:** `list_dot_product`, `list_cosine_similarity` and `list_distance`, for searching in embeddings. Lists of floats with a fixed length are perfect for SIMD, so measure these against DuckDB's.
- **All types of values,** also lists, JSON and structs.
- **Errors:** one in a lambda only counts for rows that the result needs, as [everywhere else](../clarifications.md#errors).

## Measured

CPU time in ms for 15M values, with DuckDB 2.0.1 in brackets. The tables come from `local/experiments/list_functions/make.sh`.

| | 3 values in each list | 30 | 3,000 |
|---|---|---|---|
| `list_sum(a)` | 56 (206) | 17 (159) | 18 (203) |
| The same with `(SELECT sum(x) FROM unnest(a) AS u(x))` | 843 (9,313) | 190 (1,129) | 92 (389) |
| `list_max(a)` | 58 (217) | 18 (155) | 18 (202) |
| `list_sort(a)` | 92 (689) | 130 (746) | 251 (1,148) |
| `list_sort(s)`, texts | 283 (858) | 357 (1,041) | 853 (2,499) |
| `list_distinct(a)` | 99 (1,477) | 142 (1,350) | 264 (1,710) |
| `list_has_any(a, [5, 77, 1234])` | 142 (935) | 149 (581) | 266 (670) |
| `list_transform(a, lambda v: v + 1)[1]` | 101 (230) | 51 (183) | 62 (225) |
| The same with `ARRAY(SELECT v + 1 FROM unnest(a) AS u(v))` | 1,169 (11,429) | 287 (1,581) | 136 (579) |
| `list_sum(list_transform(a, lambda v: v * 2 + 1))` | 118 (323) | 55 (249) | 66 (301) |
| `len(list_filter(a, lambda v: v > 50000))` | 90 (269) | 41 (215) | 44 (236) |
| `list_filter`, then adding a column to each value, then `list_sum` | 127 (374) | 65 (262) | 66 (297) |
| `list_transform(s, lambda v: upper(v))[1]`, texts | 256 (414) | 184 (382) | 361 (787) |
| `list_reduce(a, lambda r, v: (r + v) % 1000, 0)` | 195 (376) | 102 (252) | 132 (315) |

That includes reading the lists from Parquet, which is most of it for sums. For 20,000 vectors with 768 floats, `list_cosine_similarity` with a single one takes 43 ms (212), of which 37 are for reading them. With 20 of them, it's 80 ms (405), so about 0.1 µs for each pair.

## Subqueries as functions

Designed and built on 2027-01-01. In PostgreSQL and BigQuery, there are hardly any functions for this, so people write subqueries over the values of a list:

```sql
SELECT ARRAY(SELECT x + 1 FROM unnest(a) AS u(x)),                       -- list_transform(a, lambda x: x + 1)
       (SELECT sum(x) FROM unnest(a) AS u(x) WHERE x > 3),               -- list_sum(list_filter(a, lambda x: x > 3))
       (SELECT p.value FROM unnest(params) AS u(p) WHERE p.key = 'page') -- list_filter(params, lambda p: p.key = 'page')[1].value
FROM events WHERE EXISTS (SELECT 1 FROM unnest(tags) AS u(x) WHERE x = 'b');
```

**What others do:**

- **PostgreSQL** runs the subquery for each row.
- **DuckDB** joins the rows with the results for all different lists, as we did so far.
- **Trino** [gives each row a number](https://github.com/trinodb/trino/blob/master/core/trino-main/src/main/java/io/trino/sql/planner/iterative/rule/DecorrelateInnerUnnestWithGlobalAggregation.java), makes a row for each value next to all columns of the row, and groups by the number. So there's no join, but still a group for each row.
- **Spark** has functions with lambdas since 2.4, because [taking arrays apart and collecting them again is expensive](https://www.databricks.com/blog/2017/05/24/working-with-nested-data-using-higher-order-functions-in-sql-on-databricks.html). Rewriting such a query is up to the user.
- **BigQuery's** documentation teaches [exactly these forms](https://docs.cloud.google.com/bigquery/docs/arrays). How it runs them isn't public.

**Where we go further:** the subquery is turned into the function while planning. So both ways to write it are equally fast, and there's neither a join nor a group.

### How

`front_end/over_list.rs` does it, before a subquery would be joined. The columns of `unnest(a) AS u(x, i)` stand for the argument of a lambda and its place, and then everything in the subquery is resolved as usual: `WHERE` becomes the filter, and `SELECT` the value. So names, types and errors are the same as before.

**Aggregates** are resolved to the same parts as for groups, and each part has a function: `avg(x)` is the average of a list, and `count(*)` its length. What's calculated from them stays, and so do `HAVING` and `LIMIT`.

| | Becomes |
|---|---|
| `WHERE` | A filter. Null counts as no |
| `ARRAY(SELECT f(x) ...)` | The list with `f(x)`. Nothing is an empty list, also if `a` is null |
| `array_agg` | The same, but nothing is null |
| `ORDER BY x` in there | A sorted list. By anything else, the places are sorted, and then the values are fetched |
| `count`, `sum`, `avg`, `min`, `max`, `stddev`, `string_agg`, `first`, `any_value`, `arg_max` and so on | The function of the list. `count` of a null list is 0, all others are null |
| `FILTER (WHERE ...)` and `DISTINCT` within `count`, `sum` and `avg` | Another filter, and `list_distinct` |
| `EXISTS`, `IN`, `ANY`, `ALL` | Whether any value is left. For `IN` and so on, nulls make it null, as usual |
| A single value, or the first one with `LIMIT 1` | The list of the places that pass, and then the value at the first of them. Without `LIMIT`, several are an error, as before |
| `WITH ORDINALITY` | The place that a lambda can get |
| Columns of the outer row | The same as in a lambda |
| A subquery in there that's also one over a list | A lambda in a lambda |
| `LATERAL (SELECT min(x), max(x) FROM unnest(t.a) AS u(x))` | Columns of the same row |

**Errors** only count where something is needed, and none of them may be new:

- For a single value, the place comes first. So for `['5', 'no']`, `(SELECT x::INTEGER FROM unnest(a) AS u(x) LIMIT 1)` is 5, as with the join and in PostgreSQL. DuckDB fails.
- `count(x::INTEGER)` only asks whether there's a value, so that never fails.
- `EXISTS` and `IN` look at all values, as the join did. PostgreSQL stops at the first match.

**Many rows with the same list,** such as after a join, or for tags: the join with numbers calculates something for each different list, and a function for each row. So each batch looks at its first 128 rows. If at least 8 of these have a list that was there before, it looks for all of them, and functions with a lambda and sorting only run once for each. (`runtime/src/repeats.rs`) What that brings, and where it's not enough, is in the [notes](../research/20261228-joins-and-subqueries.md#over-a-list-from-the-outer-row).

**What stays a join:**

- Several lists or other tables in `FROM`, `GROUP BY`, window functions, `DISTINCT`, and `LIMIT` with more than one row.
- Aggregates without a function: medians and other quantiles, `bit_or`, `mode`, and `DISTINCT` in `array_agg` and `string_agg`.
- Sums of decimals with more than 9 digits, because they could need more than 64 bits, and the sum of a list can't have these.
- Lists that are the same for all rows. There, a join can look values up.
- Random numbers, and subqueries in there that read a table.

If anything isn't possible on the way, the subquery is joined as before, so this never causes an error.

## What's left

- **Subqueries that are still joined,** although a function could do it: medians and other quantiles, sums of decimals with more than 9 digits, several lists in one `unnest`, and `LIMIT` with more than one row.
- **Thousands of different lists that each come many times:** a function of texts takes a third longer there than with the join. Results would have to be kept for more than one batch.
- **`len(list_filter(...))`** doesn't need the list itself.
- **Lists of structs,** and `list_zip`, which makes such. **Done.**
- **Rare functions:** `list_select`, `list_where`, `a[1:4:2]`, quantiles, `entropy`, `histogram`, `skewness` and `kurtosis`.
- **`list_sum` of a `DECIMAL(38, 2)[]`,** because lists can't have decimals with more than 18 digits yet.
