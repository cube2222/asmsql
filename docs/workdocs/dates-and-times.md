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
- **An interval with months can't be stored,** because months have different lengths. `SELECT INTERVAL '1' MONTH` or `age(...)` as a column of a result is an error at first.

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

**State:** steps 1 and 2 are built. (2026-12-28) Next is step 3.

## What was changed on the way

- **`date_diff` of weeks counts Mondays,** and DuckDB counts how often seven days are over. That's [a bug that came back](../other_engine_bugs.md#date_diff-doesnt-count-the-starts-of-weeks): its developers fixed it in 2022, so that Mondays count.
- **Intervals as values print their days and hours again,** so `INTERVAL '26 hours'` is `1 day 02:00:00`, and has 2 hours for `extract`. All three others keep the 26. That follows from storing a single number. Keeping the parts of constants would be possible, but then the same interval would be different after a subquery.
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

## Step 3, in more detail

- **A zone is a list of moments where its offset changes,** from the file, and for later years from the rule at its end. That repeats every 400 years, because these are exactly 20,871 weeks.
- **From UTC to local time** adds the offset after the last change before a moment. **The other way around** is the same with other moments: a change at `T` to the offset `o` counts from the local time `T + o` on. That's the first of two times if one is skipped, and the second one if there are two, as in PostgreSQL.
- **With few changes within the bounds of a value,** the offset is a constant or a `CASE`, which SIMD loops can calculate. **Otherwise, it's a lookup:** the bounds are split into parts that are so short that each has at most one change.
- **For filters,** each stretch with the same offset has its own condition. Usually they are the same as a single one about the column. If not, which is only possible within hours of a change, both the closest single one and the exact condition stay.


**What others do with time zones,** tried on 2026-12-28 with the zone set to `Europe/Warsaw`:

| | PostgreSQL | DuckDB | Ours, as planned |
|---|---|---|---|
| Printing one | `2024-07-01 14:00:00+02`, before 1880 with `+01:24` | The same | The same |
| Without a zone in the text | In the zone of the session | The same | The same |
| `'2024-07-01 12:00 America/New_York'::TIMESTAMPTZ` | Works | Works | Works |
| Next to a `TIMESTAMP`, a `DATE` or in `UNION` | Both have a zone | The same | The same |
| Plus a day over the start of summer time | Same local time | The same | The same |
| Plus 24 hours, or an interval that was stored | An hour later | The same | The same |
| `date_diff('day', ...)`, `date_trunc`, `extract` | Local time | Local time | Local time |
| `time_bucket(INTERVAL '1 day', ...)` | - | Days in UTC | Local time, as for `date_trunc`. To be decided |
| Names of zones | Any case | Any case | Any case |
| `'+02:00'`, `'UTC+2'` as a zone | West of UTC | Error, east of UTC | Error |
| A zone from a column | Works | Works | Error at first |
| `DATE ... AT TIME ZONE` | Local time of midnight in the zone of the session | UTC time of midnight there | Like DuckDB |
| `%Z` in `strftime` | `CEST` with `to_char` | `Europe/Warsaw` | Like DuckDB |

**No file of our benchmarks has a column in UTC,** so none of their results change: TPC-H and TPC-DS only have dates, ClickBench has numbers, and the timestamps in `data/bench` are marked as local.
