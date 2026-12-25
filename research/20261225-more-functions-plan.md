# More functions: detailed plan

Kuba asked for these on 2026-12-25: joining strings with `||`, `upper` and `lower`, `round` and `abs`, and `median` and `stddev`. The other functions are in the [plan from the day before](20261224-functions-plan.md).

**Status:** being built since 2026-12-25. `abs`, `round`, `floor` and `ceil` are done. Kuba is away and hasn't seen the details, which are from Claude.

## What they do

Tried with DuckDB 2.0.1 and DataFusion 56.0.0 on 2026-12-25:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| `'a' \|\| NULL` | Null | Null | Null |
| `concat('a', NULL, 'b')` | `ab` | `ab` | `ab` |
| `'a' \|\| 1`, and with dates, true and floats | `a1` | `a1` | `a1` |
| `'a' \|\| 1.50` | `a1.50` | `a1.5` | `a1.50`, as it's a decimal |
| `upper('straße ﬁ')` | `STRAẞE ﬁ` | `STRASSE FI` | As in DuckDB |
| `lower('İ')` | `i` | `i̇`, two characters | As in DuckDB |
| `lower('ΣΑΣ')` | `σασ` | `σας` | As in DuckDB |
| `round(2.5e0)`, `round(-2.5e0)` | 3 and -3 | 3 and -3 | 3 and -3 |
| `round(2.675e0, 2)`, where the float is slightly less | 2.67 | 2.68 | 2.67 |
| Type of `round(2.345, 2)` | `DECIMAL(4, 2)` | Float | `DECIMAL(4, 2)` |
| `round(1234.5, -2)`, `round(15, -1)` | 1200 and 20 | 1200 and 20 | 1200 and 20 |
| `abs` of the smallest integer | Error | Error | Error |
| `median` of 1, 2, 4, 9 | 3.0 | 3.0 | 3.0 |
| `median` of the decimals 1.5, 2.5, 4.0, 9.0 | **3.2**, a decimal | 3.25 | 3.25, a float, as for `avg` |
| `median` of dates | Timestamp in the middle | Error | As in DuckDB |
| `median` of text | The one in the middle, or the smaller of two | Error | As in DuckDB |
| `median` with `NaN` | It's the largest value | The same | The same |
| `stddev`, `stddev_pop` of one value | Null and 0 | Null and 0 | Null and 0 |
| `stddev` with infinity | `NaN` | `NaN` | `NaN` |

- **`upper` and `lower` go character by character,** so a string never gets more characters. That fits [`ILIKE`](20261223-sql-semantics.md#floats-and-text), which also goes by the lowercase of each character.
- **`round` for floats** goes away from zero in the middle, unlike casts. Whether a number is in the middle is decided by the exact product with the power of 10, as in DuckDB. Simply multiplying, rounding and dividing gives other results sometimes, because the product is rounded as well. The number of digits has to be a constant.
- **`floor` and `ceil` of whole numbers** stay whole numbers. In both others, they become floats, so in DuckDB, `floor(9007199254740993)` ends in 2. Decimals stay decimals in all three. (Claude)
- **`abs(x) < 5`** and similar comparisons become a range of `x`. So they never fail, and can skip row groups.
- **`median` of decimals is a float,** for the same reasons as [`avg`](20261223-sql-semantics.md#they-differ). DuckDB loses a digit there.

**What's nearly free next to these** comes with them: `concat`, `floor` and `ceil`, `stddev_pop`, `var_samp` (also called `variance`) and `var_pop`, and `DISTINCT` in all of the aggregates.

**Casts to and from text** are needed as well: `||` converts numbers, and the [JSON type](../current_status.md#10-json-type) needs the other direction. Text that isn't a number is an error, with the value in the message.

## How they work

**`round`, `abs`, `floor` and `ceil`** are steps in a loop, like other calculations, and need their bounds. `abs` only needs a check for overflow if the smallest integer is possible.

**`upper`, `lower`, `||` and casts to text** make new strings. They go into a buffer for the batch, as for [`regexp_replace`](20261224-functions-plan.md#the-parts), whose size has to be known before:

- **`upper` and `lower`:** 16 bytes of ASCII at once. Everything else goes through a table, and can take up to 1.5 times as many bytes.
- **`||`:** the sum of the lengths. Several of them in a row, such as `a || '-' || b`, are one function, and don't make strings in between. Its parts can be from several columns, which is new for functions of text.
- **Casts to text:** a fixed maximum for each type. Floats get the shortest text that gives the same number again, which takes the most work.

**`stddev` and the variance** need the number of values, their average, and how far they are from it. Adding up squares is simple but inexact: with 1000000001, 1000000002 and 1000000003, the result has to be exactly 1. There are two ways, and which one is better has to be measured:

- **Subtract a constant first** that's close to all values, such as the middle between the smallest and largest one from the statistics. Then the two sums can be added up in any order, with SIMD.
- **Keep the average and update it with every value,** as DuckDB probably does. That's exact without statistics, but slower, and needs its own way to merge groups.

Whole numbers and decimals can use exact sums if these fit.

**`median` needs all values of a group.** Two ways, and again both have to be measured:

- **Sort by key and value,** and take the one in the middle of each key. Our [sorting](20261223-sorting-results.md) is fast, runs on all threads, and doesn't mind if one key has most of the rows.
- **Group by key and value first,** and count, as for [distinct counts](20261224-distinct-plan.md#the-idea). If values repeat, there's much less to sort after that.

Without a key, the same works with a single group. `median` and other aggregates in one query are joined by their keys, in the way that several distinct counts do it.

## Testing

- **Random queries against DuckDB,** with all types, nulls, and strings in all scripts.
- **All Unicode characters** for `upper` and `lower`, one by one.
- **Difficult floats:** halves, very large and small ones, and values that are close together but far from 0.
- **Medians** with one huge group, many tiny ones, and values that repeat.

## Goals

- Faster than DuckDB and DataFusion for each of them, on data that isn't from a benchmark.
- Queries without them don't get slower.
