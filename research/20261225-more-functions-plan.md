# More functions: detailed plan

Kuba asked for these on 2026-12-25: joining strings with `||`, `upper` and `lower`, `round` and `abs`, and `median` and `stddev`. The other functions are in the [plan from the day before](20261224-functions-plan.md).

**Status:** being built since 2026-12-25. `abs`, `round`, `floor` and `ceil` are done, and so are `upper`, `lower`, `||`, `concat`, casts to and from text, `stddev`, the variance and `median`. Kuba is away and hasn't seen the details, which are from Claude.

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

**What was built for text,** on 2026-12-25:

- **Joined text is a calculated column.** A kernel puts it together for the rows that are left after the filters, and after that, it's a column like any other. So it can be a key, be sorted, or go into other functions.
- **Every part of it is up to 16 bytes at a time,** which are always stored as a whole, and only count as far as they're needed. So there are no branches that depend on how long something is. Numbers, dates and timestamps are written in the same way.
- **Functions of text over groups,** such as `upper(k)` after `GROUP BY k`, now run over the groups as if they were a table. So all functions of text work there, also [regular expressions](20261224-functions-plan.md#regular-expressions), which didn't before.
- **`upper` and `lower`** give the same as DuckDB for all characters up to U+1FFFF, apart from about 90 pairs that are newer than its version of Unicode.
- **`.5` becomes `0.5` as text.** In DuckDB, it's `.5`. (Claude)
- **An exception to the [rules for errors](20261223-sorting-results.md#rules-for-errors):** with `ORDER BY` and `LIMIT`, a calculation inside of joined text that fails is an error, even if its row isn't among the first ones.

**Casts from text,** built on 2026-12-25 for numbers, true and false, dates and timestamps, also as `TRY_CAST`. They use the kernels that already read numbers and dates in JSON and CSV files. Where engines differ:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| `'2.5'::INTEGER` | 3 | Error | 3 |
| `'1_000'`, `'0x1F'` as whole numbers | Works | Not tested | Error |
| A timestamp with a time zone | Ignores it | Converts it to UTC | Converts it to UTC |
| Spaces around true, false and timestamps | Error | Not tested | Fine |

- **Halves go away from 0,** as in DuckDB. In JSON and CSV files, our reader rounds them to even numbers.
- **A constant that can't be converted** is an error right away, even if no row needs it.
- **`TRY_CAST`** doesn't work yet between numbers where it can fail, such as from `BIGINT` to `INTEGER`.
- **Speed, a first look:** 1.3 to 15 times less CPU time than DuckDB for whole queries over 5M rows. The weakest are floats with 16 or more digits. Two got faster later on the same day: text such as `12.50` to whole numbers takes 39 ms, against 103 in DuckDB, and `TRY_CAST` to numbers 27, against 88 in DuckDB and 39 in DataFusion.

**`stddev` and the variance** need the number of values, their average, and how far they are from it. Adding up squares is simple but inexact: with 1000000001, 1000000002 and 1000000003, the result has to be exactly 1.

**Built** on 2026-12-25, as `stddev`, `stddev_samp`, `stddev_pop`, `variance`, `var_samp` and `var_pop`, also with `DISTINCT` and in groups. There are two ways, and the type and the statistics decide:

- **Whole numbers and decimals use exact sums** of the values and their squares, if the smallest and largest value are at most 2^32 apart. If they're large, the middle between these two is subtracted first. In the tests, results are within 1e-14 of the exact ones.
- **Floats, and whole numbers that are further apart,** are measured from a number that's close to them. In a group, that's its first value. Without groups, it's the average of the first batch of a thread, which then runs a second time. The sums of the distances and their squares can be added up in any order, with SIMD, and parts from several threads can be merged.
- **The usual way is to update the average with every value,** and DuckDB probably does that. In a small program with a million values, ours was as fast or faster, and more exact if values are close together but far from 0:

  | | Error of the usual way | Ours |
  |---|---|---|
  | Normal values around a billion | 5e-8 | 3e-13 |
  | Growing values | 9e-5 | 4e-14 |

- **It's worse if the first value is a huge outlier:** up to 2e-5, with 1e15 among values around 0.
- **Squares that are too large for a float** give `NaN` or infinity, and not an error. (Claude)
- **Speed:** with 1M groups, it takes 192 ms of CPU time, against 702 in DuckDB and 784 in DataFusion. An earlier measurement said 899, but was too short.

**`median` needs all values of a group.** There are two ways:

- **Sort by key and value,** and take the one in the middle of each key. Our [sorting](20261223-sorting-results.md) is fast, runs on all threads, and doesn't mind if one key has most of the rows.
- **Group by key and value first,** and count, as for [distinct counts](20261224-distinct-plan.md#the-idea). If values repeat, there's much less to sort after that.

**Built** on 2026-12-25, with sorting. With 8M rows on 4 threads, that takes 60 to 70 ms of CPU time for whole numbers, whatever the keys are, and up to 245 for floats. Grouping first takes about 95 ms before anything is sorted. It only wins if there are few different pairs, such as 17 ms with 1,000 of them.

- **Parts of the rows that can't have a middle are never sorted.**
- **Next to other aggregates,** the medians are joined with them by their keys, as several distinct counts are.
- **The median of something about groups,** such as `median(c)` over `SELECT count(*) AS c ... GROUP BY k`, runs as two queries, and the first result is stored.
- **A first look at the speed,** on 8M rows: 1.9 to 14 times less CPU time than DuckDB for `median`, and 2.5 to 20 times less for `stddev`.
- **Up to 8,192 groups aren't sorted either:** each group gets two numbers from a sample of its own, as for a whole table. With 100 groups, that takes 45 ms of CPU time instead of 121, against 128 in DataFusion and 367 in DuckDB.
- **The median of a whole table** doesn't sort all rows. Two numbers from a sample of 16,384 rows are almost certainly on both sides of the middle. One pass counts the rows below them and copies the few in between, and only these are sorted. For 10M floats, that takes 24 ms of CPU time, against 67 in DataFusion and 289 in DuckDB. It isn't used with `DISTINCT`, or for values that don't fit in 64 bits, such as text.

## Testing

- **Random queries against DuckDB,** with all types, nulls, and strings in all scripts.
- **All Unicode characters** for `upper` and `lower`, one by one.
- **Difficult floats:** halves, very large and small ones, and values that are close together but far from 0.
- **Medians** with one huge group, many tiny ones, and values that repeat.

## Goals

- Faster than DuckDB and DataFusion for each of them, on data that isn't from a benchmark.
- Queries without them don't get slower.
