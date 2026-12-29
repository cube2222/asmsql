# Choices to review

**Goal:** Kuba is mostly hands-off while steps 2 to 13 of the [action plan](../current_status.md) are built. This lists what Claude chose in the meantime, where Kuba would normally have been asked. Each entry says what was chosen, why, and what else was possible.

What Kuba decides moves to [clarifications.md](../clarifications.md), and what Kuba has seen and is fine with, to the [last section](../clarifications.md#choices-that-kuba-doesnt-oppose) there, as a short line. This file is deleted at the end.

## New

- **`time_bucket(INTERVAL '6 hours', t, 'Europe/Warsaw')` starts at 00:00 and 06:00, also in summer.** In DuckDB, it's 01:00 and 07:00 in summer, because it counts the hours from a day in winter. Without a zone, buckets start in UTC, as in the others, and so does a start that's given, such as `time_bucket(INTERVAL '1 day', t, <start>)`.
- **For steps back in time, days come before hours.** So in a series with `INTERVAL '-1 day -7 hours'` and a time zone, the day is subtracted first, as in PostgreSQL. DuckDB subtracts the hours first.
- **A list of days with a time zone that depends on the row is an error,** such as `SELECT range(m, m + INTERVAL '2 days', INTERVAL '1 day')`. In `FROM` and `unnest`, it works.
- **The sum of differences between timestamps is a single number,** so two times 1 day and 15 hours are `3 days 06:00:00`. PostgreSQL adds days and hours separately, and returns `2 days 30:00:00`. Both are equally long, and DuckDB can't sum intervals. That keeps such sums as fast as those of numbers.
- **Joins with two inequalities got slower if nearly all pairs match:** 414 instead of 234 ms of CPU time for 250M pairs, where DuckDB takes 2,387. All others that we measured got faster, by 1.5 to 640 times. Avoiding this would cost all of them something.
- **They also take more memory while the table is built:** 695 instead of 570 MB for 5M sessions.
- **Small integer types become larger ones,** so `1::UINTEGER - 2::UINTEGER` is -1. In DuckDB it's an error, and in DataFusion 4294967295. `DESCRIBE` shows the larger type. Only `UBIGINT` is a type of its own. ([Design](unsigned-integers.md), not built yet)
- **A query whose decimals don't fit in 64 bits may run a second time.** If the statistics say that a sum can get that large, it has 128 bits from the start, as in TPC-H Q1. But a join can return more rows than expected, and then it only shows at the end. That's rare, and such a query takes about twice as long.
- **Calculations with such large totals are plain Rust for now,** such as dividing two of them. The sums themselves are generated code. With a few rows, nobody notices, and with many it would be slow. Generated code for that comes in a later step.
- **Averages of intervals are exact.** PostgreSQL also rounds the days that are left of a month, so its averages can be a few hundredths of a second off.
- **If a group has several equal intervals, such as 24 hours and 1 day,** any of them can be shown. The others show the first one.
- **Intervals above 292,000 years are an error,** such as `INTERVAL '100000000 months'`. All three others can do that, so by your rule we should as well. It comes with the search for such differences after step 11, unless you want it earlier.
- **A few things don't work yet for intervals with several parts,** such as `1 month 2 hours`: `mode`, `sum(DISTINCT ...)`, `array_agg(DISTINCT ...)`, comparing lists of them, and `UNION` without `ALL` in a recursion. They're clear errors.
- **An `ASOF JOIN` by null has no matches,** instead of being an error.
- **`GROUP BY` with a `LIMIT` and no order returns the groups with the smallest keys,** and they come sorted. That's up to a limit of 10,000, and if one of the keys is a number, a date or the like. Otherwise, it's any groups, as before.
- **A sum that's too large in a group outside of the `LIMIT` may be an error or not,** depending on whether its rows were skipped.
- **Texts are compared byte by byte in an `ASOF JOIN` as well,** so `9:00` comes after `10:00`. By JSON, a list or a very large decimal, such a join is an error.
- **Casting a `TIME_NS` to `TIME` cuts the last digits off,** as for our timestamps. DuckDB rounds.
- **A date or timestamp plus a `TIME_NS` is a `TIMESTAMP_NS`,** so it's an error before 1677 and after 2262. The difference of two `TIME_NS` only has microseconds, because it's an interval.

## Waiting for Kuba

Nothing yet.
