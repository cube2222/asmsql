# `string_agg` and small functions: detailed plan

Kuba asked for these on 2026-12-25, after [SQLStorm](20261225-optimizer-plan.md#how-we-dont-overfit) had shown that they're missing.

**Status:** Kuba agreed to it on 2026-12-25, with his [choices](#choices). The [functions](#the-functions-as-built) and [`string_agg`](#string_agg-as-built) are built since 2026-12-26. The design is from Claude.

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
| `DISTINCT` without `ORDER BY` | Sorted | Any order | Any order |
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

All of them become [generated code](../../clarifications.md#code-generation), without calls into a library.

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

## The functions, as built

**All of them work** since 2026-12-26, also in filters, keys of joins and groups, and windows. Added to the list were `FETCH FIRST 10 ROWS ONLY`, which 175 of the open queries use instead of `LIMIT`, and `^` as a power.

- **`exp`, `ln`, `log10` and `power` are our own,** with SIMD for two floats at once and without branches. They're at most 0.62 units of the last digit away from the exact results, over 20,000 random numbers, where 0.5 would be perfect. The code is written once, for machine code and for Rust, so both return the same bits. The logarithm is calculated as the sum of two floats, because `power` multiplies its error by up to 700.
- **If all values but the first are constants,** the function has code of its own for these, and runs while the column is read, once for each entry of a dictionary. Otherwise, all values of a batch are calculated first, and then a kernel goes through the rows.
- **What Claude chose:**
  - `now()` and `current_date` are in UTC, and the same everywhere in a statement.
  - `sign` returns an `INTEGER`, and `sqrt`, `exp`, `ln`, `log10` and `power` always a `DOUBLE`.
  - The characters for `trim` have to be constant.
  - `^` comes before `*`, as in PostgreSQL.
  - Without a result, such as for `sqrt(-1)`, there's no error if another value is null.
  - `repeat` fails for more than 1 GB, as in PostgreSQL.
- **Not supported:** `FETCH FIRST ... WITH TIES` or `PERCENT`, and `WITH RECURSIVE` for queries that use themselves, which has its [own plan](20261225-recursive-plan.md).

**After that, 3,549 of the 4,713 open queries of SQLStorm** could be planned, and 4,301 with `string_agg`. What the others needed before `string_agg`:

| | Queries |
|---|---|
| `string_agg` | 773 |
| `WITH RECURSIVE` that uses itself | 294 |
| `array_agg` | 50 |
| `LIKE` with a pattern from a column | 11 |
| `random()` | 5 |
| `date(x)`, which comes with `string_agg` | 3 |
| Everything else | 28 |

**A bug that this fixed:** with only a `LIMIT`, and a function of text that's put together, such as `upper('n' || (n * 2))`, an error in one row could make the function read text from an earlier batch, whose memory may be gone. It was never seen to crash.

**Faster than DuckDB and DataFusion on 32 of the 33 new queries,** by 1.1 to 4.9 times. For `power` of a single column, all three take about the same time. Some of them, as best of 9 runs in ms, alone on a Graviton5 with 4 cores, on 2026-12-26:

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| `trim(x)` | 188 | 66 | 30 | 2.2x |
| `trim(x, '...')` | 530 | 91 | 31 | 2.9x |
| `replace`, a common word | 168 | 92 | 49 | 1.9x |
| `replace`, a rare word | 112 | 73 | 32 | 2.3x |
| `replace`, from other columns | 153 | 133 | 61 | 2.2x |
| `position` | 110 | 81 | 34 | 2.4x |
| `reverse` | 86 | 80 | 27 | 2.9x |
| `lpad` | 133 | 52 | 26 | 2.0x |
| `lpad` over a dictionary | 98 | 23 | 4.7 | 4.9x |
| `split_part` | 165 | 60 | 27 | 2.2x |
| `split_part`, from another column | 217 | 125 | 39 | 3.2x |
| `concat_ws` | 52 | 67 | 26 | 2.0x |
| `greatest` | 47 | 29 | 6.1 | 4.8x |
| `sqrt` | 20 | 20 | 9.1 | 2.2x |
| `exp` | 13 | 12 | 8.8 | 1.4x |
| `ln` | 26 | 28 | 20 | 1.3x |
| `log10` | 34 | 37 | 23 | 1.5x |
| `power` | 40 | 42 | 39 | 1.0x |
| `power` of two columns | 43 | 46 | 39 | 1.1x |

Source: `cargo bench -p cli -- "functions, "`. `sign`, `mod`, `initcap`, `rpad` and `right` weren't measured.

## `string_agg`, as built

**It works** since 2026-12-26, with `DISTINCT`, `ORDER BY` inside, both, `FILTER`, for numbers and dates, several in one query, with `ROLLUP`, joins, `UNION ALL` and subqueries, and over whole partitions as a window function.

- **Without `DISTINCT` and `ORDER BY`, nothing is sorted.** Each thread appends the texts of a group to pieces of its own. A new piece starts when there's no room left, and with each morsel, and it remembers the place of its first row in the table. Once a group is complete, its pieces are put together in the order of these places. So the result always has the order of the table, which DuckDB doesn't promise with several threads. Over a join, there's no such order, because [joins promise none](../../clarifications.md#order-of-rows). Then the same query can return the texts in another order the next time, even with a single thread, because the join order also depends on measured time. An agent saw that in 1 of 24 runs of an open SQLStorm query. (2026-12-26)
- **With an `ORDER BY`, all rows are sorted once,** by the keys and then by the order of the texts. Each thread goes right on with the groups in its part: it adds up the lengths, and then copies the texts into memory that has exactly the right size. The first and the last group of a part can go on in others, so these are put together at the end. That's also what happens next to a `ROLLUP`, a median, or something with `DISTINCT`.
- **With `DISTINCT`,** the rows are first grouped by the keys and the text, with the first place where it comes. Then only these groups are sorted.
- **What Claude chose:** a separator that's null is an empty one, as in PostgreSQL and DataFusion. In DuckDB, the result is null then. With `DISTINCT`, the order can be any calculation with the text, such as its length, as in DuckDB.
- **Not supported,** with a clear error: a separator from a column, `DISTINCT` with an order by something else, frames and orders in `OVER`, and more than 4 GB of text for a group.

**Faster than DuckDB and DataFusion on all 12 queries.** Best of 9 runs in ms, alone on a Graviton5 with 4 cores, on 2026-12-26:

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| Everything in one text | 27 | 19 | 12 | 1.6x |
| 100 texts of 2.7 MB | 68 | 92 | 45 | 1.5x |
| Many groups | 115 | 119 | 91 | 1.3x |
| Groups of 100 rows | 99 | 170 | 71 | 1.4x |
| Numbers | 124 | 130 | 98 | 1.3x |
| Ship modes for each order | 73 | 84 | 38 | 1.9x |
| `ORDER BY`, few large groups | 250 | 588 | 125 | 2.0x |
| `ORDER BY`, many groups | 628 | 1,027 | 182 | 3.4x |
| `DISTINCT`, few keys | 70 | 114 | 40 | 1.7x |
| `DISTINCT`, many keys | 72 | 1,177 | 42 | 1.7x |
| `DISTINCT`, all pairs different | 310 | 2,343 | 226 | 1.4x |
| `DISTINCT`, ship modes for each order | 157 | 2,349 | 102 | 1.5x |

Source: `cargo bench -p cli -- "string_agg, "`

- **`DISTINCT` was meant to take at most twice as long as `count(DISTINCT)`,** for short texts. It takes 1.1 times as long with few or many keys. If all pairs are different, with texts of 32 characters, it's 2.07 times.
- **79 mistakes were put into the code on purpose,** also for the functions. The tests notice 72. Five of the others only cost time, and one was in code that wasn't needed and is gone. The last one is open: if the rows aren't cleared after an error, a function could read text of an earlier batch, and no test would see it.

**Loose ideas for more speed,** from the agent that built it, and not measured:

- **One grouping for `count(DISTINCT x)` and `string_agg(DISTINCT x, ...)`,** because queries often have both.
- **Sort by the hash of long texts as keys,** and not by the texts.
- **A simpler `power` if its result can't be large.** It calculates the logarithm as the sum of two floats, because the error can grow 700 times. For small results, one could be enough.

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

1. **`string_agg(DISTINCT x, ', ')` without an order** puts the texts in the order in which they first come. **Correction from 2026-12-26:** this plan said that DuckDB does the same, but that was a coincidence. It returns them in any order, which even changes between runs. PostgreSQL sorts them. Kuba kept our order on 2026-12-27, knowing that, and that it can change between runs over a join.
2. **Numbers are allowed,** as in DuckDB and DataFusion. In PostgreSQL, they need a cast first. **A missing separator is an error,** as in PostgreSQL and DataFusion. DuckDB takes a comma.
3. **Math without a real result is an error,** and an infinite one is infinity, as for our `1 / 0`.
4. **The list of functions** is fine as it is.
