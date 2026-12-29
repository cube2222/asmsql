# Functions over lists

The last part of step 11 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29, and not built yet.

**Goal:** calculate something for each value of a list, or from all of them, without taking the list apart into rows.

```sql
SELECT list_transform(prices, lambda p: p * 1.23), list_filter(tags, lambda t: t <> ''), list_sum(prices), list_sort(tags) FROM orders;
SELECT [p * 1.23 for p in prices if p > 0] FROM orders;
```

**What works today:** making lists, `a[1]`, `a[2:3]`, `list_contains`, `x = ANY(a)`, `array_position`, `list_concat`, `array_to_string`, and `unnest`. `ARRAY(SELECT ...)` is being built. None of the functions in the examples above work yet.

## What others do

- **DuckDB** has all of them. Since 2.0, it's `lambda x: x + 1`. The older `x -> x + 1` is an error, because `->` also reads a field of JSON.
- **PostgreSQL** has no such functions. People write `ARRAY(SELECT x + 1 FROM unnest(a) AS u(x))`.
- **DataFusion 56** doesn't know the arrow in its command-line tool. Look into its documentation before building.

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

**All values of the lists of a batch are one longer batch.** That's what a list column in Parquet is anyway: the values one after the other, and where each list starts.

1. **`list_transform`:** the values become a column, together with the number of the row that each one is from. The lambda is an expression like any other over that column, and over the row's own columns, which are looked up by that number. So it's the same generated code, with SIMD, and without a call for each value. The new list has the same starts.
2. **`list_filter`** is a filter over that column, and then counts what's left of each list.
3. **`list_sum` and the others** add up a run of values for each row. With few values in each, that's one loop over all of them, which ends a row whenever its last value is there.
4. **`list_sort` and `list_distinct`** sort each run. Nearly all lists are short, so a simple way in place is enough, and long ones use what `ORDER BY` has.
5. **`list_reduce`** can't use SIMD, because each step needs the one before. That's a loop with the expression in it.

**Several functions in a row** never make the lists in between: `list_sum(list_filter(list_transform(a, ...), ...))` is one pass over the values.

**`unnest` stays as it is.** But `ARRAY(SELECT f(x) FROM unnest(a) AS u(x) WHERE ...)` and `(SELECT sum(x) FROM unnest(a) AS u(x))` are the same as `list_transform`, `list_filter` and `list_sum`, so they become that. Today, they're joins.

## Where we go further

- **DuckDB also flattens lists,** but calculates one operation after the other, and makes a new list for each function. Here, everything up to the final list is a single kernel.
- **Only the lists that are needed:** if only `len(list_filter(...))` is asked for, nothing is stored.

## What has to work

- **With lambdas:** `list_transform`, `list_filter`, `list_reduce`, their other names (`apply`, `array_apply`, `array_transform`, `array_filter`, `array_reduce`), and `[... for ... in ... if ...]`.
- **Aggregates:** `list_sum`, `list_avg`, `list_min`, `list_max`, `list_count`, `list_any_value`, `list_first`, `list_last`, `list_median`, `list_mode`, `list_unique`, `list_string_agg`, and `list_aggregate(a, 'name')`.
- **Others:** `list_sort`, `list_reverse_sort`, `list_grade_up`, `list_reverse`, `list_distinct`, `list_has_any`, `list_has_all`, `list_intersect`, `list_zip`, `list_resize`, `flatten`, `array_append` and `array_prepend`, as far as they're missing.
- **For vectors:** `list_dot_product`, `list_cosine_similarity` and `list_distance`, for searching in embeddings. Lists of floats with a fixed length are perfect for SIMD, so measure these against DuckDB's.
- **All types of values,** also lists, JSON, and [structs](struct-and-map.md) once they're there.
- **Errors:** one in a lambda only counts for rows that the result needs, as [everywhere else](../clarifications.md#errors).

## Steps

1. The aggregates and the other functions, without lambdas.
2. Lambdas.
3. The rewriting of subqueries over `unnest`, and vectors.

**Tests:** random lists with nulls, empty and very long ones, and random lambdas from the generator of random expressions, against DuckDB, and against the same query with `unnest`.

**Measure:** all three kinds of functions over lists with 3, 30 and 3,000 values, against DuckDB and against `unnest`.
