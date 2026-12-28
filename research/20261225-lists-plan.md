# Lists and `array_agg`: detailed plan

Kuba asked for this plan on 2026-12-25.

**Status:** Kuba agreed to it on 2026-12-25, with his [choices](#choices). All four steps are [built](#as-built) since 2026-12-27. The design is from Claude.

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
| `array_agg(DISTINCT x)` | Sorted, nulls last | Any order (corrected on 2026-12-26) |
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

## As built

**Steps 1, 2 and 4 are on `main`** since 2026-12-27.

- **A list looks like this:** how many values there are, an entry for each one, a bit for each one if there are nulls, and then the bytes of texts. An entry is the number itself, or where a text ends.
- **`array_agg` is `string_agg` with items in place of texts.** Each value is appended to its group in binary, with a byte that says whether it's null. A last pass turns that into a list.
- **With many groups,** a thread's groups leave its table after each morsel, so all rows of a partition can be merged in their order. And a single short text is kept right in the state of its group. That made `array_agg` with a million groups 6 times faster.
- **With few groups but much text,** they're also split between threads, by how much text they have. Before, that only depended on the number of groups. On the remote machine with 4 cores, 100 groups with 264 MB of text take 42 instead of 73 ms for `array_agg`, and 34 instead of 40 for `string_agg`. DuckDB takes 51 for the first one. If a single group has 98% of the text, nothing changes. (Measured on 2026-12-27, with `string_agg` and `array_agg` in turns with the version before)
- **`unnest` is a table over the rows below it,** which isn't stored. The other columns are only copied if something needs them.
- **Casts of lists** turn all values of a batch into one column, which goes through the usual code for casts.
- **Rows are never grouped before a join** if a query has `array_agg` or `string_agg`.

Best runs in ms, on a Graviton5 with 4 cores, measured by the agent that built it, shortly before the merge:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| Few large groups | 130 | 147 | 53 |
| Many groups | 714 | 282 | 106 |
| With nulls | 179 | 203 | 102 |
| Texts | 128 | 64 | 50 |
| Long texts | 51 | 80 | **71** |
| Sorted | 282 | 4,297 | 117 |
| Sorted, few large groups | 1,116 | 1,238 | 244 |
| Distinct texts | 34 | 33 | 24 |
| Distinct numbers | 230 | 357 | **294** |
| A single list | 80 | 72 | 49 |
| `unnest`, small lists | 98 | 75 | 52 |
| `unnest`, large lists | 141 | 166 | 73 |
| `unnest`, texts | 140 | 83 | 63 |

**Why DuckDB is faster in two queries,** measured by the agent that built it, on 4 cores:

- **Long texts** (100 groups, 5 million texts of 53 bytes): one thread does the last step, which turns the collected values into lists. That takes 35 of 76 ms. How many parts the groups are merged in only depends on their number, and not on how long their texts are. That's being changed.
- **Distinct numbers** (100 groups, 18 million different pairs): finding the distinct pairs takes 67 of 300 ms. The rest is for the order in which the values first came. About a third of all time goes to a single instruction that reads a sorted row, because rows are sorted as pairs of a key and an address, and each value is somewhere else in memory. DuckDB has less to do here, because it returns them in any order.
  - **Loose idea** (from the agent): sort numbers right next to their keys, without addresses. That could save up to a third, and also help `array_agg(x ORDER BY y)`, but takes about 250 lines.

### Lists in Parquet files

**A file only has the values,** one after the other, and two numbers for each: whether a new list starts there, and whether the value, the list or the whole row is null or empty. The values are read like any other column, up to 2,048 at once, and a kernel makes lists of them. For lists in lists, that happens once for each level.

- **Nothing is put together that nobody needs.** `unnest` takes the values as they are. `cardinality(a)` only looks at the levels, `a[1]` only gets the first value, and `= ANY(a)` only whether there's a match.
- **Statistics aren't used** for columns with lists, because they're about the single values. Whether a list can be null comes from the levels.
- **What can be read:** lists of everything that can be read as a column, also in other lists, and in the older ways to declare them. Structs and maps can't, also not within lists. A batch of 2,048 rows can have at most 4 GB of lists.
- **Several files:** a list that's missing in one of them, or has another type there, can't be used, as for other columns.
- **Tested with** about 4,800 random tables, 6,300 random broken files, 4 files from DuckDB and 7 from PyArrow. There's no file from Java's library, only our own ones in its older formats.
- **Not measured again:** the numbers for lists in Parquet files are from before the last improvements.

**Speed:** 1.3 to 5.6 times as fast as the better one of DuckDB and DataFusion on all 27 queries of its benchmark, over a million rows. The smallest lead is `= ANY(a)` over large lists. (`cargo bench -p cli -- "lists in files, "`, from the evening of 2026-12-27, before the last improvements)

**Queries without lists** take 0.3 to 0.6% longer, over 53 queries, where the same version differs by up to 0.3%. The shortest ones take about 0.03 ms longer, in reading the footer. Two functions there have the same instructions as before and still take 20% longer, so it may only be about where the code is in memory. (The agent's guess, not checked)

**Loose idea** (Claude): skip row groups for `5 = ANY(a)`, because the smallest and largest value of a column do help there.

**What Kuba decided on 2026-12-27:** `a[-1]` is the last value, and `array_length(a, 1)` is the same as `array_length(a)`, so 0 for an empty list.

**What the agent chose,** and nobody has confirmed:

- `cardinality` counts the outer values of lists in lists. PostgreSQL counts all inner ones.
- `x = ANY(a)` is null if `a` is null. Within a list, null is a value: `[NULL] = [NULL]` is true, and null is sorted last.
- `||` and `array_append` treat a null list as an empty one, as PostgreSQL does. If both sides are null, so is the result.
- Several `unnest` in `SELECT` go side by side, and shorter ones are filled up with null.
- `array_to_string` of an empty list is an empty text, and an error for lists in lists. `string_to_array('', ',')` is an empty list. Separators have to be constants.
- In arrays from JSON, texts lose their quotes. Something that isn't an array is an error, and `TRY_CAST` works for each value on its own.
- `-0.0` in a list becomes `0.0`, so that equal lists have the same bytes.
- `ARRAY[...]` takes up to 1,000 values that aren't constants, and a list has at most 4 GB.
- `array_agg(DISTINCT x)` can return its values in another order each time, because several threads collect them.
- A few groups with much text are split between threads from 8 MB on, into at most 8 parts for each thread and 4 for each group. The 8 and the 4 are estimates, and others weren't compared.
- Lists in lists in Parquet files can have at most 60 levels.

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

1. **`array_agg(DISTINCT x)` without an order** returned the values in the order in which they first come at first, as `string_agg` does. On 2026-12-27, Kuba changed that to any order, as in DuckDB, because most of the time went to sorting them. That's built since 2026-12-28, as one more distinct aggregate, so it shares its work with `count(DISTINCT x)`. How fast it is gets measured with the next benchmark.
2. **Lists are printed like in DuckDB,** as `[b, NULL, a]`.
3. **Lists in Parquet files** are a part of this.
4. **`STRUCT` and `MAP` can wait.** Parquet files that have them can still be read, but not these columns.
5. **Lists are gapless blocks** at first, and long columns are an [option for later](#how-a-list-is-stored).
