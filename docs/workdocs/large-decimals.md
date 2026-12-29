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

- **It's decided right before a query runs, so nothing looks at it while it does** (`optimizer/large_decimals.rs`). By then, everything that the query reads is there, so the largest values and the number of rows are known. The front end and the rules only know small decimals, so it can't depend on which rules ran, or when.
- **A join can return more rows than each of its tables has,** and then a sum can still be too large. That's rare. The query stops with an error and runs once more, with 128 bits. So there's no need to prove how many rows a join has at most, and no query pays for what's only possible in theory.
- **A total of totals isn't larger than the total of all rows.** With `sum(sum(x)) OVER (...)`, as in TPC-DS, simply multiplying by the number of rows a second time would make nearly all of them large.
- **If the exact numbers of an earlier part are known,** they decide, as for everything else.

## How they're stored

There are two kinds of decimals, and the kind is a part of the type, as for [intervals](../research/20261228-dates-and-times.md#intervals):

| Kind | Stored as | When |
|---|---|---|
| **Small** | 32 or 64 bits, as today | Up to 18 digits, or if the bounds say that it fits |
| **Large** | 16 bytes, like a text | Everything else |

**While calculating,** a large one is a pair of 64-bit registers, the low half and the high one with the sign.

**Between pipelines,** it's written like a text, as the new intervals are: the bytes in the order of the numbers, so with the most significant one first and the sign flipped. Then everything that knows texts works as it is: groups, joins, sorting, `max`, windows, lists, recursion and results.

- **12 bytes** fit into a text without any other memory. That's up to about 3.9 × 10^28, and enough for nearly everything.
- **Larger ones have 17 bytes** in other memory, because 38 digits need 127 bits, and the first byte is taken. For the right order, the first byte says whether it's one of those: the smallest and the largest value of that byte are only for them. Each number has only one way to write it, so equal numbers have equal bytes.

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

## What works after step 2

- **Everything that works with small decimals,** with few exceptions: all calculations, rounding, casts, comparisons, aggregates, groups, joins, sorting, windows, `UNION`, `INTERSECT` and `EXCEPT`, and values of subqueries. The front end and the rules only know small decimals. Right before a query runs, one pass (`optimizer/large_decimals.rs`) replaces each operation by one that does the same with 128 bits. So `round`, `floor` and the casts needed nothing of their own.
- **Sums of large values** become four sums, each of 32 bits of the values. These fit in 64 bits, so groups and windows calculate them as before, and a function puts them together at the end.
- **Functions above a window** need its rows as a table. So such a query is split in two.
- **Still an error if 64 bits aren't enough:** lists of decimals, also with `array_agg`, `median` and other quantiles, `mode`, `sum(DISTINCT x)` and `avg(DISTINCT x)` of large values, `RANGE` frames with an offset over a large key, `hash`, and recursions.

## What we found out

- **TPC-H and TPC-DS at scale factor 1 and 5:** only Q11 and Q14 of TPC-H have large decimals, each in a single row. In Q14, `100.00 * sum(...)` could be too large in theory. With 100 times as many rows assumed, it's Q1 as well, and no other query. All of them return the same as DuckDB.
- **Q1 takes the same time** with prices that are 100 times as high.
- **Nothing may conclude from the type that a decimal fits in 64 bits,** because that's only decided later (`Type::can_be_large`). The front end did at first, so `sum(p) < 100000000000000000` was false for a sum that was smaller: such a constant doesn't fit, and was replaced by the last number that does. The bounds of `round(sum(p), 1)` had the same mistake. Now such constants stay as they are, and in the bounds of these types, the first and the last number with 64 bits also stand for everything beyond them. A random test compares sums around the limits with constants around the same ones.

## Steps

1. Q1, and everything in the first list. That's done.
2. The second list. Done as well.
3. The third list. It waits until after JSON.

## For step 3

- **Products and other values of a single row** already become large if a query fails because of them, and then it runs again (`Overflowed::Value`). So `sum(x * y)` works, but such a query always runs twice. With statistics that make it likely, the first run could be left out.
- **Types:** as in DuckDB, a product of two decimals with at most 18 digits has 18 digits, so it's an error if it needs more. That's a choice, and not a limit of the code (`decimal` in `front_end/types.rs`).
- **Constants with more than 18 digits:** `Expr::for_front_end` shows how the front end can have them. It's an `ExprKind::LargeConstant` with the type of a small decimal, and `enlarge_constants` replaces it. That only runs for values of subqueries so far.
- **Casts from text and floats** end in `Expr::parsed` and `Expr::convert`, whose kernels write 64 bits. A cast from text that's a function of its own is the shortest way.
- **Parquet:** the reader would write a text of 12 or 17 bytes for each value of a `FIXED_LEN_BYTE_ARRAY`, see `large::to_bytes`. The order of the bytes is the same as in the file, and only the sign is flipped. If the statistics of all row groups fit in 64 bits, it's better to read the column as a small one.
- **Generated code** comes in this step, too, as for [everything else](../clarifications.md#code-generation). (Kuba, 2026-12-29) So far, all functions in `large.rs` are plain Rust, one row at a time, because `RowFunction::generate` returns a kernel that leaves out all rows. A kernel for numbers with 12 bytes could do `+`, `-`, `*`, the pieces and putting them together, and leave the rest to Rust, as the kernel for `LIKE` does. A good case for measuring is a window over millions of groups. Nobody has tried that yet.
- **Many groups with small sums:** the limit for a sum is the largest value times all rows. So with enough rows, a sum has 128 bits even if each group only has a few of them. If the estimates say so, it could start with 64 bits and run again if one doesn't fit.
