# Lists and `array_agg`: detailed plan

Kuba asked for this plan on 2026-12-25.

**Status:** Kuba agreed to it on 2026-12-25, with his [choices](#choices). It's built after the [optimizer](20261225-optimizer-plan.md), at the same time as [`WITH RECURSIVE`](20261225-recursive-plan.md). (Kuba) The design is from Claude.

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

**A list is one gapless range of memory, with its values in binary.** Nothing is ever written out as text. The rest of the engine sees 16 bytes for it, with the length in bytes and the address:

```text
numbers:  count | which ones are null | values, with 4 or 8 bytes each
texts:    count | which ones are null | where each one ends | bytes
```

**That's how the engine sees a string as well:** some bytes with a length and an address, and it doesn't care what they mean. So most of the engine works at once, as it did for [JSON](20261225-json-type-plan.md): storing, copying, grouping, joining, `DISTINCT`, memory limits, and results.

- **It's efficient to work with:** the values of a list are next to each other, so SIMD can go right over them. Finding the fifth number only takes a few instructions.
- **Tiny lists,** with at most 12 bytes in total, are in the 16 bytes themselves, without any address.
- **Two lists are equal if their bytes are.** For that, each list can only be written in one way. For example, -0 becomes 0, and the place of a null is always 0.
- **Lists in lists** work in the same way, because the inner ones are just bytes with a length.

**What others do.** DuckDB, ClickHouse, and Arrow (so DataFusion as well) all keep the values of many lists in one long column, and each list is a place in it:

- **ClickHouse** and **Arrow** store where each list ends, so all lists are in order and without gaps. ([`ColumnArray.h`](https://github.com/ClickHouse/ClickHouse/blob/master/src/Columns/ColumnArray.h), [Arrow's format](https://arrow.apache.org/docs/format/Columnar.html#variable-size-list-layout))
- **DuckDB** stores a place and a length for each one, so lists can be left out or put in another order without moving values. Arrow has that as a second format, the list view. ([`list_entry_t`](https://github.com/duckdb/duckdb/blob/v2.0.1/src/include/duckdb/common/types.hpp))

**But when a list becomes a key of a group or a stored row, two of them copy it into one gapless range,** which looks nearly like ours:

- **ClickHouse** writes the count and then the values. (`serializeValueIntoArena` in [`ColumnArray.cpp`](https://github.com/ClickHouse/ClickHouse/blob/master/src/Columns/ColumnArray.cpp))
- **DuckDB** puts the whole list into the heap of its rows. ([`tuple_data_scatter_gather.cpp`](https://github.com/duckdb/duckdb/blob/v2.0.1/src/common/types/row/tuple_data_scatter_gather.cpp))
- **DataFusion 56** keeps the lists of groups in long columns as well (`ListGroupValueBuilder`). For other cases, Arrow has a format for rows that puts each list together. ([`arrow-row`](https://docs.rs/arrow-row))

So ClickHouse and DuckDB have two formats and convert between them, and we'd only have the second one.

| | Ours | One long column |
|---|---|---|
| Grouping, joining and sorting by lists, or keeping them in tables | Simple, the same code as for strings | Has to be built for lists |
| Going over all values of all lists, as for `unnest` | One jump for each list | Fastest |
| Reading from Parquet | Each list is copied together | Values can stay in the page |

**So the weak spot is reading lists only to go over them once.** There, a list never has to be put together: `unnest`, `x = ANY(a)`, the length, and later distances between vectors can run right on the values of the Parquet page, if nothing else needs the list. That's like functions of strings that run [while their column is read](20261223-operators-architecture.md#strings). Whether it's worth it is measured in step 3.

**Loose idea: long columns as a second format,** as in ClickHouse, DuckDB and Arrow. (Kuba wants to keep it as an option) Lists would stay in long columns while they're read, filtered and calculated with, and only become gapless blocks for groups, joins and stored rows. It would help if queries often go over all values of many short lists, and working right on the Parquet page isn't enough, such as after a join, or for lists that `array_agg` has just made. The price is a second version of each function for lists, and converting between the two.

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
- **`x = ANY(a)`** runs right on the values, with SIMD for numbers.

## Reading them

- **Parquet** marks for each value whether it starts a new list. A kernel turns these marks into the lengths of lists, and copies the values. All encodings work as before, because the values themselves are ordinary columns.
- **JSON files:** a field that's an array in all rows of the sample stays `JSON`, as today. It becomes a list with a cast, such as `(n->'tags')::TEXT[]`.
- **CSV files** have no lists.

## Steps

1. **The type,** with `ARRAY[...]`, looking into lists, comparing and printing
2. **`array_agg` and `unnest`**
3. **Lists in Parquet files,** also without putting them together where that's faster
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

## Choices

Kuba decided on 2026-12-25:

1. **`array_agg(DISTINCT x)` without an order** returns the values in the order in which they first come, as `string_agg` does.
2. **Lists are printed like in DuckDB,** as `[b, NULL, a]`.
3. **Lists in Parquet files** are a part of this.
4. **`STRUCT` and `MAP` can wait.** Parquet files that have them can still be read, but not these columns.
5. **Lists are gapless blocks** at first, and long columns are an [option for later](#how-a-list-is-stored).
