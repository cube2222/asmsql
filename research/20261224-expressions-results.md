# Expressions: results

How calculations, conditions, `min`, `max` and `avg` work in the engine, how fast they are, and what we learned while building them. They are part of the [third slice](../current_status.md#the-third-slice). Unless noted otherwise, everything here was measured on 2026-12-23 and 24 on an AWS Graviton5 (`m9g.2xlarge`, 8 cores).

## How it works

### Overflow costs little, and often nothing

A result that doesn't fit is an error, but checking every single one would be expensive.

- **Every value has bounds:** the smallest and largest number that it can be, from the file's statistics, the filter, and the calculations before it. If a result certainly fits, there's no check, and if it fits in 32 bits, the calculation only takes 32.
- **Otherwise, the CPU does the checking.** ARM has SIMD instructions that saturate, so a number that's too large becomes the largest possible one. They also set a flag, which is only read once after the whole loop.
- **Rows that must not fail,** because a filter or another condition rules them out, get a 0 as one of the operands.
- **Statistics matter most.** On one core, `sum(p * (1 - q))` takes 203 ns per 1,000 rows if they prove that everything fits, and 1,489 if not. Products of two 64-bit numbers are the expensive part, because SIMD has no instruction for them.

Bounds have to be right, because [sorting](20261223-sorting-results.md#rows-are-large-numbers) only gives each value as many bits as they say.

### Filters

- **Conditions that can't fail run first,** so that they protect the others. This is decided by the types and not by statistics, so the same query never fails on one file and works on another one.
- **They also narrow the bounds** of the columns in all rows that pass. With `WHERE a BETWEEN 10 AND 20`, everything after that can rely on `a` being small and not null.
- **If fewer than 1 in 64 rows of a batch pass,** the next batch uses a second version of the code, which jumps to the next 8 rows as soon as none of the current ones are left. From about 10% on, that's slower, because the CPU can't predict it.

### Aggregates

- **`min` and `max`** are stored as the distance from a number just beyond all possible values. So 0 means that there was no value, and often 32 bits are enough.
- **`avg`** is an exact sum that's divided once at the end.
- **`sum(x)`, `sum(x + 1)` and `sum(2 * x)` share one sum,** if it certainly fits. ClickBench's query with 90 sums only keeps one.
- **At most 16 numbers per loop.** With more, there are several loops, and each one filters again. With 60 sums, that's up to 30% faster than a single loop that keeps some of them in memory.
- **Keys that follow from others aren't stored,** such as `k + 1` if there's also `k`.

Source: `crates/compiler/src/plan/numbers.rs` (bounds), `build/filter.rs`, `build/steps.rs`, `build/states.rs`, and `generate/lanes.rs`

## Against DuckDB and DataFusion

**It's faster than both on all 31 queries with expressions,** by 1.8 to 7.0x on Graviton5, and by 1.5 to 24.0x on the M4. DuckDB 2.0.1 and DataFusion 56.0.0 with default settings, best of 9 runs in ms, over 20M rows in memory unless noted otherwise. The first columns are from Graviton5:

| Query | DuckDB | DataFusion | Ours | Speedup | Ours, M4 | Speedup, M4 |
|---|---|---|---|---|---|---|
| `sum(v * 3 - b), sum(a + b)`, half of the rows, from memory | 9 | 7 | 1.9 | 3.7x | 3.0 | 2.7x |
| The same, delta-packed file | 23 | 18 | 6.7 | 2.7x | 6.0 | 3.5x |
| A sum that has to be checked | 15 | 7 | 1.0 | 7.0x | 1.5 | 8.0x |
| A product that has to be checked | 5 | 3 | 1.1 | 2.7x | 1.9 | 1.6x |
| 4 conditions, 0.1% pass | 8 | 6 | 1.9 | 3.2x | 2.3 | 2.6x |
| 4 conditions, 1% pass | 8 | 6 | 2.4 | 2.5x | 3.8 | 1.6x |
| 4 conditions, 10% pass | 10 | 6 | 2.3 | 2.6x | 3.9 | 1.5x |
| 4 conditions, 95% pass | 12 | 8 | 2.3 | 3.5x | 4.1 | 2.0x |
| `OR` and `IN` | 19 | 6 | 2.3 | 2.6x | 3.9 | 1.8x |
| `min`, `max` and `avg` of two columns | 9 | 7 | 1.9 | 3.7x | 3.3 | 2.1x |
| 60 different sums | 71 | 109 | 12.5 | 5.7x | 9.3 | 24.0x |
| `GROUP BY` with `min`, `max` and `avg`, 2M groups | 174 | 165 | 23.6 | 7.0x | 38.5 | 7.8x |
| `GROUP BY k, k - 1, k * 2` | 73 | 79 | 17.5 | 4.2x | 19.6 | 6.7x |
| Calculated columns, 25% of the rows | 13 | 7 | 3.0 | 2.3x | 4.8 | 1.5x |
| Sorting by an expression | 193 | 626 | 32.0 | 6.0x | 41.7 | 8.5x |
| The best 10 by an expression | 10 | 8 | 1.9 | 4.2x | 3.2 | 2.8x |
| TPC-H Q6, from memory | 3 | 4 | 1.2 | 2.5x | 1.8 | 1.7x |
| TPC-H Q6, DuckDB's file | 11 | 12 | 4.6 | 2.4x | 3.8 | 2.9x |
| TPC-H Q6, PyArrow's file | 18 | 33 | 9.9 | 1.8x | 6.9 | 3.6x |
| The sums of TPC-H Q1, by line number | 9 | 20 | 3.0 | 3.0x | 3.0 | 3.0x |
| ClickBench, 90 sums | 12 | 13 | 2.7 | 4.4x | 2.3 | 3.9x |
| ClickBench, `ClientIP - 1` and so on as keys | 28 | 29 | 10.4 | 2.7x | 11.2 | 2.3x |

Source: `cargo bench -p cli -- expressions`

## Rules for errors

These add to the [ones for sorting and limits](20261223-sorting-results.md#rules-for-errors):

- **A row that another condition rules out never fails,** no matter in which order they're written.
- **With groups and only a `LIMIT`,** a group whose `SELECT` fails is replaced by another one. A sum that doesn't fit always counts.
- **If rows with the same sort key are cut off by a limit,** it's up to chance which ones are used, and so also whether a failing one is among them.

## What didn't help

- **Leaving a step early after every condition,** instead of only after the first and the last one.
- **Always using the version that leaves early.** On files where 10% of the rows pass, it was 18% slower.

## Testing

- **Random pipelines** ran in the interpreter for pipelines, in the one for instructions, and as machine code. The first one also checks that every value is within its bounds. About 1.6 million of them passed after the last bug was fixed.
- **Random queries** are compared with DuckDB. 10 to 25% of them fail in both engines, so overflows are covered as well. They avoid a few things where DuckDB changes the calculation, such as `(b * 7) * i` into `(b * i) * 7`, which overflows in other cases.
- **They found two bugs that gave wrong results or errors:** the bounds of `sum(x + 5)` didn't include the 5s, which are only added at the end, and `GROUP BY (i * i) IS NULL, i` calculated `i * i`, although only nulls matter.
- **Merging found a third one.** The bounds after a filter were used for finding the best row groups, where values from before the filter show up. Both parts worked on their own.
- **We broke the code in 125 places.** The tests noticed every change that could lead to a wrong result, after three gaps were closed.

## Limits

- **Not supported yet:** lists with more than 5,000 constants. Adding months to a column of dates came with the [functions](20261224-functions-plan.md). Division, casts that round, `IN` with floats, and calculating with the result of `avg` came with [floats](20261224-strings-and-floats-plan.md#5-floats).
- **A group can have up to 1,000 numbers,** and a query up to 1,000 sort keys.

## Open questions

- Without statistics, as in JSON and CSV, nearly everything needs a check. Would it help to first try 32 bits, and to fall back if that fails?

**Answered since then:** both other engines check `HAVING` conditions on keys before grouping, which is faster. For us, sums of groups that `HAVING` removes would then no longer fail. That's fine (Kuba, 2026-12-25), and comes with the [optimizer](20261225-optimizer-plan.md#what-follows-from-them).
