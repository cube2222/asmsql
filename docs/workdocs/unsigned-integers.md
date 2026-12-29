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

**Only reading and printing need to know about it.** Everything else is a normal calculation with the stored number, which the front end writes down. For example, `u >> 3` is `x // 8 + 2^60`, given that `x` is `u - 2^63`. So there are no new kernels, and the planner sees through all of it.

## Calculations

**`UBIGINT` is for storing, comparing and bits. To calculate, it first becomes a `DECIMAL(20, 0)`.** (Changed on 2026-12-29. The first design had `UBIGINT` as the result, with an error below 0.)

- **It's exact, also with negative numbers.** That's what DuckDB and DataFusion do for `UBIGINT` with `BIGINT`, where they return `HUGEINT` and `Decimal(21, 0)`. It's also the same as for `UINTEGER`, where 1 - 2 is -1.
- **It's as fast as `BIGINT` if the statistics say that the numbers are below 2^63,** because such [decimals](large-decimals.md) only have 128 bits if they need them.
- **`%` and `//` with a positive constant** work without that, because `hash(x) % 100` is common. The result is a `BIGINT`.
- **`CASE`, `coalesce` and `UNION`** of `UBIGINT` and `BIGINT` are a `DECIMAL(20, 0)`, unless one side is a constant that fits.
- **`sum`** is a `DECIMAL(38, 0)`, and never too large. It's the sum of the stored numbers plus 2^63 for each of them. `avg` is a float.
- **`/`** and all functions of floats convert it to the closest float.
- **Constants** from 2^63 to 2^64 - 1 are `UBIGINT`.
- **`hash(x)`** returns all 64 bits as a `UBIGINT`. Its values still aren't those of DuckDB.

## Bits

- **`&`, `|`, `<<`, `>>`, `~` and `xor(a, b)`** for all integers, and `#` for `xor`, as in PostgreSQL. `^` stays the power, as in PostgreSQL and DuckDB. Also `bit_count`, `to_hex` and `to_binary`, and the aggregates for `UBIGINT`.
- **Most need nothing new:** `~x` is `-1 - x`, and with constants, `x << 3` is `x * 8`, and `x >> 3` is `x // 8`, rounded down. Statistics and comparisons know what to do with these.
- **Bounds:** `x & 1023` is between 0 and 1023, so later calculations need no check for overflows, and groups by it can use an array.
- **All of them have the same priority,** after `+` and before `||`, as in PostgreSQL and DuckDB. So `1 | 2 & 4` is 0. In DataFusion, it's 1, because `&` comes first. `~1 + 1` is -3, as in both.

**Where they differ,** tried on 2026-12-29:

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `1 << 31` | -2147483648 | Error | 2147483648 | 2147483648 |
| `1::BIGINT << 63` | The smallest number | Error | The smallest number | Error |
| `1::BIGINT << 64` | 1 | Error | 1 | Error |
| `-1 << 1` | -2 | Error | -2 | -2 |
| `-8::BIGINT >> 64` | -8 | 0 | -8 | -1 |
| `8 >> -1` | 0 | 0 | 0 | 0 |
| `~5::UINTEGER` | - | 4294967290 | - | -6 |
| `5.0 & 3` | Error | Error | 1 | Error |
| `to_hex(-1)` | `ffffffff` | 16 times `F` | 16 times `f` | |

The rule is that `<<` returns a `BIGINT`, and an error if some bits get lost, as for any other calculation. `>>` is a division, rounded down, however far it goes.

## Files

- **Parquet:** both ways to declare unsigned types, the older and the newer one. Of the statistics, only the newer fields count, because older writers compared unsigned numbers as signed ones. Dictionaries, all encodings, lists of them, and Bloom filters, whose hashes are about the bits in the file.
- **CSV and JSON:** see what DuckDB makes of numbers from 2^63 on, and do that if it's reasonable. Today's result for all other numbers must not change.

## Steps

1. Casts to small types and the operators for bits.
2. `UINTEGER` and `UBIGINT` from Parquet, calculations with it, and `hash`.

**Tests:** Parquet files with all integer types, written by DuckDB and by pyarrow, with values around 0, 2^31, 2^32, 2^63 and 2^64, and nulls. The same queries on them as for `BIGINT`: filters, joins, groups, sorts, windows, lists and recursion, compared with DuckDB. The random tests for expressions and files get the new types. A broken file with statistics that don't fit must not read foreign memory.

**Measure:** a sum and a filter over `UBIGINT` against the same over `BIGINT`. They should take the same time.
