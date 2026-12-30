# Dates and times

How dates, intervals, time zones and formats work in here, why, and what we measured. What each engine returns is in the [note on semantics](../sql-semantics.md#dates-and-timestamps), and its bugs are in [Bugs in other engines](../other_engine_bugs.md).

All measurements are from the remote machine with 8 cores (Graviton5), next to many other jobs, on 2026-12-28 and 29. DuckDB is 2.0.1 from its website. The scripts weren't kept.

## How values are stored

- **Nearly all of them are a single number:** a date is a number of days with 32 bits, and everything else has 64 bits: microseconds or nanoseconds since 1970, microseconds or nanoseconds since midnight for the time of a day, and microseconds for most intervals. So groups, sorts, joins and sums need nothing new.
- **While planning, an interval has three parts:** months, days and microseconds, each of which can be calculated. `d + n * INTERVAL '1 month'` adds `n` months to a date, and nothing is stored for the interval.
- **When it's stored, its type says which parts it can have.** PostgreSQL and DuckDB store 16 bytes for each one, and compare three parts. In ours, a difference of timestamps, a number of days and a number of hours are one number each, so that sums, groups and sorts are as fast as for any other number. Only the others have all parts, such as `age(a, b)` or `INTERVAL '1 month'`. See [Intervals](#intervals).
- **The types with a time zone contain the zone of the session.** So parsing, printing and casts need nothing else, and constants are calculated while planning.

## Intervals

An interval has one of five kinds, which are a part of its type. They only depend on how it's written in the query:

| Kind | Stored as | Examples |
|---|---|---|
| Days | One number, the length. Whole days in it are days, and the rest is time | `t - u`, `n * INTERVAL '1 day'` |
| Passed | The same, but it's added as time that really passes | The difference of two timestamps with a time zone |
| Time | One number, and all of it is time | `n * INTERVAL '1 hour'`, `INTERVAL '26 hours'` |
| Parts | Like a text of 12 or 16 bytes | `age(a, b)`, `INTERVAL '1 month'`, `t - u + INTERVAL '26 hours'` |
| Large | Like a text of 20 bytes | `INTERVAL '1000000 years'`, or everything with parts once a query needs more than 292,000 years |

- **Parts look like a text to everything that moves or sorts values.** The text starts with the length, with its most significant byte first and the sign flipped, and the days and months come after it. So `max`, windows, lists and quantiles work without knowing about intervals, and the length alone is a single load.
- **Comparing, joining, grouping and sorting go by the length.** A month has 30 days there, and a day 24 hours, as in PostgreSQL and DuckDB. Groups use the length as their key, and show the smallest value of each group.
- **Everything else goes by the parts:** printing, `extract`, `sum`, `avg`, and adding them to a date. An interval that's calculated also knows its length if that takes less than adding up its parts. So `t - u + INTERVAL '1 hour' > INTERVAL '3 days'` is still a condition about `t`, and skips row groups.
- **`t + (u - t)` is `u`,** also if clocks change in between. That's what "passed" is for. In PostgreSQL, it can be an hour off, because the days are added as local ones.
- **Sums are three sums of whole numbers** if there are parts, so totals over periods can also subtract them again. **Averages are exact** until the last step: only the microseconds are rounded. PostgreSQL also rounds the days that are left of a month, so its averages can be a few hundredths of a second off.
- **An interval is null if one of its parts is.** The analysis of nulls can't see that all parts of `age(a, b)` are null together, so `age` says so itself. Without that, `extract` from it took 7% longer.
- **The text of one with parts has its own kernel.** As a concatenation of all parts, the expression grew so large that planning took 400 ms.

As CPU time in ms for 5M timestamps `l`, where `d` is `l - TIMESTAMP '...'`:

| | Only one number for all | Now | DuckDB |
|---|---|---|---|
| `avg(d)` | 6.2 | 6.1 | 67 |
| Groups by a difference of hours | 27 | 28 | 132 |
| `SELECT DISTINCT d` | 81 | 84 | 358 |
| `row_number()` by `d` | 17 | 16 | 151 |
| `count(*)` where `d > INTERVAL '100 days'` | 6.3 | 6.3 | 90 |
| `max(d / 2)`, which is still a single number | 10.7 | 10.0 | 163 |
| `max(d * 2)`, which has parts now | 9.5 | 27 | 134 |
| `max(age(l, ...))` | - | 112 | 210 |
| Groups by `age` of a date | - | 146 | 244 |
| `max(age(l, ...)::VARCHAR)` | - | 307 | 468 |
| `max(l + i)`, where `i` is stored with parts | - | 259 | 315 |

<a id="long-intervals"></a>
### Long intervals

Months and days have 32 bits each, as in the other engines. So an interval can have 178,956,970 years, but from about 292,000 on, its length in microseconds doesn't fit in 64 bits. Hardly any query has such intervals, and it should cost the others nothing:

- **A constant says so while planning.** For everything that's calculated, cast from text or read from a file, nobody knows it before. There, the length is checked anyway, and if it doesn't fit, the planner starts the statement again with large intervals. This is also done if something else was out of range, because an error can't say what it was about.
- **A large one has a length of 96 bits.** It comes first, with its most significant byte at the start, so everything that sorts or compares texts still works. What it's compared by is only these 12 bytes, which is a text without an address.
- **Whatever only needs the parts never starts again,** such as `extract(year FROM i)` for a column of a file.
- **All tests for intervals also run with large ones,** and have to return the same.
- **Normal intervals take as long as before.** Only `TRY_CAST(s AS INTERVAL)` has one check more, which takes about 1 ns for each row.

<a id="infinite-dates"></a>
## Infinite dates

They're the largest number of the type and its negative, as in DuckDB. For everything that only compares, sorts or moves values, that's enough. Calculating with them is what needs care: a day after the last number is an error, and a day before it a date in the year 5881580.

- **Only calculations look for them, and only if there can be some.** The largest and smallest value of a column nearly always rule it out, and then the generated code is the same as before. They're missing for CSV, JSON, and a few Parquet files.
- **What it costs,** as CPU time over 6M rows: nothing measurable for Parquet, in 14 queries. For CSV, seven queries take 0 to 5% longer, apart from groups by `date_trunc('month', t)`, with 165 instead of 150 ms.
- **It's one check for a whole calculation, and not for each step of it.** `date_trunc('month', t) + INTERVAL '1 day'` has about ten steps. If `t` is infinite, so is the result, whatever is in between. If the result isn't a date or a timestamp, it's null.
- **The check is added when the code is generated,** after all rules of the optimizer. So these still see `t::DATE = '2024-01-01'` as a condition about `t`, and skip row groups.
- **Texts take the rare path** that's there for years after 9999 anyway, so printing a usual date takes as long as before.

## Functions of dates

- **Everything about months goes through two functions:** from a date to the number of its month, and back to the first day of a month. With these, `date_diff`, `date_sub`, `age`, `last_day` and adding months are plain arithmetic, with the usual bounds and checks.
- **Splitting a date** takes 25 instructions in general purpose registers, and 45 with vectors. In a loop over single rows, only one lane of a vector counts, so the first way took half the CPU time for `strftime(t, '%Y-%m-%d')`: 59 instead of 117 ms for 5M rows. Loops over several rows still use vectors, for four dates at once.
- **Names of days and months** are a lookup by their number. As a chain of comparisons, groups by `dayname` took 17.7 instead of 3.7 ms for 6M rows, and DuckDB needs 5.
- **Constants move to the other side of a comparison,** so `t - INTERVAL '1 day' > now()` skips row groups, and can't fail for a `t` that's far away.

| 5M timestamps, or 6M dates of `lineitem` | Ours, ms | DuckDB | CPU time, ours | DuckDB |
|---|---|---|---|---|
| `max(strftime(time, '%Y-%m-%d'))` | 11.0 | 44 | 59 | 207 |
| With `%a, %d %b %Y` | 22.5 | 41 | 105 | 227 |
| `sum(date_diff('month', ...))` | 4.9 | 13 | 24 | 67 |
| `sum(extract(year FROM age(...)))` | 4.3 | 36 | 20 | 192 |
| Groups by `monthname` | 5.7 | 6 | 27 | 25 |
| Groups by `time_bucket(INTERVAL '15 minutes', time)` | 10.2 | 35 | 50 | 200 |
| `max(l_shipdate + n * INTERVAL '1 month')` | 5.5 | 26 | 33 | 165 |

## Time zones

**Others call a library for each value.** With a time zone, DuckDB gets 4 to 8 times slower for groups by the day or the hour, and `date_diff` is [known to be slow](https://github.com/duckdb/duckdb/issues/30567). In ours, a zone hardly costs anything:

- **A zone is a list of moments where its offset changes,** from `/usr/share/zoneinfo`, which macOS and Linux both have. For later years, there's a rule at the end of each file, which repeats every 400 years, because these are exactly 20,871 weeks. ([The format](https://www.rfc-editor.org/rfc/rfc9636.html))
- **The other way around, from local time to UTC,** works the same with other moments: a change at `T` to the offset `o` counts from the local time `T + o` on. That's the first of two times if one is skipped, and the second one if there are two, as in PostgreSQL.
- **The bounds of a column usually say between which moments all values are.** With up to four changes in there, the offset is a constant, or a few comparisons and selects.
- **Otherwise, it's a lookup:** the time from the first to the last change is split into at most 8,192 parts, and a table says how many changes come before each of them. That leaves one more comparison, or two for zones with changes that are only a month apart, such as `Africa/Casablanca`.
- **Filters still skip row groups.** Close to a change, local times aren't in order: `t::TIMESTAMP >= '2024-10-27 02:30'` is true for half an hour before the clocks are set back, not for the next half an hour, and then again. So for each constant, the planner finds out exactly which moments pass. Nearly always, that's a single comparison. Otherwise, there's one for all of them, which row groups are skipped by, and one for the gap.

| 5M moments in random order, `Europe/Warsaw`, in ms | A month | DuckDB | A year | DuckDB | 34 years | DuckDB |
|---|---|---|---|---|---|---|
| Changes of the offset | 0 | | 2 | | 68 | |
| Groups by `t::DATE` | 12.8 | 129 | 15.7 | 160 | 13.5 | 142 |
| The same without a time zone | 12.7 | 20 | 10.5 | 21 | 13.6 | 33 |
| `sum(v)` for each `date_trunc('month', t)` | 21.1 | 254 | 34.1 | 228 | 42.5 | 248 |
| `max(t::VARCHAR)` | 50.9 | 174 | 49.3 | 259 | 56.3 | 209 |
| `max(local::TIMESTAMPTZ)` | 7.4 | 177 | 7.8 | 167 | 6.1 | 193 |
| `sum(date_diff('day', t, ...))` | 9.2 | 1304 | 5.9 | 901 | 7.1 | 1078 |

**In CSV,** 2M local times that had to be converted took 39 ms, the same as a `TIMESTAMP` 34 ms, and ones with a `Z` 38 ms. DuckDB needed 319, 183 and 179 ms.

**Which files have zones:** Parquet columns count as moments only if the newer logical type says that they're in UTC. The older types should mean that as well, but older programs also wrote local times like that. DuckDB does the same.

## Reading formats

`strptime('5.3.2024', '%d.%m.%Y')`, `to_date` and `to_timestamp` get a kernel for exactly their format:

- **First, it assumes that all numbers have all of their digits.** Then every part is at a known place, so vectors check up to 16 characters at once and make numbers of the digits.
- **If that's wrong, it goes part by part,** with a bit for each character that says whether it's a digit.
- **It learns which way works.** After a text that needed the second way, one text skips the first one. If the next try fails as well, it's two, then four, and up to 128. So a column with `3/5/2024` only pays for one way, and a single such date among thousands changes nothing.
- **Names of months and days** are found with a single lookup: their first three letters times a constant are the place in a small table.
- **Everything rare** goes to a simple version in Rust, which also writes the errors.

| Texts, 5M without a dictionary, in ms of CPU time | Part by part | Now | DuckDB |
|---|---|---|---|
| Only `max(length(text))` | 53 | 57 | 140 |
| `2024-03-05 16:06:07` | 131 | 98 | 320 |
| The same with `::TIMESTAMP` | 107 | 111 | 274 |
| `05.03.2024` | 70 | 63 | 237 |
| `3/5/2024` | 126 | 105 | 265 |
| `05 Mar 2024` | 69 | 64 | 343 |
| `05/Mar/2024:16:06:07 +0000` | 167 | 130 | 460 |
| `3/5/2024 4:06 PM` | 226 | 163 | 387 |
| `3/5/2024` with two formats, of which the second one fits | 176 | 156 | 2442 |

With a dictionary, which most files have for dates, each text is only read once. Then all of these take about 10 ms, and 150 to 270 in DuckDB.

## Times of a day

`TIME` is a number of microseconds since midnight, from 0 to 24:00, and `TIME_NS` the same in nanoseconds. Both have the kernels of timestamps for reading and printing.

- **From a timestamp,** it's what's left after the days, in local time if there's a zone. **With an interval,** it's a sum that goes around midnight.
- **In CSV and JSON files,** `10:20` without seconds stays text, because it could also be minutes and seconds, or the result of a game.

| 5M timestamps in random order, or 2M rows of CSV | Ours, ms | DuckDB | CPU time, ours | DuckDB |
|---|---|---|---|---|
| `max(t::TIME)` | 5.1 | 17 | 11 | 47 |
| Groups by `extract(hour FROM t::TIME)` | 9.1 | 27 | 27 | 74 |
| `max(t::TIME::VARCHAR)` | 22.5 | 59 | 62 | 183 |
| `max(text::TIME)` | 36.1 | 68 | 95 | 233 |
| `max(time)` from CSV | 15.2 | 54 | 26 | 115 |

## What isn't there

- **Comparing lists of intervals that have several parts,** `UNION` without `ALL` in a recursion with them, and `mode`, `sum(DISTINCT ...)` and `array_agg(DISTINCT ...)` of them. These would have to see that 24 hours and 1 day are the same.
- **`to_char` for numbers and intervals,** and in its formats: `TZ` for abbreviations such as `CEST`, `RM` for Roman numerals, `BC` and `AD`, `Y,YYY`, `IDDD`, `IYY`, `FX` and `TM`.
- **Formats and time zones from a column.**
- **`RANGE` frames of days or months over moments,** unless the zone always has the same offset. Around a change, the start of the frame would have to move back, which our loops can't do. A number of hours works.
- **`TIMETZ`,** and types with fewer digits, such as `TIME(3)`.
- **Not tried:** keeping the date part of `strftime` for rows of the same day. That would only help if rows are in the order of time.
