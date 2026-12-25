# Lists and `array_agg`: detailed plan

Kuba asked for this plan on 2026-12-25.

**Status:** proposed, with four [questions](#questions). It's built after the [optimizer](20261225-optimizer-plan.md), at the same time as [`WITH RECURSIVE`](20261225-recursive-plan.md). (Kuba) The design is from Claude.

## What for

- **`array_agg`:** in 78 of the 4,713 open queries of SQLStorm, and in 72 of them with `DISTINCT`. All other functions for lists are in 0 to 8 queries.
- **Lists in Parquet files.** Today, we can't read a column with a list at all. From Claude's experience, that matters more in practice than `array_agg`, such as for tags, or for vectors of numbers from language models.
- **Arrays in JSON,** which are only text for us so far.

## What others do

Tried on 2026-12-25 with PostgreSQL 18.7 and DuckDB 2.0.1. DataFusion's tool can't print lists as CSV, so we only know a part of it:

| | PostgreSQL | DuckDB |
|---|---|---|
| `array_agg` with nulls | They stay in the list, unlike for `string_agg` | The same |
| `array_agg` without any row | Null | Null |
| `array_agg(DISTINCT x)` | Sorted, nulls last | In the order in which they first come |
| `(ARRAY[10, 20, 30])[1]` | 10, so counting starts with 1 | The same |
| `[0]` or `[5]` of that | Null | Null |
| `[2:3]` | Both ends count | The same |
| `ARRAY[1, NULL] = ARRAY[1, NULL]` | True, unlike `NULL = NULL` | The same |
| `array_to_string` | Leaves out nulls | The same |
| `unnest` of an empty list | No row | The same |
| How it's printed | `{b,NULL,a}` | `[b, NULL, a]` |

## How a list is stored

**A list is one piece of memory with everything in it, and is handled like text:** 16 bytes with its length and address, or the whole list if it's tiny.

```text
numbers:  count | which ones are null | values
texts:    count | which ones are null | where each one ends | bytes
```

- **So most of the engine works at once,** as it did for [JSON](20261225-json-type-plan.md): storing, copying, grouping, joining, `DISTINCT`, memory limits, and results.
- **Two lists are equal if their bytes are.** For that, each list can only be written in one way. For example, -0 becomes 0, and the place of a null is always 0.
- **Lists in lists** work in the same way, because a list is a text of bytes itself.
- **The price is copying:** a list from a Parquet file is put together first. Without nulls, the numbers in a page are next to each other already, so they can be copied in one go.
- **Alternative:** a list of addresses for texts would save copying long ones, but then nothing that works for text would work for lists.

## What's possible with them

| | |
|---|---|
| **Making them** | `array_agg` with `DISTINCT` and `ORDER BY`, `ARRAY[1, 2]`, `string_to_array`, casts from JSON |
| **Looking into them** | `a[1]`, `a[2:3]`, `array_length`, `cardinality`, `x = ANY(a)`, `array_contains`, `array_position` |
| **Changing them** | `a \|\| b`, `array_append`, `array_to_string` |
| **Rows from them** | `unnest(a)`, in `FROM` and in `SELECT` |
| **Comparing** | `=` and `<`, for sorting as well |

- **`array_agg`** works like [`string_agg`](20261225-string-agg-plan.md#how-string_agg-works), only that the pass at the end writes this layout.
- **`unnest`** makes several rows from one, like a join with several matches. The other columns are copied for each of them, with the kernels for joins.
- **`x = ANY(a)`** runs right on the values, with SIMD for numbers. In a filter over a Parquet file, the list doesn't have to be put together for that, but that's for later.

## Reading them

- **Parquet** marks for each value whether it starts a new list. A kernel turns these marks into the lengths of lists, and copies the values. All encodings work as before, because the values themselves are ordinary columns.
- **JSON files:** a field that's an array in all rows of the sample stays `JSON`, as today. It becomes a list with a cast, such as `(n->'tags')::TEXT[]`.
- **CSV files** have no lists.

## Steps

1. **The type,** with `ARRAY[...]`, looking into lists, comparing and printing
2. **`array_agg` and `unnest`**
3. **Lists in Parquet files**
4. **Casts from JSON,** and the other functions

## Testing

- **Random lists against DuckDB:** empty, with nulls, of texts, in lists, and with a million values.
- **Random Parquet files** with lists, in our own writer, with all encodings and kinds of pages, and lists that go on from one page to the next.
- **All tests for grouping, joins and sorting** get columns with lists as well.

## Goals

- **Faster than DuckDB and DataFusion** for `array_agg`, `unnest`, and reading lists from Parquet files.
- **Queries without lists** don't get slower.

## Not included

- **`STRUCT` and `MAP`,** also in Parquet files.
- **Functions with other functions in them,** such as `list_transform(a, x -> x + 1)`.
- **Distances between vectors.** They'd fit well later, because they're pure SIMD.

## Questions

1. **`array_agg(DISTINCT x)` without an order:** as for `string_agg`, in the order in which they first come?
2. **How are lists printed?** I'd do it as DuckDB, with `[b, NULL, a]`, because it's easier to read, and looks like JSON.
3. **Are lists in Parquet files part of this?** I'd say yes, because it's probably the most useful part.
4. **Can `STRUCT` and `MAP` wait?** Then Parquet files with these can still be read, but not these columns, as today.
