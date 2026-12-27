# Where SQL engines disagree

How PostgreSQL, DuckDB and DataFusion behave where SQL leaves room, or where engines ignore the standard, and what we do. We tried everything here on 2026-12-23 with DuckDB 2.0.1 and DataFusion 56.0.0, the part on [floats and text](#floats-and-text) on the day after, and PostgreSQL 18.7 on 2026-12-25, with the locale `C.UTF-8`. `scripts/semantics/compare.py` runs most of these cases in all of them.

**The rule** is in the [decisions](../clarifications.md#benchmarks-and-correctness): check both. If they agree, that's a good reason to do the same. If they don't, we pick what's more reasonable, or something of our own. (Kuba) Since 2026-12-25, PostgreSQL is the gold standard for what queries mean, because Kuba has used it the most.

Where another engine is simply wrong, it's in the [list of bugs](other_engine_bugs.md).

## Where PostgreSQL quietly returns something else

These run in PostgreSQL and in our engine, but with another result, so a query that's moved from there could go wrong unnoticed. **Kuba decides whether any of them should change.** The ones with a decision already are at the end.

| | PostgreSQL | Ours | Like ours |
|---|---|---|---|
| `SELECT x FROM t` where `x` is a `FLOAT`, `x = 0.1` | Never true | True for 0.1 | DuckDB |
| `round(2.5)` for a float | 2 | 3 | Both |
| `substring('hello' FROM -1 FOR 4)` | `he`, as positions before the start count | `o`, as -1 is the last character | DuckDB |
| `'2024-01-31 10:00:00+02:00'::TIMESTAMP` | 10:00, without the zone | 08:00, in UTC | DataFusion |
| `upper('ß')` | `ß` with this locale | `ẞ` | DuckDB |
| JSON: `10 < 9`, and `1 = 1.0` | False and true, by value | True and false, as they're written | DuckDB. Kuba decided this |
| JSON: `2.5::INTEGER` | 3 | 2 | DuckDB |
| `5 / 2` | 2 | 2.5 | DuckDB. Kuba keeps ours |
| `ORDER BY x DESC`, nulls | First | Last | DuckDB. Kuba keeps ours |

**Where PostgreSQL fails and we return something:**

- **Dividing by zero,** also with floats, and floats that get too large. We return infinity or `NaN`. Kuba keeps ours for `1 / 0`.
- **`'2.5'::INTEGER`** from text. We round to 3, as DuckDB does.
- **JSON values of another type in a cast:** strings such as `"7"` and `true` can't be cast to numbers there. We return 7 and 1, as DuckDB does.
- **A name that's ambiguous:** `SELECT x FROM (SELECT 1 AS x, 2 AS x)`. We take the first one, as DuckDB does.
- **Text next to a number** in a `UNION`. We make both text, as DuckDB and DataFusion do.
- **A failing cast in `WHERE`** for a row that has no match in a join. All three others fail, although DuckDB only does for some data. We don't, as the join is a condition that removes the row.
- **`n->>'x'::INTEGER`,** because `::` comes first there. Kuba keeps ours.

**Where we fail and PostgreSQL returns something:** a sum of `BIGINT` that doesn't fit into 64 bits, `24:00` as a time, the difference of two timestamps, `LIMIT 1.7`, and `substring` with positions that aren't constant.

Source: `scripts/semantics/compare.py`

## They differ

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `ORDER BY x`, nulls | Last | Last | Last | Last |
| `ORDER BY x DESC`, nulls | First | Last | First | Last |
| `INTEGER + INTEGER` that overflows | Error | Error | Wraps around | Error |
| `sum` of integers that doesn't fit in 64 bits | Returns `numeric`, which has no limit | Returns 128 bits | Wraps around | Error |
| `avg` of a decimal | `numeric`, with 16 digits | 64-bit float | Decimal with four more digits after the point | 64-bit float |
| Type of `1.5` | Decimal | Decimal | 64-bit float | Decimal |
| Type of an `INTEGER` column `+ 1` | `INTEGER` | `INTEGER` | 64 bits | `INTEGER` |
| `DECIMAL(15, 2)` times itself | `numeric`, with all digits | Decimal with 18 digits | Decimal with 31 digits | 18 digits, as we have no larger ones |
| `DATE + INTERVAL '1' MONTH` | Timestamp | Timestamp | Date | Date |
| `CAST(15901 AS DATE)` | Not supported | Not supported | `2013-07-15` | `2013-07-15` |
| Byte columns without a label | - | `BLOB`. `LIKE` fails | Binary. `LIKE` works | Text |
| `5 / 2` | 2 | 2.5 | 2 | 2.5 |
| `1 / 0` with integers or decimals | Error, also with floats | Infinity | Error | Infinity |
| Type of a decimal divided by a decimal | `numeric`, with at least 16 digits | 64-bit float | Decimal with six digits after the point | 64-bit float |
| `5 // 2` | Not supported | 2 | Not supported | 2 |
| `1 // 0` | Not supported | Error | Not supported | Error |
| Name of both an alias and a column, in an `ORDER BY` expression such as `x + 1` | Column | Column | Alias | Column |
| The same in `HAVING` | Column | Column if it's grouped, otherwise the alias | Column | Column |
| Sorting `-0.0` and `0.0` | Equal | Equal | `-0.0` first | Equal |
| `ORDER BY -1` | Error | Error | Ignored | Error |
| A calculation overflows in a row that another condition rules out | Sometimes an error | Sometimes an error | Wraps around | Never an error |
| `sum(x + 5)` | Error, if any `x + 5` overflows | Exact in some cases | 64 bits | Exact |
| A date plus a `BIGINT`, or a date as a number | Not supported | Not supported | Works | Works |
| `sum` of true and false | Not supported | Counts what's true | Not supported | Counts what's true |
| Rows without `ORDER BY`, also with a filter or `LIMIT` | Not tested | Always in the order of the file | Any, and different from run to run | Order of the file |
| Comparing true or false with a number, `WHERE` with a number | Not supported | Works | Not supported | Not supported |
| `LIMIT 1.7`, `LIMIT '1'` | Works | Works | Error | Error |
| `ORDER BY ALL`, results with two columns of the same name | Names work, `ALL` doesn't | Works | Error | Works |

Why we chose what we did, where it isn't obvious:

- **Nulls last, in both directions.** `ORDER BY x DESC LIMIT 10` should return the ten largest values, and not ten nulls. `NULLS FIRST` is there for everything else. (Claude)
- **Rows in the order of the file,** because people expect the first 10 lines from `LIMIT 10`, and because the same query should always return the same rows. Kuba agreed to this. Across the files of a pattern, or the objects of a bucket, it doesn't matter to him.
- **Errors instead of wrong numbers.** Kuba agreed to this for sums and arithmetic.
- **`avg` as a float,** also for decimals. An average usually has no exact decimal form, so both ways have to round, and a float keeps about 16 digits wherever the point is. Four more digits also wouldn't fit into our decimals, because a `DECIMAL(15, 2)` would then need 19. The downsides are that it looks less tidy, and that comparing it for equality is risky. The sum stays exact until the end. Kuba agreed to this, also after hearing that DataFusion returns a decimal.
- **A date plus months stays a date,** because nothing in the result needs a time of day. (Claude)
- **Division always returns a float,** for the same reasons as `avg`: `1 / 3` has no exact decimal form. That's also why `1 / 0` is infinity, which decimals couldn't represent. Kuba agreed to this. The downside is that dividing by zero by mistake doesn't fail.
- **`5 / 2` is 2.5,** because silently losing the `.5` surprises people. Kuba agreed to this. Whole numbers get their own operator, `//`, as in DuckDB, where `-7 // 2` is -3. In DuckDB, `7.5 // 2` is 3.75.
- **`1.5` is a decimal,** so it stays exact, and filters such as `l_discount BETWEEN 0.05 AND 0.07` include the right rows. Kuba asked whether this is slower than a float, and agreed after this reasoning, which we haven't measured yet:
  - Our decimals take 32 or 64 bits, so calculating with them is integer arithmetic. DataFusion's take 128 bits.
  - Compared with a decimal column, the constant is converted once, when compiling. With floats, every value of the column would have to be converted.
  - Together with a float column, the constant becomes a float.
  - Sums are the same in any order, so they can be split between SIMD lanes and threads. Float sums can't without changing the result slightly.
  - Multiplying large 64-bit integers is slower, because NEON has no instruction for it, and overflow has to be checked if statistics don't rule it out.
- **Aliases in `ORDER BY` and `HAVING`.** If a name is all there is in `ORDER BY`, all of them sort by the alias. In a larger expression, it's the column, as in PostgreSQL and DuckDB. Until 2026-12-25, we took the alias there as well. (Kuba agreed to the change) If there's only an alias with that name, we take it, as DuckDB does, while PostgreSQL fails. `HAVING` runs before there's a result, like `GROUP BY`, where all of them pick the column. (Claude)
- **Rows that another condition rules out** never fail, because the result shouldn't depend on the order in which conditions happen to run. (Claude)
- **In a comparison, constants move to the other side,** so `x + 1 < 5` becomes `x < 4` and can't overflow. DuckDB does this in some cases, and we always do. (Claude)
- **Dates and numbers** mix where the meaning is clear, which is counting days. True and false can't be compared with numbers, as that's probably a mistake. (Claude)
- **`ORDER BY -1`** is probably a mistake, as there's no such position. (Claude)
- **Casting numbers to dates** and **unlabelled text** are there because real files need them, and Kuba agreed to both.

## Floats and text

**Plan,** as part of [strings and floats](20261224-strings-and-floats-plan.md). Claude suggested what we do here, and Kuba agreed to it on 2026-12-24. The rows about `ILIKE` and `ESCAPE` came later that day, and Kuba left the choice for `ILIKE` to Claude. All of it is built.

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Type of a `FLOAT` column `+ 1.5` | `DOUBLE` | `FLOAT` | `DOUBLE` | `FLOAT` |
| `f = 0.1` for a `FLOAT` with 0.1 | False | True | False | True |
| How a group of -0 and 0 is printed | -0, which came first | -0.0, which came first in our test | 0.0 | 0.0 |
| Casting 2.5 and 1.5 to whole numbers | 2 and 2 | 2 and 2 | 2 and 1 | 2 and 2 |
| `CAST(1e300 AS FLOAT)` | Error | Error | Infinity | Error |
| `7.5::DOUBLE // 2` | Not supported | 3.75 | Not supported | Not supported |
| `0.3 / 0.1`, both decimals | 3.0000000000000000, a decimal | 2.9999999999999996 | Decimal | 3.0 |
| `'a%b' LIKE 'a\%b'` | True | False | True | True |
| A pattern that ends with its `ESCAPE` character | Error | Error | Only supports `\` | Error |
| `ESCAPE ''` | Nothing is escaped | Nothing is escaped | Error | Nothing is escaped |
| `'İ' ILIKE 'i'` | True | True | False | True |
| `'ς' ILIKE 'Σ'`, `'ſ' ILIKE 's'` | False | False | True | False |
| `trim` of a space that prevents a line break (U+00A0), and other special ones | Stay | Removed | Stay | Stay |
| `WHERE x > 100`, `NaN` in a file from PyArrow | - | Can miss it | Can miss it | Can miss it |
| `WHERE x < 100`, the same file | - | Can return it | Never returns it | Never returns it |
| `max(x)`, the same file | - | Can miss it | Misses it without a filter | Finds it |
| `ORDER BY x DESC LIMIT n`, the same file | - | Can miss it | Can miss it | Finds it |

- **`f = 0.1`:** no `FLOAT` is exactly 0.1, so DataFusion never finds any. In DuckDB, the constant becomes a `FLOAT` as well. This is only about decimals such as `0.1`. A literal such as `1e-1` is a `DOUBLE`, so `f = 1e-1` compares with that and finds nothing, in all three. (Claude)
- **Casts round to the closest number,** and to the even one in the middle, instead of cutting off the digits.
- **`//` is for whole numbers.** In DuckDB, it's the same as `/` for others.
- **`\` in `LIKE`** makes the next character stand for itself, also without `ESCAPE`. Someone who writes `\%` most likely means that.
- **`ILIKE`** works as in DuckDB: two characters match if they have the same lowercase. So ς, which is only used at the end of words, doesn't match Σ, whose lowercase is σ. (Claude)
- **Text that isn't valid UTF-8** can give any result in `LIKE` and `length`, as long as it's safe. (Claude)
- **`NaN` in files:** PyArrow leaves it out of the smallest and largest value in the footer. So filters can skip a row group although it has a `NaN` that should pass, such as with `x > 100`, `x <> 3` or `x = 'NaN'`. Both engines do that, and find the same `NaN` in files from DuckDB, which has no such values in the footer if there's a `NaN`. We do the same for now. (Kuba, 2026-12-24)
  - **Only filters trust the largest value.** For everything else, we assume that there could be a `NaN`. Otherwise, sorting would return wrong numbers, because it only gives each value as many bits as its bounds need.
  - **DuckDB also returns `NaN` for `x < 100`,** if the footer says that the whole row group is smaller. (The explanation is ours, we only saw the result.)
  - **Loose idea: find every `NaN`, and still skip row groups.** (Kuba suggested improving this one day, and the details are from Claude, 2026-12-24) Parquet has a field for [how many `NaN`s there are](20261223-file-formats.md#floats-in-the-footer). If it's 0, everything could rely on the largest value, also `ORDER BY x DESC` with a `LIMIT`, which can't skip row groups of floats today. If it's missing, as in PyArrow's files, filters could no longer skip by the largest value, unless we know that the writer mentions `NaN` in some other way.

They agree on these, so we do the same:

- `FLOAT` with a whole number, a decimal or another `FLOAT` stays `FLOAT`, and `DOUBLE` with anything is `DOUBLE`. The one exception is the first row above.
- `sum` and `avg` of both are `DOUBLE`, `min` and `max` keep the type.
- `NaN` is equal to itself, and larger than everything else, also in `max`. So `x > 100` is true for it, and `x < 100` is false. 0 and -0 are equal.
  - **The exception is a `NaN` with a minus sign,** such as `-x` if `x` is `NaN`. In DataFusion, it's smaller than everything else, and forms a group of its own. In DuckDB, it's like any other `NaN`, and we do the same.
- Calculations with floats that get too large return infinity, and so does `sum`. Casting `NaN` or a float that's too large to a whole number is an error.
- `7.5 % 0` with floats is `NaN`, and `-7.5 % 2` is -1.5. With decimals, `%` returns a decimal, and fails if the divisor is 0.
- Casting a float to a decimal rounds away from zero in the middle, unlike casting it to a whole number.
- Text is ordered by its bytes, so `é` comes after `z`. An empty string isn't null.
- `length` counts characters, and `_` in `LIKE` stands for one, not for a byte.
- A `\` at the end of a pattern stands for itself, if there's no `ESCAPE`.
- `é` and `É` are the same for `ILIKE`, and so are `k` and the sign for Kelvin.

The scripts for this weren't kept.

## Dates, `CASE` and regular expressions

**Built** on 2026-12-24, as part of the [functions](20261224-functions-plan.md). Kuba decided on nanoseconds, `\w` and missing groups, and agreed to what `substring` does with a start before the string. Claude chose the rest, and Kuba has seen the main ones.

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Type of `extract` | `numeric` | 64 bits | 32 bits | 64 bits |
| A date plus an interval of hours | Timestamp | Timestamp | Date, without the time | Timestamp |
| Timestamps with nanoseconds in Parquet | - | Kept | Kept | Kept, in a [type of their own](#nanoseconds) |
| Constants for timestamps with a time zone, or `24:00` | Works, and ignores the time zone | Works | Not tested | Error |
| `substring` with a negative length | Error | What's before the start | Error | Error |
| `substring` with positions that aren't constant | Works | Works | Works | Not supported |
| `CASE` with text and numbers | Error | Converts the numbers | Not tested | Error |
| Type of `CASE` with `1` and `1.5` | Decimal | Decimal | 64-bit float | Decimal |
| `\w` in regular expressions | Unicode here. [Depends on the locale](#letters-in-regular-expressions) | Only ASCII | Unicode | [Unicode](#letters-in-regular-expressions) |
| `regexp_extract` for a group that the pattern doesn't have | No such function | `''` | Not tested | Error |
| `regexp_extract` for a group that matched nothing | No such function | `''` | Not tested | `''` |

- **Regular expressions follow RE2** otherwise, which is what DuckDB uses. Another exception is `\B`, which never matches in the middle of a character. In RE2 it does, and then DuckDB fails, because half a character isn't valid text.
- **Timestamps in UTC** are read as plain ones.
- **An interval with several parts,** such as months and days: only the final result has to be in range, as in DuckDB.

Tried with DuckDB 2.0.1 and DataFusion 56.0.0, partly by the agent that built it. The scripts weren't kept.

### Nanoseconds

**Built** on 2026-12-24: a type `TIMESTAMP_NS`, as in DuckDB. (Kuba) At first, we cut nanoseconds to microseconds, but that changes results. In a file with `…12.123456789` and `…12.123456001`:

| | DuckDB and DataFusion | With microseconds |
|---|---|---|
| Groups | 2 | 1 |
| Rows with `t = '…12.123456'` | 0 | 2 |
| Rows with `t > '…12.123456'` | 2 | 0 |

- **PyArrow 27 writes such files by default,** if its data has nanoseconds.
- **DuckDB's date functions round to microseconds first.** So `date_trunc('second', …)` for the last nanosecond of 1969 returns 1970. DataFusion returns 1969, which is right, and we do the same.
- **`t < TIMESTAMP '3000-01-01'`** is an error in both, because nanoseconds only reach the year 2262. Ours is right for any constant and column.
- **Casting to `TIMESTAMP` or `DATE`** rounds down, because the last moment of a day still belongs to that day. DuckDB rounds to the closest, and DataFusion towards zero. (Claude, Kuba hasn't commented on it yet)
- **Constants with nine digits** keep all of them, as in DataFusion. DuckDB cuts them to microseconds. (The same)
- **The old format with 96 bits** stays in microseconds, as in DuckDB. DataFusion reads it as nanoseconds.
- **All files of a table need the same unit,** if one of them has nanoseconds.

### Letters in regular expressions

**Built** on 2026-12-24: `\w`, `\d`, `\s` and `\b` are about Unicode, and `\p` classes such as `\pL` are supported. (Kuba)

| Only ASCII | Unicode |
|---|---|
| RE2, which DuckDB and ClickHouse use, and Go's `regexp` | Rust's `regex`, which DataFusion uses, and Python 3 |

- **PostgreSQL** goes by the locale of the database. With `C`, it's only ASCII.
- **Why:** with ASCII, replacing `\w+` in `Müller` by `#` gives `#ü#`, which is hardly ever what someone wants. The price is that a pattern can give other results than in DuckDB for text that isn't ASCII.
- **All four change together,** because otherwise a word boundary could be in the middle of what `\w+` matches.
- **`[[:alpha:]]` is ASCII everywhere,** also in Rust, so it's still possible to ask for that.
- **RE2, Go and Rust all have `\pL`** for any letter.

We tried DuckDB, DataFusion, Python, and Go through OctoSQL. The others are from their documentation: [RE2](https://github.com/google/re2/blob/main/doc/syntax.txt), [ClickHouse](https://clickhouse.com/docs/sql-reference/functions/string-search-functions), [Go](https://github.com/golang/go/blob/master/src/regexp/syntax/doc.go), [Rust](https://docs.rs/regex/latest/regex/), and [PostgreSQL](https://www.postgresql.org/docs/current/functions-matching.html).

### `DISTINCT`

Tried on 2026-12-24, while building [distinct counts](20261224-distinct-plan.md):

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `SELECT DISTINCT a ... ORDER BY b` | Error | Picks one of the possible rows | Error | Error |
| `SELECT DISTINCT a + 1 ... ORDER BY a + 1` | Works | Works | Error | Works |
| `COUNT(DISTINCT x)` with only nulls | 0 | 0 | 0 | 0 |
| `SELECT DISTINCT x` with several nulls | One null | One null | One null | One null |

### Joins

Tried on 2026-12-24, while building the base for [joins](20261224-joins-plan.md#the-base). Claude chose what we do:

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Name of a table that is just `'dir/a.parquet'` | - | `a` | `"dir/a.parquet"` | Both |
| `FROM a, b JOIN c ON a.k = c.k` | Error | Works | Error | Works |
| `JOIN b` without `ON` | Error | Error | Works | Works, if `WHERE` has the equality |
| The same table twice without names of their own | Always an error | Error once its name is used | Always an error | Error once its name is used |
| A row without a match, whose calculation fails | Error | Error | Not tested | Never an error |

**Since 2026-12-25,** the third row is history: `JOIN b` without any condition works and returns all combinations, as in DataFusion.

They agree that a name in two tables is an error, also in `ORDER BY x` after `SELECT a.x, b.x`, and that columns in `USING` come once in `*`. In a join, null never matches, `NaN` matches `NaN`, and 0 matches -0.

### Subqueries

For [simple ones in `FROM`](20261224-joins-plan.md#simple-subqueries), tried on 2026-12-25 by the agent that built them:

- **Two columns with the same name** in a subquery: the first one is meant, as in both.
- **`FROM t AS s (a, b)`** with fewer names than columns: the others keep their names, as in DuckDB. DataFusion rejects it.
- **The name of a column in the result** has no quotes, as in DuckDB, so `SELECT "IsMobile"` is called `IsMobile`.

What the two do with 52 other small queries is in the [plan for subqueries](20261225-subqueries-plan.md#what-the-other-two-do). They return the same values for everything that both can run, but DuckDB can run more.

## They agree

So we do the same:

- `sum`, `min`, `max` and `avg` of no rows are null, and `count` is 0.
- `-7 % 3` is -1, and `1 % 0` is an error.
- A date plus an integer adds days. The difference of two dates is a number of days.
- `DATE '2020-01-31' + INTERVAL '1' MONTH` is the last day of February.
- Comparing a date with a string converts the string.
- Adding two `DECIMAL(15, 2)` returns `DECIMAL(16, 2)`.
- Converting 1.25 to one digit after the point rounds away from zero, to 1.3, and -1.25 to -1.3.
- `GROUP BY` and `ORDER BY` can use an alias from the `SELECT`, or the position of a column.
- `LIMIT NULL` means no limit.
- `NaN` comes after all other floats when sorting.
- `1 / 0` with 64-bit floats is infinity, and `0 / 0` is `NaN`.
- **A sum of floats can change between runs,** because threads add up the values in a different order. We summed 5M values from a Parquet file with many row groups 8 times. DuckDB returned 8 different results, which differed from the 15th digit on. DataFusion returned the same result 7 times and another one once. Kuba is fine with this for our engine too.

The script for this wasn't kept.
