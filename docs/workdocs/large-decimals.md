# Decimals with up to 38 digits

Designed on 2026-12-28. It comes before everything else, because TPC-H Q1 fails at scale factor 100. (Kuba)

**Goal:** a sum of decimals has room for 38 digits, as in the others, and so has everything that's calculated from it. The queries that fit into 64 bits today don't get slower.

**What fails today:** `sum(l_extendedprice * (1 - l_discount) * (1 + l_tax))` is about 1.1 × 10^19 without its point, and 64 bits end at 9.2 × 10^18. The type of the sum is already `DECIMAL(38, 6)`, but every decimal is stored as a single number with 64 bits. The kernels do have the exact total, as two halves (`State::Halves`). It only fails when they're put together (`Step::Whole`).

## What others do

| | PostgreSQL | DuckDB | DataFusion |
|---|---|---|---|
| Sum of `DECIMAL(18, 2)` | Any number of digits | `DECIMAL(38, 2)` | Up to 38 digits |
| Stored as | Groups of 4 digits, with any length | 128 bits | 128 bits |
| `DECIMAL(16, 2)` times itself | All digits | An error above 18 digits | Up to 38 digits |
| Casting text to `DECIMAL(38, 2)` | Works | Works | Works |
| A sum with more than 38 digits | Works | Error | Wraps around |

DuckDB and DataFusion then calculate with 128 bits everywhere behind a sum, also if the numbers are small.

## Where we go further

**We only use 128 bits where the numbers can need them.** The planner knows how large the values of an expression can be, from the statistics of the files and the number of rows. For most sums, that rules out that they need more than 64 bits, and then nothing changes. In TPC-H at scale factor 100, only one sum of Q1 needs more.

- **It's decided while planning, so nothing looks at it while a query runs.** An error or a second run would be too late: Q1 would take twice as long.
- **A total of totals isn't larger than the total of all rows.** With `sum(sum(x)) OVER (...)`, as in TPC-DS, simply multiplying by the number of rows a second time would make nearly all of them large.
- **If the exact numbers of an earlier part are known,** they decide, as for everything else.

## How they're stored

There are two kinds of decimals, and the kind is a part of the type, as for [intervals](dates-and-times.md):

| Kind | Stored as | When |
|---|---|---|
| **Small** | 32 or 64 bits, as today | Up to 18 digits, or if the bounds say that it fits |
| **Large** | 16 bytes, like a text | Everything else |

**While calculating,** a large one is a pair of 64-bit registers, the low half and the high one with the sign.

**Between pipelines,** it's written like a text, as the new intervals are: the bytes in the order of the numbers, so with the most significant one first and the sign flipped. Then everything that knows texts works as it is: groups, joins, sorting, `max`, windows, lists, recursion and results.

- **12 bytes** fit into a text without any other memory. That's up to about 3.9 × 10^28, and enough for nearly everything.
- **Larger ones have 16 bytes** in other memory. For the right order, the first byte says whether it's one of those: the smallest and the largest value of that byte are only for them. Each number has only one way to write it, so equal numbers have equal bytes.

**The other way** would be a type of its own with 128 bits in every kernel for storing, sorting and comparing. That's more code, and only pays off for queries that spend their time on large decimals. If one turns up, it can still be added.

## What has to work

1. **What Q1 needs:** sums, printing them, `ORDER BY`, and `avg`, which is a float anyway.
2. **Everything around sums:** comparing with constants, with each other and with small decimals and integers, as in `HAVING`. `+`, `-`, `*`, unary minus, `abs`, and `/`, which returns a float. `CASE`, `coalesce`, `UNION`, casts to all other types, `round`, `floor`, `ceil` and `trunc`. `min`, `max`, `sum` and `avg` over them, also in windows, and in subqueries.
3. **Large ones from elsewhere:** casts from text and floats, constants with more than 18 digits, products such as `DECIMAL(16, 2)` times itself, and Parquet columns with more than 18 digits, which are stored as bytes. If a column's statistics fit into 64 bits, it's a small one. CSV and JSON stay as they are.

`//` and `%` need a division with 128 bits. They're rare for such numbers, so they come last.

**Errors:** more than 38 digits, as in DuckDB. For sums of integers, 64 bits stay the limit, as [Kuba decided](../clarifications.md#numbers).

## What must not get slower

- **All queries of TPC-H, TPC-DS and our own benchmark** at today's size: no plan may get a large decimal, unless it needs one. `EXPLAIN` should show the difference.
- **The inner loop of Q1** stays as it is, because it already adds up both halves.

## Tests

- **Against DuckDB, and against PostgreSQL** where DuckDB fails: random decimals of 1 to 38 digits, also negative ones and null, with all of the operations above. Values around 2^63, 2^95, and 10^38, on both sides.
- **The same queries with both kinds,** with an option that makes every decimal with more than 18 digits a large one, so that small tables get there.
- **Q1 with prices that are 100 times as high,** which needs no larger data.
- **Parquet files** with 19 to 38 digits, from DuckDB and PyArrow, also with broken lengths.

## Steps

1. Q1, and everything in the first list. That gets merged right away.
2. The second list.
3. The third list.
