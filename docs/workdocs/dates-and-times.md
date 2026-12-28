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

- **`date_diff` of weeks counts Mondays,** and DuckDB counts how often seven days are over. That's an exception there, as all other parts count when a new one starts, and `date_sub('week', ...)` has the same result already.
- **Intervals as values print their days and hours again,** so `INTERVAL '26 hours'` is `1 day 02:00:00`, and has 2 hours for `extract`. All three others keep the 26. That follows from storing a single number. Keeping the parts of constants would be possible, but then the same interval would be different after a subquery.
- **Everything about months goes through two functions:** from a date to the number of its month, and back to the first day. With these, `date_diff`, `date_sub`, `age`, `make_date`, `last_day` and `date + n * INTERVAL '1 month'` are plain arithmetic, with the usual bounds and checks.
- **Constants move to the other side of a comparison for dates and intervals, too,** as they did for numbers. So `t - INTERVAL '1 day' > now()` skips row groups, and it can't fail anymore if `t` is far away.
- **A `CASE` that picks constants by a number is a lookup now.** Names of days and months are such ones. And groups by such a name are groups by its number.

## Step 3, in more detail

- **A zone is a list of moments where its offset changes,** from the file, and for later years from the rule at its end. That repeats every 400 years, because these are exactly 20,871 weeks.
- **From UTC to local time** adds the offset after the last change before a moment. **The other way around** is the same with other moments: a change at `T` to the offset `o` counts from the local time `T + o` on. That's the first of two times if one is skipped, and the second one if there are two, as in PostgreSQL.
- **With few changes within the bounds of a value,** the offset is a constant or a `CASE`, which SIMD loops can calculate. **Otherwise, it's a lookup:** the bounds are split into parts that are so short that each has at most one change.
- **For filters,** each stretch with the same offset has its own condition. Usually they are the same as a single one about the column. If not, which is only possible within hours of a change, both the closest single one and the exact condition stay.

