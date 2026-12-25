# `string_agg` and small functions: detailed plan

Kuba asked for these on 2026-12-25, after [SQLStorm](20261225-optimizer-plan.md#how-we-dont-overfit) had shown that they're missing.

**Status:** Kuba agreed to it on 2026-12-25, with his [choices](#choices). It's built after window functions and `ROLLUP`, and before cleanups and the optimizer. The design is from Claude.

## What queries use

Counted in the 4,713 open queries of SQLStorm. 18.5% of them have `string_agg`:

| | Calls |
|---|---|
| `string_agg` | 1,246 |
| - with `DISTINCT` | 933 |
| - with `ORDER BY` inside | 38, of which 29 also have `DISTINCT` |
| - with a separator that isn't a constant | hardly any |
| `trim` | 149 |
| `array_agg` | 94 |
| `replace` | 60 |
| `current_date`, `now` | 26 |
| `left`, `right` | 24 |
| `concat_ws` | 22 |
| `ILIKE` with a pattern from a column | 17 |
| `position`, `strpos` | 15 |
| `initcap` | 8 |
| `lpad`, `repeat`, `mod`, `greatest`, `least`, `split_part` | 3 to 4 each |

So **`string_agg(DISTINCT x, ', ')` is by far the most common form.**

## What others do

Tried on 2026-12-25 with PostgreSQL 18.7, DuckDB 2.0.1 and DataFusion 56.0.0:

| | PostgreSQL | DuckDB | DataFusion |
|---|---|---|---|
| Nulls | Left out | Left out | Left out |
| A group with only nulls | Null | Null | Null |
| No rows at all | Null | Null | Null |
| Without `ORDER BY` | In the order of the rows | The same | The same |
| `DISTINCT` without `ORDER BY` | Sorted | In the order in which they first come | Any order |
| `DISTINCT` with `ORDER BY` something else | Error | Error | Error |
| `string_agg` of a number | Error | Works | Works |
| Without a separator | Error | A comma | Error |
| The separator is a column | Works | Error | Error |

**The small functions** return the same in all three, as far as they have them. Some details:

- **`trim` only removes spaces,** and not tabs or line breaks. `trim(both 'xy' from s)` removes any of these characters.
- **`replace(s, '', 'x')`** returns `s`.
- **`left(s, -1)`** leaves out the last character. Characters count, and not bytes.
- **`concat_ws`** leaves out nulls, but not empty strings.
- **`greatest(1, NULL, 3)`** is 3.
- **`mod(-7, 3)`** is -1, as for `%`.
- **`initcap`** doesn't exist in DuckDB.

**Math without a real result:**

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `sqrt(-1)` | Error | `NaN` | Error | Error |
| `ln(-1)` | Error | `NaN` | `NaN` | Error |
| `power(-8, 0.5)` | Error | `NaN` | `NaN` | Error |
| `ln(0)` | Error | -Infinity | -Infinity | -Infinity |
| `power(0, -1)` | Error | Infinity | Error | Infinity |


## How `string_agg` works

It's similar to a [`median`](20261225-more-functions-plan.md#how-they-work): all values of a group are needed, and then one pass over them makes the result.

1. **The rows are sorted by group,** and within it by what the order asks for. We have that for medians, and window functions are getting a pass over sorted rows that starts again with each partition.
2. **The pass first adds up the lengths** of a group, and then copies the texts and separators into one piece of memory. So nothing ever has to grow.
3. **With `DISTINCT`,** the rows are first grouped by the key and the text, as for [distinct counts](20261224-distinct-plan.md#how-it-works), together with the first place where each text comes. Then each one is only sorted, by that place, and copied once.

- **Without `ORDER BY`,** the place in the file is the order, also with `DISTINCT`, as for [`row_number()`](20261225-windows-and-rollup-plan.md#choices). After a join, there's no such order, so any is fine.
- **Generated code does the copying.** It's the same as for [`||`](20261225-more-functions-plan.md#how-they-work), and most texts are short.
- **An alternative to measure:** each thread keeps a list for each group, and they're put together at the end. For few large groups, that could be faster than sorting.
- **Memory:** a result can be as large as all of its texts, and counts towards the limit of the query.
- **It also works as a window function** over a whole partition, because that's a grouping with a join.

## The other functions

All of them become [generated code](../clarifications.md#code-generation), without calls into a library.

| | What they need |
|---|---|
| `trim`, `ltrim`, `rtrim`, `left`, `right`, `split_part` | Nothing is copied, because the result is a part of the text. As for `substring` |
| `substring` with a start or length that isn't a constant | The same. Today, that's an error |
| `replace`, `lpad`, `rpad`, `repeat`, `reverse`, `initcap`, `concat_ws` | A new text, as for `upper` and `\|\|` |
| `position`, `strpos` | The search from `LIKE`, but returns the place |
| `greatest`, `least`, `mod`, `sign`, `sqrt`, `power`, `exp`, `ln`, `log10` | Numbers. `power`, `exp` and the logarithms are the most work, because there are no instructions for them |
| `current_date`, `now()` | A constant for the whole statement |
| `WITH RECURSIVE` for queries that don't refer to themselves | Only accepting the word. That's the case in 201 of the 495 open queries that have it |

- **Functions of a dictionary's entries** only run once for each entry, as for the ones that exist.
- **`exp`, `ln` and `power`** have to be right up to the last digit or two. Other engines call the C library for that, so results can differ in the last digit.

## Not included

- **`array_agg`,** because we have no type for lists. Both come after the optimizer, at the same time as `WITH RECURSIVE`. (Kuba)
- **`LIKE` with a pattern from a column.** Our kernels are generated for one pattern. `x ILIKE '%' || y || '%'` is the usual form, and could become a search for `y` one day.
- **Sorting by languages,** for `DISTINCT` and `ORDER BY` inside. Texts are compared by their bytes, as everywhere.

## Who builds it

One agent, in two steps: the functions first, because they're independent of everything else, and then `string_agg`, which needs the pass over sorted rows from the window functions.

## Testing

- **Random texts against DuckDB and PostgreSQL:** empty, long, with several bytes for a character, and at the end of a page.
- **`string_agg`** with few and many groups, one huge group, only nulls, the same text many times, and results of several MB.
- **Every function** also in the slow interpreters, which check all memory accesses.

## Goals

- **Faster than DuckDB and DataFusion** for each of them.
- **`string_agg(DISTINCT ...)`** takes at most twice as long as `count(DISTINCT ...)` over the same column, if the texts are short.
- **All open queries of SQLStorm run** that don't need `WITH RECURSIVE`, lists, or something as rare.

## Choices

Kuba decided on 2026-12-25:

1. **`string_agg(DISTINCT x, ', ')` without an order** puts the texts in the order in which they first come, as DuckDB did in our test. PostgreSQL sorts them.
2. **Numbers are allowed,** as in DuckDB and DataFusion. In PostgreSQL, they need a cast first. **A missing separator is an error,** as in PostgreSQL and DataFusion. DuckDB takes a comma.
3. **Math without a real result is an error,** and an infinite one is infinity, as for our `1 / 0`.
4. **The list of functions** is fine as it is.
