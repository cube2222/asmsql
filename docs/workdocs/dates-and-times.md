# Dates and times

**Goal:** the functions for dates and times that everyday queries use, differences of timestamps, time zones, and the type `TIME`.

## What others do

Tried on 2026-12-28 with PostgreSQL 18, DuckDB 2.0.1 and DataFusion 56, on a machine that's in UTC:

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| The difference of two timestamps | `60 days 02:00:00` | The same | `PT5191200S` | Like PostgreSQL |
| `INTERVAL '1' MONTH = INTERVAL '30' DAY` | True | True | False | True |
| `date_diff('month', '2024-01-31', '2024-02-01')` | - | 1, counts how often a month starts | - | Like DuckDB |
| `date_sub` for the same | - | 0, counts whole months | - | Like DuckDB |
| Format a date | `to_char` with `YYYY-MM-DD` | `strftime` with `%Y-%m-%d`, in either order | `to_char` with `%Y-%m-%d` | Both |
| `to_timestamp(1700000000)` | With a time zone | With a time zone | Without | With a time zone |
| 02:30 on the day when summer time starts, and there's no such time | 01:30 UTC | 01:30 UTC | 01:30 UTC | The same |
| 02:30 on the day when it ends, and there are two | The second one | The second one | The second one | The same |
| Rounding down to 15 minutes | `date_bin` with a start | `time_bucket` | `date_bin` | Both |

## Design

### Intervals

- **While planning, an interval has three parts:** months, days and microseconds, each of which can be calculated. So `d + n * INTERVAL '1 month'` adds `n` months to a date, and nothing is stored for the interval itself.
- **As a value, it's a single number of microseconds,** a new type with 64 bits. That's what the difference of two timestamps is, and it can be summed, averaged, compared and grouped like any number. DuckDB and PostgreSQL store 16 bytes for it, and compare three parts.
- **An interval with months couldn't be stored** at first. That changed with [Intervals with parts](#intervals-with-parts).

### Time zones

- **`TIMESTAMPTZ` is a type of its own,** with the same 64 bits as a timestamp, in UTC. It's shown in the time zone of the machine, as [Kuba decided](../clarifications.md#text-and-dates), and an option sets another one. `date_trunc`, `extract` and casts to a date go by that zone, too.
- **Parquet files say whether a column is in UTC,** and DuckDB makes such columns `TIMESTAMPTZ`. If we do the same, queries over such files return other days than today on a machine that isn't in UTC. That's what PostgreSQL and DuckDB do, so it goes to the [choices to review](choices-to-review.md).
- **The rules for time zones** come from the system, in `/usr/share/zoneinfo`, which both macOS and Linux have.
- **Here we go further:** for most columns, it's known from the statistics between which two moments all values are. Within them, a zone only changes its offset a few times, or never. So the generated code adds a constant if there's a single offset, and compares with a few moments otherwise. Others call a library for each value.

### Functions

- **`strftime` and `to_char`** become code for the format: fixed texts are written at once, and numbers with their digits. The date part stays the same for all moments of a day, which is worth using if the rows are in the order of time.
- **`strptime` and `to_timestamp` with a format** are the other direction, on top of the code that reads timestamps from CSV.
- **The rest is arithmetic** on what's in `calendar.rs`: `date_diff`, `date_sub`, `last_day`, `dayname`, `monthname`, `make_date`, `make_timestamp`, `epoch`, `epoch_ms`, `time_bucket` and `date_bin`.
- **Filters still skip row groups:** `date_trunc('month', t) = '2024-01-01'` is a range of `t`. Where that doesn't work yet, it's a part of this.

### `TIME`

A number of microseconds since midnight, with 64 bits. Adding an interval goes around midnight. It's read from Parquet and CSV files, too.

## Steps

1. The functions that only need arithmetic, and `strftime`.
2. Intervals as values.
3. `TIMESTAMPTZ`, `AT TIME ZONE`, and columns in UTC.
4. `strptime`, `to_char` and `to_timestamp` with a format.
5. `TIME`.

**Tests:** each function against DuckDB for random dates from the year 1 to 9999, with the last and first day of months, leap years, and moments before 1970. Time zones for every hour of several years, in zones with odd offsets such as `Asia/Kathmandu`, and with rules that changed.

**State:** steps 1 to 5 are built, and so are intervals that keep their parts. (2026-12-28) Next are `TIME` with nanoseconds, and then the clean-up.

## What was changed on the way

- **`date_diff` of weeks counts whole seven days,** as in DuckDB. At first, ours counted Mondays, as [DuckDB's documentation says](../other_engine_bugs.md#date_diff-doesnt-count-the-starts-of-weeks), but Kuba prefers what it really does.
- **Intervals keep the parts they were written with,** as Kuba decided. At first, all of them were a single number, and `INTERVAL '26 hours'` was printed as `1 day 02:00:00`.
- **Everything about months goes through two functions:** from a date to the number of its month, and back to the first day. With these, `date_diff`, `date_sub`, `age`, `make_date`, `last_day` and `date + n * INTERVAL '1 month'` are plain arithmetic, with the usual bounds and checks.
- **Constants move to the other side of a comparison for dates and intervals, too,** as they did for numbers. So `t - INTERVAL '1 day' > now()` skips row groups, and it can't fail anymore if `t` is far away.
- **A `CASE` that picks constants by a number is a lookup now.** Names of days and months are such ones. And groups by such a name are groups by its number.

## Measured

On the remote machine with 8 cores, next to other jobs, on 2026-12-28. The first table has 5M timestamps, all others are about the 6M dates of `lineitem` at scale factor 1. The best of 7 runs, in ms, and DuckDB 2.0.1 from its website:

| | Ours | DuckDB | CPU time, ours | DuckDB |
|---|---|---|---|---|
| `max(strftime(time, '%Y-%m-%d'))` | 11.0 | 44 | 59 | 207 |
| With `%Y-%m-%d %H:%M:%S` | 19.7 | 49 | 111 | 257 |
| With `%a, %d %b %Y` | 22.5 | 41 | 105 | 227 |
| Groups by `strftime(l_shipdate, '%Y-%m')` | 13.0 | 45 | 59 | 218 |
| `sum(date_diff('month', ...))` | 4.9 | 13 | 24 | 67 |
| `sum(date_sub('month', ...))` | 8.5 | 51 | 42 | 283 |
| `sum(extract(year FROM age(...)))` | 4.3 | 36 | 20 | 192 |
| Groups by `dayname` | 3.7 | 5 | 16 | 24 |
| Groups by `monthname` | 5.7 | 6 | 27 | 25 |
| Groups by `time_bucket(INTERVAL '15 minutes', time)` | 10.2 | 35 | 50 | 200 |
| `max(l_shipdate + n * INTERVAL '1 month')` | 5.5 | 26 | 33 | 165 |
| `max(make_date(...))` | 3.5 | 9 | 19 | 60 |

- **Splitting a date in general purpose registers** takes 25 instructions, and with vectors 45. In a loop over single rows, only one lane counts, so that's twice as fast for `%Y-%m-%d`: 59 ms of CPU time, and 117 before. SIMD loops still use vectors for four dates at once.
- **Names of days and months** were slower than in DuckDB at first, with 17.7 instead of 7 ms for groups by `dayname`. They were a chain of comparisons and selects for each half of the text.
- **Groups by the name of a month** are the closest, because DuckDB does nearly the same work. Most of our time goes into the number of the month.
- **Not tried:** keeping the date part of `strftime` for rows of the same day. That would only help if rows are in the order of time.

## Time zones

**How it works:**

- **A zone is a list of moments where its offset changes,** from the file, and for later years from the rule at its end. That repeats every 400 years, because these are exactly 20,871 weeks.
- **From UTC to local time** adds the offset after the last change before a moment. **The other way around** is the same with other moments: a change at `T` to the offset `o` counts from the local time `T + o` on. That's the first of two times if one is skipped, and the second one if there are two, as in PostgreSQL.
- **The types `TIMESTAMPTZ` and `TIMESTAMPTZ_NS` contain the zone of the session.** So parsing, printing and casts need nothing else, and constants are calculated while planning. The second type is for files from pandas, which writes nanoseconds in UTC by default.
- **Everything about zones is one expression with four kinds,** `InZone`: to local time, back to UTC, the offset itself, and the last start of an hour or less. All functions are made of these and of what was there for timestamps without a zone: `date_trunc('day', t)` is local time, then the start of the day, and then back to UTC.
- **With up to four changes within the bounds of a value,** the offset is a constant or a few comparisons and selects, which SIMD loops do for four values at once. **Otherwise, it's a lookup:** the time from the first to the last change is split into at most 8192 parts, and a table says how many changes come before each of them. That leaves one more comparison, or two for zones with changes that are only a month apart, such as `Africa/Casablanca`.
- **Reading local times** from CSV, JSON and text needs the same lookup, right in the kernel. A `Z` or an offset at the end skips it.
- **In filters, constants still move to the other side.** Close to a change, local times aren't in order: `t::TIMESTAMP >= '2024-10-27 02:30'` is true for half an hour before the clocks were set back, not for the next half an hour, and then again. So for each constant, we look at the stretches around it, and find out exactly which moments pass. Nearly always, that's a single comparison, and otherwise one for all of them, which row groups can be skipped by, and one for the gap. No row group with a row that passes is left out, and the condition can't fail.

**What was decided on the way:**

- **`time_bucket` and `date_bin` count in UTC** if there's no time zone, as in all others. DuckDB's developers [say that it's on purpose](https://github.com/duckdb/duckdb/issues/17554), because TimescaleDB does the same. At first, ours went by local time. Both take a time zone as the last argument, which makes them local.
- **`generate_series` with days or months in a time zone** adds each step to the value before, as in PostgreSQL and DuckDB. So once a time of day has moved because the clocks changed, it stays like that.
- **Columns in CSV and JSON where any value has a `Z` or an offset are `TIMESTAMPTZ` now,** and the others in them are local time. Before, they were timestamps in UTC.
- **Parquet columns are `TIMESTAMPTZ` only if the newer logical type says that they're in UTC.** The older converted types should mean that as well, but older programs also wrote local times like that. DuckDB does the same, and also leaves the old format with 96 bits without a zone.
- **A `RANGE` frame of days or months over moments is an error,** unless the zone always has the same offset. Around a change, its start would have to move back, which our loops can't do. A number of hours works.
- **Offsets such as `'+02:00'` or `'UTC+2'` are zones as well,** with a plus for ahead of UTC, as in DuckDB and DataFusion. (Kuba) PostgreSQL reads them the other way around, as in POSIX.
- **Left out:** a time zone from a column.
- **Strings before `AT TIME ZONE` are an error,** as in DuckDB. PostgreSQL takes them as moments, and DataFusion as local times.

**No file of our benchmarks has a column in UTC,** so none of their results change: TPC-H and TPC-DS only have dates, ClickBench has numbers, and the timestamps in `data/bench` are marked as local.

**Tests:** the offsets of all zones are the same as in Python for every ninth day from 1850 to 2060, and for each hour of many years in 24 unusual ones. Every function is compared with DuckDB in nine zones, mostly for moments within hours of a change. That found [five of its bugs](../other_engine_bugs.md#overview), and two of ours. 4,500 random filters around changes run over files with small row groups, and what they should return is worked out for each row without a plan.

**Measured** on the remote machine with 8 cores, next to other jobs, on 2026-12-28. Each file has 5M moments in random order: within a month without a change of the offset, within 2024 with two, and from 1990 to 2023 with 68. Both sessions are in `Europe/Warsaw`. The best of 7 runs, in ms, and DuckDB 2.0.1 from its website:

| | A month | DuckDB | A year | DuckDB | 34 years | DuckDB |
|---|---|---|---|---|---|---|
| Groups by `t::DATE` | 12.8 | 129 | 15.7 | 160 | 13.5 | 142 |
| The same without a time zone | 12.7 | 20 | 10.5 | 21 | 13.6 | 33 |
| Groups by `extract(hour FROM t)` | 15.7 | 107 | 20.7 | 119 | 15.0 | 138 |
| `sum(v)` for each `date_trunc('month', t)` | 21.1 | 254 | 34.1 | 228 | 42.5 | 248 |
| `max(date_trunc('hour', t))` | 12.0 | 205 | 7.6 | 257 | 11.6 | 219 |
| `max(t::VARCHAR)` | 50.9 | 174 | 49.3 | 259 | 56.3 | 209 |
| `max(strftime(t, '%Y-%m-%d %H:%M'))` | 35.9 | 186 | 35.2 | 234 | 43.2 | 230 |
| `max(local::TIMESTAMPTZ)` | 7.4 | 177 | 7.8 | 167 | 6.1 | 193 |
| `max(t AT TIME ZONE 'America/New_York')` | 8.3 | 159 | 6.0 | 138 | 6.0 | 130 |
| `max(t + INTERVAL '1 day')` | 8.3 | 197 | 6.8 | 192 | 8.7 | 172 |
| `sum(date_diff('day', t, ...))` | 9.2 | 1304 | 5.9 | 901 | 7.1 | 1078 |

- **A time zone hardly costs anything,** whether there's no change, a few or many. The times go up and down more because of the other jobs than because of the zone.
- **DuckDB calls a library for each value,** and gets 4 to 8 times slower with a time zone for groups by the day or the hour. That `date_diff` is so slow there [is known](https://github.com/duckdb/duckdb/issues/30567).
- **Reading from CSV** isn't in the table: 2M local times that have to be converted take 39 ms, the same as a `TIMESTAMP` 34 ms, and ones with a `Z` 38 ms. DuckDB needs 319, 183 and 179 ms.
- **Printing is the slowest,** because the offset is one of several texts, which has to be looked up and copied.

## Reading and writing formats

**How it works:**

- **Both kinds of formats become the same list of parts** while planning: fixed texts, numbers with their digits, names, and offsets. `YYYY-MM-DD` and `%Y-%m-%d` are the same list, so everything after that exists only once.
- **Writing** is one text put together from its parts, as for `strftime` before.
- **Reading is a kernel for exactly this format.** It assumes at first that every number has all of its digits. Then every part is at a known place, so that vectors can check up to 16 characters at once and make numbers of their digits, without going from part to part.
- **If a text doesn't fit, it's read again part by part,** with one digit or two. For that, there's a bit for each character that says whether it's a digit. What still doesn't fit goes to a simple version in Rust, which knows all rules and writes the errors.
- **The kernel learns which way works.** After a text that needed the second way, one text skips the first one. If the next try fails as well, it's two, then four, and up to 128. So `3/5/2024` only costs one of the two ways, and a single such date among thousands of others changes nothing.
- **Names of months and days** are found with a single lookup: their first three letters times a constant are the place in a small table, and the other letters are compared with what's there.
- **Weeks, names of time zones, and formats of more than 40 bytes** have no kernel, and always go to the simple version.

**What was decided on the way:**

- **`strptime` is the one of DuckDB,** with its defaults, `try_strptime`, and lists of formats, of which the first one that fits counts. On top of that, it reads `Z` as an offset, and `%F`, `%D` and `%R`.
- **`to_date` and `to_timestamp` take the formats of PostgreSQL or of C,** depending on whether there's a `%`, which is what DataFusion has. The same goes for `to_char`.
- **A text has to fit as a whole.** PostgreSQL's `to_date('2024-03-05 extra', 'YYYY-MM-DD')` ignores the rest, and a day that's missing is the first one.
- **`YYYY-MM-DDTHH24:MI` is what it looks like.** PostgreSQL reads `DDTH` as the day with an ending, and prints `2024-03-05THH24:06`.
- **An offset in a text is ignored if the type has no time zone.** So `'2024-07-01 12:00+02'::TIMESTAMP` is 12:00 now, as in PostgreSQL and DuckDB. Until now, it was 10:00. Only in CSV and JSON files, it's an error, because it would get lost without anybody noticing if there was none in the sample.
- **Left out:** formats that aren't constants, abbreviations such as `CEST` (`TZ`), Roman numerals (`RM`), `BC` and `AD`, `Y,YYY`, `IDDD`, `FX` and `TM`, and `to_char` for intervals and numbers. All of them are errors.

**Tests:** 600 random formats with random moments, written in several ways and with mistakes in them. The kernel, the same code in an interpreter and the simple version have to agree, and return what was written. Whole queries are compared with DuckDB. That found one [bug there](../other_engine_bugs.md#strptime-ignores-the-weekday-next-to-a-week).

**Measured** on the remote machine with 8 cores, next to many other jobs, on 2026-12-28. The file has 5M rows and no dictionaries, and each query is the `max` of what's read. The best of several runs, in ms of CPU time, because the time on the clock depended too much on the other jobs. DuckDB is 2.0.1 from its website:

| Texts such as | First version | Now | DuckDB |
|---|---|---|---|
| Only `max(length(text))` | 53 | 57 | 140 |
| `2024-03-05 16:06:07` | 131 | 98 | 320 |
| The same with `::TIMESTAMP` | 107 | 111 | 274 |
| `05.03.2024` | 70 | 63 | 237 |
| `3/5/2024` | 126 | 105 | 265 |
| `05 Mar 2024` | 69 | 64 | 343 |
| `05/Mar/2024:16:06:07 +0000` | 167 | 130 | 460 |
| `20240305` | 58 | 56 | 223 |
| `3/5/2024 4:06 PM` | 226 | 163 | 387 |
| `3/5/2024` with two formats, of which the second one fits | 176 | 156 | 2442 |

- **The first version** read one part after the other in both ways, with a load and a comparison for each digit. Vectors and the bits for digits take a third to a half off what's left after reading the texts themselves.
- **A format is as fast as a cast now,** or faster, because it doesn't have to find out whether there's a fraction or a `Z`.
- **DuckDB's lists of formats** are slow if the first one often doesn't fit, probably because it makes an error message each time.
- **With a dictionary,** which most files have for dates, each text is only read once, and all of these take about 10 ms of CPU time. DuckDB needs 150 to 270.

## Times of a day

**How it works:** `TIME` is a number of microseconds since midnight, with 64 bits, from 0 to 24:00. So comparing, grouping, sorting and joining needed nothing new.

- **From a timestamp,** it's what's left after the days, in local time if there's a zone. **With an interval,** it's a sum that goes around midnight, and days and months only matter if they're null. **Next to a date or a timestamp,** it's an interval itself.
- **Parquet files** have it with 32 bits and milliseconds, or with 64 bits and microseconds or nanoseconds. The first ones are widened while they're read. The unit is changed at the end, as for timestamps, so that all encodings work the same.
- **In CSV and JSON files,** the kernel for the time of a timestamp also reads it alone.

**What was decided on the way:**

- **`10:20` without seconds stays text in files,** because it could also be minutes and seconds, or the result of a game. DuckDB makes it a `TIME`.
- **A value with a date or an offset in a `TIME` column of a file is an error,** for the same reason as an offset in a `TIMESTAMP` column. The cast `'2024-03-05 10:20+02'::TIME` works, and returns 10:20.
- **`TIME - TIME`, `strftime`, `to_char` and `date_trunc` work,** which DuckDB doesn't have. An average is a `TIME`, as in DuckDB.
- **`current_time` has no time zone,** because there's no `TIMETZ`.

**Measured** like the formats above, with 5M timestamps in random order, or 2M rows for CSV, in ms:

| | Ours | DuckDB | CPU time, ours | DuckDB |
|---|---|---|---|---|
| `max(t::TIME)` | 5.1 | 17 | 11 | 47 |
| `count(*)` with `t::TIME BETWEEN '09:30' AND '17:00'` | 3.9 | 14 | 12 | 44 |
| Groups by `extract(hour FROM t::TIME)` | 9.1 | 27 | 27 | 74 |
| `max(t::TIME + INTERVAL '90 minutes')` | 6.8 | 22 | 15 | 52 |
| `max(t::TIME::VARCHAR)` | 22.5 | 59 | 62 | 183 |
| `max(text::TIME)` | 36.1 | 68 | 95 | 233 |
| `max(time)` from CSV | 15.2 | 54 | 26 | 115 |

**Dates after 9999 and before the year 1** can be read now as we print them, such as `10000-02-29` and `0044-03-15 (BC)`, up to the ends of what fits. PostgreSQL's `BC` works for dates as well.

## Intervals with parts

**Goal:** an interval keeps what it was written with, as in all others. `INTERVAL '26 hours'` is 26 hours, `INTERVAL '1 month'` can be a column, and `age(a, b)` as well. (Kuba, 2026-12-28)

**What others do:** PostgreSQL and DuckDB store 16 bytes for each interval: months, days and microseconds. Comparing, grouping and sorting go by the length, where a month has 30 days and a day 24 hours. Everything else goes by the parts, so `INTERVAL '1 day 20:00' * 2` is `2 days 40:00:00`. DataFusion has the same three parts, but a month is never the same as 30 days there.

**Where we go further:** most intervals need only a single number, so they get only that. While planning, all three parts are expressions already, and parts that are always 0 take nothing. That says which of four kinds a value has:

| Kind | Stored as | Examples |
|---|---|---|
| **Days** | One number, the length. Whole days in it are days, and the rest is time | `t - u`, `n * INTERVAL '1 day'`, `INTERVAL '1 day 02:00'` |
| **Passed** | The same, but it's added as time that really passes | The difference of two timestamps with a time zone |
| **Time** | One number, and all of it is time | `n * INTERVAL '1 hour'`, `INTERVAL '26 hours'`, `t::TIME::INTERVAL` |
| **Parts** | 16 bytes, like a short text | `age(a, b)`, `INTERVAL '1 month'`, `t - u + INTERVAL '26 hours'` |

- **Differences between timestamps stay as fast as they are.** Nothing changes for their sums, averages, groups and sorts, because their number is their length.
- **The kind is a part of the type,** so it's always known while planning, and nothing looks at it while a query runs.
- **`t + (u - t)` is `u`,** also with a time zone where clocks change in between. That's what the kind **Passed** is for. In PostgreSQL, it can be an hour off, because the difference is split into days and time, and the days are added as local ones. (Agreed with the main agent.)
- **If kinds meet,** as in `CASE`, `UNION`, lists or recursion, the result has parts. A constant takes the kind of the others if it fits there.

**How parts are stored:** like a text, in the order of their length:

```text
8 bytes: the length in microseconds, with the most significant byte first and the sign flipped
2 bytes: days, 2 bytes: months                       12 bytes, which fit into a text without other memory
4 bytes: days, 4 bytes: months                       16 bytes, only if 2 aren't enough for one of them
```

- **The microseconds are what's left:** the length minus the days and months.
- **Comparing the bytes compares the length,** so `max`, `greatest`, windows and quantiles work as for text.
- **The length alone is a single load,** which is what groups, joins, `DISTINCT` and `ORDER BY` use.

**Why like a text, and not as hidden columns:** a value goes through joins, sorts, windows, lists, unions, recursion and results. All of these already know texts, and none of them has to change. With three hidden columns, each of these places in the front end would have to know that one column is several, although hardly any query stores such intervals. It's no first step for `STRUCT`, but it doesn't get in its way either: a struct can have any number of fields of any type, also texts and lists, so it needs its own design. What it can reuse from here is that expressions are only put together where a value is stored.

**What goes by the length, and what by the parts:**

- **By the length:** all comparisons, `IN`, joins, `GROUP BY`, `DISTINCT`, `UNION`, `PARTITION BY`, `ORDER BY`, `count(DISTINCT ...)`. If a group has several that look different, it shows one of them, and always the same one.
- **By the parts:** printing, `extract`, `date_trunc`, `+`, `-`, `*`, `/`, `sum` and `avg`. Multiplying and dividing with a fraction moves what's left of a month to its days, and what's left of a day to its time, with PostgreSQL's rounding.
- **`t + i`** adds months, then days, then time. With a time zone, months and days are local ones, also if `i` is a column. For a number of kind **Time**, it's a plain sum.

**What we do differently:**

- **`sum(t - u)` stays a single number,** so it's `3 days 06:00:00`, and `2 days 30:00:00` in PostgreSQL. DuckDB has no sum of intervals. The two are equal, and with parts, each row would take two divisions.
- **Averages are exact** until the last step: the sums of the parts are divided as whole numbers, and only the microseconds are rounded. PostgreSQL also rounds the days that are left of a month, so its averages can be a few hundredths of a second off. DuckDB's are right to a few microseconds.

**Steps:**

1. The kinds, and printing them. The kernels that put parts together and take them apart, with random tests.
2. Comparing, sorting, groups, `DISTINCT` and sets.
3. Calculating, aggregates, `t + i`.
4. Parquet's own `INTERVAL`, which DuckDB reads as well, if it's little work.

**What was changed on the way:**

- **A calculated interval also knows its length,** if that takes less than adding up its parts. So `t - u + INTERVAL '1 hour' > INTERVAL '3 days'` still compares `t` with a constant if `u` is one, and skips row groups.
- **A difference divided by a whole number stays a difference.** What's left of the days and the time are less than a day together, so that's the same as going by the parts, apart from the last microsecond.
- **The text of an interval with parts has a kernel of its own.** As a concatenation of all parts, the expression grew so large that planning took 400 ms.
- **A group with equal intervals shows the smallest one by its bytes,** instead of the first one. That needs no order of the rows.

**Measured,** as CPU time in ms for 5M timestamps `l` in a Parquet file, where `d` is `l - TIMESTAMP '2024-05-05'`, next to other jobs:

| | Before | Now | DuckDB |
|---|---|---|---|
| `avg(d)` | 6.2 | 6.1 | 67 |
| `max(d)` | 6.1 | 6.2 | 62 |
| `sum(d), avg(d)` for 1,000 groups | 18.6 | 18.6 | - |
| Groups by a difference of hours | 27 | 28 | 132 |
| `SELECT DISTINCT d` | 81 | 84 | 358 |
| The first 10 by `d` | 8.5 | 8.0 | 99 |
| `row_number()` by `d` | 17 | 16 | 151 |
| `count(*)` where `d > INTERVAL '100 days'` | 6.3 | 6.3 | 90 |
| `max(d / 2)` | 10.7 | 10.0 | 163 |
| `max(d * 2)`, which has parts now | 9.5 | 27 | 134 |
| `max(d + INTERVAL '1 hour')`, the same | 7.7 | 27 | 131 |
| `sum(extract(month FROM age(l, ...)))` | 43 | 46 | 232 |
| `max(age(l, ...))` | - | 112 | 210 |
| `avg(age(l, ...))` | - | 91 | 217 |
| Groups by `age` of a date | - | 146 | 244 |
| `max(age(l, ...)::VARCHAR)` | - | 307 | 468 |
| `max(l + i)`, where `i` is stored with parts | - | 259 | 315 |

**Left out,** as errors: comparing or grouping lists of kind **Parts**, `UNION` without `ALL` in a recursion with them, and `mode`, `sum(DISTINCT ...)` and `array_agg(DISTINCT ...)`. They'd compare bytes, so 24 hours and 1 day wouldn't be the same. Parquet's own `INTERVAL` as well: its columns need a decoder that turns 12 bytes with a fixed length into these texts, and hardly any file has one.

**Tests:** every operation above against DuckDB with random intervals, as constants, as columns of a subquery that's stored, and through `CASE`, `UNION`, joins, windows, lists and recursion. `sum` against a simple version, because only PostgreSQL has it. The speed of differences before and after.

## Draft of the research note

This becomes `docs/research/20261228-dates-and-times.md` in the clean-up. What it says about intervals changes until then.

How dates, intervals, time zones and formats work in here, why, and what we measured. What each engine returns is in the [note on semantics](../sql-semantics.md#dates-and-timestamps), and its bugs are in [Bugs in other engines](../other_engine_bugs.md).

All measurements are from the remote machine with 8 cores (Graviton5), next to many other jobs, on 2026-12-28. DuckDB is 2.0.1 from its website. The scripts weren't kept.

### How values are stored

- **Nearly all of them are a single number:** a date is a number of days with 32 bits, and everything else has 64 bits: microseconds or nanoseconds since 1970, microseconds since midnight for `TIME`, and microseconds for most intervals. So groups, sorts, joins and sums need nothing new.
- **While planning, an interval has three parts:** months, days and microseconds, each of which can be calculated. `d + n * INTERVAL '1 month'` adds `n` months to a date, and nothing is stored for the interval.
- **When it's stored, its type says which parts it can have.** PostgreSQL and DuckDB store 16 bytes for each one, and compare three parts. In ours, a difference of timestamps, a number of days and a number of hours are one number each, so that sums, groups and sorts are as fast as for any other number. Only the others have all parts, such as `age(a, b)` or `INTERVAL '1 month'`. They're stored like a text of 12 or 16 bytes that starts with the length, so whatever can move and sort texts can do the same with them.
- **What goes by the length:** comparing, joining, grouping and sorting. A month has 30 days there, and a day 24 hours, as in PostgreSQL and DuckDB.
- **`t + (u - t)` is `u`,** also if clocks change in between. For that, a difference of two moments has a type of its own, which is printed with days, but added as time that passes.
- **The types with a time zone contain the zone of the session.** So parsing, printing and casts need nothing else, and constants are calculated while planning.

### Functions of dates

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

### Time zones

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

### Reading formats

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

### Times of a day

The numbers are in [Times of a day](#times-of-a-day) above.

### What isn't there

- **Comparing lists of intervals that have several parts,** `UNION` without `ALL` in a recursion with them, and `mode`, `sum(DISTINCT ...)` and `array_agg(DISTINCT ...)` of them. These would have to see that 24 hours and 1 day are the same.
- **Reading Parquet's own `INTERVAL`,** which has months, days and milliseconds. Hardly any file has one.
- **`to_char` for numbers and intervals,** and in its formats: `TZ` for abbreviations such as `CEST`, `RM` for Roman numerals, `BC` and `AD`, `Y,YYY`, `IDDD`, `IYY`, `FX` and `TM`.
- **Formats and time zones from a column.**
- **`RANGE` frames of days or months over moments,** unless the zone always has the same offset. Around a change, the start of the frame would have to move back, which our loops can't do. A number of hours works.
- **`TIMETZ`,** and `TIME` with fewer digits, such as `TIME(3)`.
- **Not tried:** keeping the date part of `strftime` for rows of the same day. That would only help if rows are in the order of time.
