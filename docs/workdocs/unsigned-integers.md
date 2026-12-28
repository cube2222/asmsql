# Unsigned and small integers, and bits

A part of step 11 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-28, and not built yet.

**Goal:** all integers in Parquet files can be read, whatever their size. `hash(x)` returns 64 bits, as in DuckDB. Casts to all integer types work, and so do operators for bits.

**What doesn't work today:**

- **Parquet columns with unsigned integers of 32 or 64 bits** are an error as soon as a query uses them. Smaller ones are read as `INTEGER`, and that's right.
- **Casts to `SMALLINT`, `TINYINT` and all unsigned types,** and constants from 2^63 on.
- **`~`, `&`, `|`, `<<`, `>>` and `xor`,** although the aggregates `bit_and` and `bit_or` work.

## What others do

| | PostgreSQL | DuckDB | DataFusion |
|---|---|---|---|
| Unsigned types | None | 8 to 128 bits | 8 to 64 bits |
| `UBIGINT` with `BIGINT` | - | `HUGEINT` | `Decimal(21, 0)` |
| 1 - 2, both `UBIGINT` | - | Error | 18446744073709551615 |
| `UBIGINT` 1, minus the constant 2 | - | Error | -1 |
| Casting -1 | - | Error | Error |
| Sum of `UBIGINT` | - | `HUGEINT` | `UInt64` |
| `UBIGINT > -1` for the largest one | - | True | True |
| The constant 2^63 | `numeric` | `HUGEINT` | `UInt64` |

These come from trying them in DuckDB 2.0.1, DataFusion 56 and PostgreSQL 18.

## Types

- **Only `UBIGINT` is a new type.** All other integers fit into the two that we have: `TINYINT`, `SMALLINT`, `UTINYINT` and `USMALLINT` become `INTEGER`, and `UINTEGER` becomes `BIGINT`. A cast to them checks their range, so `70000::SMALLINT` is an error.
- **So a calculation with small ones fails less often:** `1::UINTEGER - 2::UINTEGER` is -1. DuckDB says that it's out of range, and DataFusion returns 4294967295. That goes to the choices for Kuba.
- **`DESCRIBE` and `typeof`** return the larger type. Once `COPY TO` writes files, such a column gets larger in there. If that matters, the type from the file can be kept as a note next to the column.

## How `UBIGINT` is stored

**As 64 bits with the highest one flipped,** which is the number minus 2^63. Then the order is the one of signed integers. So everything that compares works as it is: filters, `min`, `max`, sorting, groups, joins, windows, bounds, and skipping row groups.

The other way would be to store the bits as they are, and compare them as unsigned. But then every kernel that compares would need a second version.

**What it costs:** one `eor` for each value that's read. That's where we go further than an ordinary conversion:

- **In a dictionary,** only the different values are flipped.
- **A filter against a constant** doesn't need it at all: for `=`, `<>` and `IN`, the constant is flipped instead, and for `<`, the comparison is an unsigned one.
- **Two flips cancel each other out** while planning. So in `hash(id) % 100`, there's none.

**What needs to know about it:** reading, casts, calculations, texts, `hash`, and constants. Everything else must not.

## Calculations

- **`+`, `-`, `*`, `//` and `%`** of two `UBIGINT`s, or one and a constant, return `UBIGINT`. It's an error if the result is below 0 or too large, as in DuckDB.
- **With a `BIGINT` column,** the result is a `UBIGINT` as well, calculated exactly, and an error if it doesn't fit. The others have 128 bits for that. We'll have them once decimals with more than 18 digits work, and then this can change.
- **`CASE`, `coalesce` and `UNION`** with both types work the same way, so a negative number is an error there. That's a limit, and the message should say so.
- **Comparing with `BIGINT` is always exact,** also in joins and `IN`: a negative number is smaller than all unsigned ones.
- **`sum`** is a `UBIGINT` and an error if the total doesn't fit, like our sums of `BIGINT`. `avg` is a float.
- **`/`** and all functions of floats convert it first.
- **Constants** from 2^63 to 2^64 - 1 are `UBIGINT`.
- **`hash(x)`** returns all 64 bits as a `UBIGINT`. Its values still aren't those of DuckDB.

## Bits

- **`&`, `|`, `<<`, `>>`, `~` and `xor(a, b)`** for all integers, and `#` for `xor`, as in PostgreSQL. `^` stays the power, as in PostgreSQL and DuckDB. Also `bit_count`, `to_hex` and `to_binary`, and the aggregates for `UBIGINT`.
- **Where engines differ,** such as shifts by more than there are bits, or of negative numbers, check all three first. If they agree, we do the same.
- **Bounds:** `x & 1023` is between 0 and 1023, so later calculations need no check for overflows, and groups by it can use an array.
- **Priorities of the operators** as in PostgreSQL, unless DuckDB and DataFusion agree on something else.

## Files

- **Parquet:** both ways to declare unsigned types, the older and the newer one. Of the statistics, only the newer fields count, because older writers compared unsigned numbers as signed ones. Dictionaries, all encodings, lists of them, and Bloom filters, whose hashes are about the bits in the file.
- **CSV and JSON:** see what DuckDB makes of numbers from 2^63 on, and do that if it's reasonable. Today's result for all other numbers must not change.

## Steps

1. Casts to small types, `UINTEGER` from Parquet, and the operators for bits.
2. `UBIGINT` everywhere, and `hash`.

**Tests:** Parquet files with all integer types, written by DuckDB and by pyarrow, with values around 0, 2^31, 2^32, 2^63 and 2^64, and nulls. The same queries on them as for `BIGINT`: filters, joins, groups, sorts, windows, lists and recursion, compared with DuckDB. The random tests for expressions and files get the new types. A broken file with statistics that don't fit must not read foreign memory.

**Measure:** a sum and a filter over `UBIGINT` against the same over `BIGINT`. They should take the same time.
