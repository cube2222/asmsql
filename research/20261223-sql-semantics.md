# Where SQL engines disagree

How DuckDB and DataFusion behave where SQL leaves room, or where engines ignore the standard, and what we do. We tried everything here on 2026-12-23 with DuckDB 2.0.1 and DataFusion 56.0.0.

**The rule** is in the [decisions](../clarifications.md#benchmarks-and-correctness): check both. If they agree, that's a good reason to do the same. If they don't, we pick what's more reasonable, or something of our own. (Kuba)

## They differ

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| `ORDER BY x`, nulls | Last | Last | Last |
| `ORDER BY x DESC`, nulls | Last | First | Last |
| `INTEGER + INTEGER` that overflows | Error | Wraps around | Error |
| `sum` of integers that doesn't fit in 64 bits | Returns 128 bits | Wraps around | Error |
| `avg` of a decimal | 64-bit float | Decimal with four more digits after the point | 64-bit float |
| Type of `1.5` | Decimal | 64-bit float | Decimal |
| Type of an `INTEGER` column `+ 1` | `INTEGER` | 64 bits | `INTEGER` |
| `DECIMAL(15, 2)` times itself | Decimal with 18 digits | Decimal with 31 digits | 18 digits, as we have no larger ones |
| `DATE + INTERVAL '1' MONTH` | Timestamp | Date | Date |
| `CAST(15901 AS DATE)` | Not supported | `2013-07-15` | `2013-07-15` |
| Byte columns without a label | `BLOB`. `LIKE` fails | Binary. `LIKE` works | Text |
| `5 / 2` | 2.5 | 2 | Open, there's no division yet |
| `1 / 0` | Infinity | Error | Open |

Why we chose what we did, where it isn't obvious:

- **Nulls last, in both directions.** `ORDER BY x DESC LIMIT 10` should return the ten largest values, and not ten nulls. `NULLS FIRST` is there for everything else. (Claude)
- **Errors instead of wrong numbers.** Kuba agreed to this for sums and arithmetic.
- **`avg` as a float.** Kuba agreed to this. Its sum stays exact until the end.
- **A date plus months stays a date,** because nothing in the result needs a time of day. (Claude)
- **Casting numbers to dates** and **unlabelled text** are there because real files need them, and Kuba agreed to both.

## They agree

So we do the same:

- `sum`, `min`, `max` and `avg` of no rows are null, and `count` is 0.
- `-7 % 3` is -1, and `1 % 0` is an error.
- A date plus an integer adds days. The difference of two dates is a number of days.
- `DATE '2020-01-31' + INTERVAL '1' MONTH` is the last day of February.
- Comparing a date with a string converts the string.
- Adding two `DECIMAL(15, 2)` returns `DECIMAL(16, 2)`.
- Converting 1.25 to one digit after the point rounds away from zero, to 1.3, and -1.25 to -1.3.
- `GROUP BY` can use an alias from the `SELECT`, and `ORDER BY` a position.
- `NaN` comes after all other floats when sorting.

The script for this wasn't kept.
