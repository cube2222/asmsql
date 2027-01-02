# Bugs in other engines

Bugs that we came across in other engines and libraries while testing ours.

- **What belongs here:** wrong results, crashes, and errors where a valid query should work.
- **What doesn't:** where engines simply made another choice. That's in the [note on semantics](sql-semantics.md).
- **Versions:** DuckDB 2.0.1 and DataFusion 56.0.0, unless an entry says something else. All examples were run again on 2026-12-28, and all of them still go wrong. What PostgreSQL returns is from version 18.7.
- **We haven't reported any of them.** The issues below are from others, with their state on 2026-12-28.

**A new entry** gets a line in the overview, and a section with these parts:

- **The example:** as short as possible, and complete, so that it can be pasted into a new shell. Comments say what it returns, and what would be right.
- **Right:** why that's the right result, if it isn't obvious, and what others return.
- **When:** what it takes, what avoids it, and what probably causes it.
- **Found:** the date, how, and the version if it's another one than above.
- **Issue:** a link, whether it's open, and which version has the fix. Search by the error message, the function and the symptom, also in closed issues. If there's nothing, write "none found", with the date.

## Overview

| Bug | Engine | What happens | Issue |
|---|---|---|---|
| [`date_trunc` of a date in a comparison](#comparing-a-date-with-date_trunc-leaves-out-rows) | DuckDB | Rows are missing | [Fixed](https://github.com/duckdb/duckdb/issues/28527), after 2.0.1 |
| [`extract` from nanoseconds in a condition](#comparing-the-year-of-a-timestamp-with-nanoseconds-is-always-true) | DuckDB | Too many rows, or none | [Fixed](https://github.com/duckdb/duckdb/pull/29079), after 2.0.1 |
| [Subquery in the condition of an outer join](#a-subquery-in-the-condition-of-an-outer-join-breaks-the-next-join) | DuckDB | Wrong values, or an internal error | [Fixed](https://github.com/duckdb/duckdb/issues/27717), after 2.0.1 |
| [`SEMI JOIN` by a range](#nulls-get-lost-in-a-semi-join-by-a-range) | DuckDB | Other values where something is null | [Fixed](https://github.com/duckdb/duckdb/pull/29769), after 2.0.1 |
| [`NaN` in Parquet files from PyArrow](#nan-in-parquet-files-from-pyarrow) | Both | Wrong rows, wrong `max` | Open: [DuckDB](https://github.com/duckdb/duckdb/issues/25521), [DataFusion](https://github.com/apache/datafusion/issues/15812) |
| [`ASOF RIGHT JOIN` and `ASOF FULL JOIN`](#asof-right-join-loses-rows-or-never-ends) | DuckDB | Rows are missing, or it never ends | [Fixed](https://github.com/duckdb/duckdb/pull/29769), after 2.0.1 |
| [`LIMIT` with the same grouping twice](#limit-is-ignored-if-there-are-more-groups-than-rows) | DuckDB | Too many rows | None found |
| [Texts in PostgreSQL with another order](#conditions-and-aggregates-of-texts-go-by-the-order-in-postgresql) | DuckDB | Wrong rows, wrong `max` | None found |
| [`INTERSECT ALL` and `EXCEPT ALL`](#intersect-all-and-except-all-ignore-how-often-a-row-occurs) | DataFusion | Too many or too few rows | Open: [1](https://github.com/apache/datafusion/issues/12955), [2](https://github.com/apache/datafusion/issues/12956) |
| [Sums of floats in sliding frames](#sums-of-floats-in-sliding-frames-lose-rows) | DataFusion | Wrong sums | [Related](https://github.com/apache/datafusion/issues/26222), open |
| [`ROLLUP (1)`](#a-position-in-rollup-isnt-understood) | DataFusion | Wrong value, or an error | None found |
| [`date_trunc` of nanoseconds](#date_trunc-can-return-a-later-time) | DuckDB | A time that's too late | [Open](https://github.com/duckdb/duckdb/issues/29569) |
| [`date_trunc` of an hour that comes twice](#date_trunc-of-an-hour-thats-there-twice) | DuckDB | A time that's too late | [Open](https://github.com/duckdb/duckdb/issues/30325) |
| [Moments `IN` local times](#a-moment-in-a-subquery-with-local-times-ignores-the-time-zone) | DuckDB | Wrong matches | None found |
| [Moments with nanoseconds next to dates](#moments-with-nanoseconds-ignore-the-time-zone-next-to-dates) | DuckDB | Wrong rows | [Open](https://github.com/duckdb/duckdb/issues/30323) |
| [`date_diff` from a day without a midnight](#date_diff-is-one-too-small-if-a-day-had-no-midnight) | DuckDB | One too few | None found |
| [`date_sub` of moments](#date_sub-of-moments-ignores-microseconds) | DuckDB | Off by one | None found |
| [`to_timestamp` with a time zone](#to_timestamp-of-a-whole-number-is-off-by-the-time-zone) | DataFusion | Hours too early | None found |
| [`date_diff` of weeks](#date_diff-doesnt-count-the-starts-of-weeks) | DuckDB | One week too few | [Fixed](https://github.com/duckdb/duckdb/issues/4635) in 2022, but it's back |
| [Times with nanoseconds in a condition](#comparing-a-time-with-nanoseconds-goes-by-wrong-statistics) | DuckDB | Rows are missing, or an error | None found |
| [`greatest` and `least` of intervals](#greatest-and-least-dont-go-by-the-length-of-intervals) | DuckDB | The wrong one | [Open](https://github.com/duckdb/duckdb/issues/30326) |
| [Weekdays next to a week in `strptime`](#strptime-ignores-the-weekday-next-to-a-week) | DuckDB | Another day of the week | None found |
| [`round` of a large float](#round-changes-a-number-thats-already-rounded) | Both | Last digit wrong | [Related](https://github.com/duckdb/duckdb/issues/29811), open |
| [`round` with negative digits](#round-with-a-negative-number-of-digits-is-wrong-for-large-floats) | Both | Last digit wrong | None found |
| [`COPY` to the output of the process](#copy-to-the-output-removes-what-was-written-before) | DuckDB | Earlier lines are lost | [Related](https://github.com/duckdb/duckdb/issues/2296) |
| [`json_merge_patch` of an array or a number](#json_merge_patch-keeps-nulls-if-the-first-value-isnt-an-object) | DuckDB | Nulls stay | [Fixed](https://github.com/duckdb/duckdb/issues/29550), after 2.0.1 |
| [`uuid_extract_version` of an unusual UUID](#uuid_extract_version-is-wrong-from-10-on) | DuckDB | Another number | [Fixed](https://github.com/duckdb/duckdb/issues/29571), after 2.0.1 |
| [Very long conditions](#very-long-conditions-end-the-process) | DataFusion | The process ends | [Open](https://github.com/apache/datafusion/issues/22936) |
| [Aggregate that isn't used](#an-aggregate-that-isnt-used-can-cause-an-internal-error) | DuckDB | Internal error | None found |
| [`\B` in regular expressions](#b-in-regular-expressions-causes-an-internal-error) | DuckDB | Internal error | [In RE2](https://github.com/google/re2/issues/677), open |
| [`= ANY(list)`](#-anylist-needs-memory-for-the-square-of-the-length) | DuckDB | Runs out of memory | None found |
| [Parquet files with wide differences](#parquet-files-with-differences-that-are-too-wide) | DuckDB | Others can't read the file | [Fixed](https://github.com/duckdb/duckdb/issues/27454), after 2.0.1 |
| [Subquery within an aggregate](#a-subquery-within-an-aggregate-doesnt-find-the-table-around-it) | DuckDB | Error | None found |
| [Windows close to the largest number](#windows-fail-close-to-the-largest-bigint) | DuckDB | Error | None found |
| [Nanoseconds and a date that's far away](#comparing-nanoseconds-with-a-date-thats-far-away-fails) | Both | Error | None found for DuckDB, [related](https://github.com/apache/datafusion/issues/27995) for DataFusion |
| [Adding a day around a change of the clocks](#adding-a-day-fails-if-that-time-is-skipped-or-comes-twice) | DataFusion | Error | None found |

## Wrong results

### Comparing a date with `date_trunc` leaves out rows

DuckDB:

```sql
SELECT count(*) FROM (VALUES (DATE '1994-02-03')) t(d) WHERE date_trunc('hour', d) <= DATE '1994-02-03';
-- 0, but should be 1
```

- **When:** the first argument is `hour` or shorter, and `d` is a date. With `day` and longer ones, it's right. The condition is rewritten to one about `d` alone, and the hour in it is lost, because it's cast to a date.
- **Found:** 2026-12-24, by a random query in our tests.
- **Issue:** [#28527](https://github.com/duckdb/duckdb/issues/28527), closed. The [fix](https://github.com/duckdb/duckdb/pull/29078) is from 2026-11-19 and marked for 2.0, but 2.0.1 doesn't have it yet.

### Comparing the year of a timestamp with nanoseconds is always true

DuckDB:

```sql
CREATE TABLE t AS SELECT * FROM (VALUES (TIMESTAMP_NS '2019-05-16'), (TIMESTAMP_NS '2020-05-16')) v(n);
SELECT count(*) FROM t WHERE extract(year FROM n) > 2100;  -- 2, but should be 0
SELECT count(*) FROM t WHERE extract(year FROM n) = 2020;  -- 0, but should be 1
```

- **When:** the values come from a table, and there are at least two different ones. `date_part('year', n)` does the same. `year(n)` is right, and so is `extract` in a result. The smallest and largest value of the column are read as microseconds, so they seem to be tens of thousands of years later.
- **Found:** 2026-12-28, by the random tests.
- **Issue:** none of its own, but [#29079](https://github.com/duckdb/duckdb/pull/29079) describes and fixes it. It was merged on 2026-11-19 and is marked for 2.0, but 2.0.1 doesn't have it yet.

### A subquery in the condition of an outer join breaks the next join

DuckDB:

```sql
CREATE TABLE t AS SELECT i::INTEGER AS x FROM range(5) r(i);
SELECT b.x, c.x FROM t a RIGHT JOIN t b ON a.x = (SELECT 3) JOIN t c ON b.x < c.x;
-- 10 rows, but c.x is 3 in all of them. Should be (0, 1), (0, 2), (0, 3), (0, 4), (1, 2) and so on

SELECT count(*) FROM t a LEFT JOIN t b ON a.x IN (SELECT x FROM t) JOIN t c ON a.x > c.x;
-- INTERNAL Error: Vector::Reference used on vector of different type. Should be 50
```

- **When:** another join with an inequality comes after it. With `a.x = c.x`, it works. It also happens with `NOT IN`, `FULL JOIN` and `PRAGMA disable_optimizer`. The result of the subquery is one more column that the next join doesn't expect, so it reads the wrong ones. If the types are the same, the message is about an index instead.
- **After the error,** the database has to be opened again.
- **Found:** 2026-12-28, by our random joins. They only have such a condition in the last join now.
- **Issue:** [#27717](https://github.com/duckdb/duckdb/issues/27717), closed. The fixes are from [2026-11-09](https://github.com/duckdb/duckdb/pull/28260) and [2026-11-19](https://github.com/duckdb/duckdb/pull/29067) and marked for 2.0, but 2.0.1 still has the bug.

### Nulls get lost in a `SEMI JOIN` by a range

DuckDB:

```sql
CREATE TABLE a AS SELECT i AS x FROM range(5) r(i);
CREATE TABLE b AS SELECT i AS x, NULL::INTEGER AS y FROM range(9) r(i);
SELECT b.* FROM b SEMI JOIN a ON b.x BETWEEN a.x AND a.x + 1 AND a.x + b.x <> 3;
-- (5, -2147483648), (4, -2147483648) and so on. All of y should be null
```

- **When:** the condition has two inequalities between the tables, and another part that isn't a comparison of one side with the other. A null in a text can print as a byte that isn't valid UTF-8. `EXISTS`, `ANTI JOIN` and `JOIN` are right.
- **Found:** 2026-12-28, by our random joins. They don't have such a condition for `SEMI JOIN` and `ANTI JOIN` anymore, because the same version can also [lose or add rows](https://github.com/h4nsmuller/duckdb/pull/26) there.
- **Issue:** none, but there's a [description](https://github.com/h4nsmuller/duckdb/pull/25) with the cause. The fix is a part of [#29769](https://github.com/duckdb/duckdb/pull/29769), from 2026-12-04.

### `NaN` in Parquet files from PyArrow

DuckDB and DataFusion:

```bash
uv run --with pyarrow python -c "
import pyarrow as pa, pyarrow.parquet as pq
pq.write_table(pa.table({'x': [1.0, 2.0, 3.0, float('nan')]}), 'nan.parquet')"
for query in "count(*) FROM 'nan.parquet' WHERE x > 100" "count(*) FROM 'nan.parquet' WHERE x < 100" "max(x) FROM 'nan.parquet'"; do
    duckdb -c "SELECT $query"
    datafusion-cli -c "SELECT $query"
done
```

| | DuckDB | DataFusion | Right |
|---|---|---|---|
| `count(*)` with `x > 100` | **0** | **0** | 1, as `NaN` is larger than all other values in both |
| `count(*)` with `x < 100` | **4** | 3 | 3 |
| `max(x)` | **3** | **3** | `NaN` |

- **Right:** what both return once the rows are in a table. Parquet's specification says that readers must expect `NaN` if the file doesn't say how many there are.
- **When:** the footer says that the largest value is 3, and [doesn't mention](research/20261228-file-formats.md#floats-in-the-footer) the `NaN`. PyArrow 27.0.0 writes that.
- **In DuckDB, it's a known choice:** with `SET parquet_can_have_nan = true`, it's right. That's off by default.
- **Ours** does the same for filters, [on purpose](sql-semantics.md#floats), but not for `max`.
- **Found:** 2026-12-24.
- **Issue:** [#25521](https://github.com/duckdb/duckdb/issues/25521) for DuckDB and [#15812](https://github.com/apache/datafusion/issues/15812) for DataFusion, both open.

### `ASOF RIGHT JOIN` loses rows, or never ends

DuckDB:

```sql
SET threads = 1;
SELECT b.k FROM (VALUES (1, 5)) a(k, t) ASOF RIGHT JOIN (VALUES (2, 1), (3, 1)) b(k, t) ON a.k = b.k AND a.t >= b.t;
-- 3, but should be 2 and 3
SELECT b.k FROM (VALUES (90, 81327)) a(k, t) ASOF RIGHT JOIN (VALUES (463, 2)) b(k, t) ON a.k = b.k AND a.t <= b.t;
-- never ends, but should be 463
```

- **Right:** a `RIGHT JOIN` returns every row of the right side at least once.
- **When:** also with `ASOF FULL JOIN`, if some rows on the right have a key that no row on the left has. It depends on the number of threads: with 8, both of these are right. Rows without a match are left out if there's nothing to do for the left side in the same part of the data.
- **Found:** 2026-12-28, by random queries in our tests, which run DuckDB with a single thread.
- **Issue:** none found, but there's a [fix](https://github.com/duckdb/duckdb/pull/29769) with the same description, `fe9ee98`. It was merged into `main` on 2026-12-04.

### `LIMIT` is ignored if there are more groups than rows

DuckDB:

```sql
SELECT x FROM range(3) t(x) GROUP BY GROUPING SETS ((x), (x)) LIMIT 4;  -- 6 rows, but should be 4
```

- **When:** the same grouping is there twice, also as `GROUP BY x, ROLLUP (x)`, and the limit is higher than the number of rows in the table. It probably thinks that there can't be more groups than rows, so that the limit makes no difference. With `SET disabled_optimizers = 'statistics_propagation'`, it's right.
- **Found:** 2026-12-28, by the random tests.
- **Issue:** none found (2026-12-28).

### Conditions and aggregates of texts go by the order in PostgreSQL

PostgreSQL, and then DuckDB with its extension:

```sql
CREATE TABLE words (w text COLLATE "en-US-x-icu");
INSERT INTO words VALUES ('apple'), ('Banana'), ('cherry'), ('Zebra');
```

```sql
ATTACH 'dbname=...' AS pg (TYPE postgres);
SELECT max(w), count(*) FILTER (w < 'a') FROM pg.public.words;  -- Zebra and 0, but should be cherry and 2
```

- **Right:** DuckDB compares texts by their bytes, so all capital letters come first. That's what it returns for the same rows in a table of its own, and with `SET pg_enable_remote_pushdown = false` before `ATTACH`.
- **When:** the extension hands over the whole query to PostgreSQL, and the collation of the column or the database has another order. That also happens with `WHERE w < 'a'` and `min`. Whether it's handed over depends on the rest of the query: with `approx_count_distinct(w)` next to it, the result is `cherry` and 2.
- **Found:** 2026-12-31, while we measured what the extension does.
- **Issue:** none found (2026-12-31). `postgres_fdw` in PostgreSQL has [a similar problem](https://www.postgresql.org/message-id/CACRpqq9Dg0EzcjrzBHzaKJ89OfeGye4Vt7M_oZi8AhLNVB=zaQ@mail.gmail.com) if two servers have different collations.

### `INTERSECT ALL` and `EXCEPT ALL` ignore how often a row occurs

DataFusion:

```sql
SELECT * FROM (VALUES (1), (1)) INTERSECT ALL SELECT * FROM (VALUES (1));  -- 1 twice, but should be once
SELECT * FROM (VALUES (1), (1)) EXCEPT ALL SELECT * FROM (VALUES (1));     -- nothing, but should be 1 once
```

- **Right:** in standard SQL, a row that's in the first query twice and in the second one once is once in both results. PostgreSQL and DuckDB return that.
- **Found:** 2026-12-25.
- **Issue:** [#12955](https://github.com/apache/datafusion/issues/12955) and [#12956](https://github.com/apache/datafusion/issues/12956), both open since 2024. There's an open [pull request](https://github.com/apache/datafusion/pull/28432).

### Sums of floats in sliding frames lose rows

DataFusion:

```sql
SELECT i, sum(x) OVER (ORDER BY i ROWS 1 PRECEDING) AS s
FROM (VALUES (1, 1e16::DOUBLE), (2, 1::DOUBLE), (3, 1::DOUBLE), (4, 1::DOUBLE)) AS t(i, x);
-- the last two are 0, but should be 2
```

- **Right:** 1 + 1 is 2, also in PostgreSQL and DuckDB.
- **When:** a large value was in the frame before. Values that leave the frame are subtracted, and 1e16 + 1 has no room for the 1. After that, all later rows are wrong.
- **Found:** 2026-12-26.
- **Issue:** none found for this (2026-12-28). [#26222](https://github.com/apache/datafusion/issues/26222) is related, and open: it has the same cause, but is about infinity, after which all sums are `NaN`.

### A position in `ROLLUP` isn't understood

DataFusion:

```sql
SELECT 'x' AS a, count(*) AS n FROM (VALUES (1), (2)) AS t(k) GROUP BY ROLLUP (1);
-- x in both rows, but should be null in the one for the total
SELECT k, count(*) AS n FROM (VALUES (1), (2)) AS t(k) GROUP BY ROLLUP (1);
-- Error: Column in SELECT must be in GROUP BY. Should be 1, 2 and null
```

- **Right:** the 1 means the first column of the result, as in `GROUP BY 1`. PostgreSQL and DuckDB do that.
- **When:** also with `CUBE` and `GROUPING SETS`. `EXPLAIN` shows that it groups by the number 1. `GROUP BY 1` works, and so does `ROLLUP (a)`.
- **Found:** 2026-12-25.
- **Issue:** none found (2026-12-28).

### `date_trunc` can return a later time

DuckDB:

```sql
SELECT date_trunc('second', TIMESTAMP_NS '1969-12-31 23:59:59.999999999');
-- 1970-01-01 00:00:00, but should be 1969-12-31 23:59:59
```

- **Right:** the start of a second can't come after it. DataFusion returns that.
- **When:** less than half a microsecond is missing to the next second. The timestamp is rounded to microseconds first.
- **Found:** 2026-12-24.
- **Issue:** [#29569](https://github.com/duckdb/duckdb/issues/29569), open, with an open [pull request](https://github.com/duckdb/duckdb/pull/30928).

### `date_trunc` of an hour that's there twice

DuckDB:

```sql
SET TimeZone = 'Europe/Warsaw';
SELECT date_trunc('hour', TIMESTAMPTZ '2024-10-27 02:30:00+02');
-- 2024-10-27 02:00:00+01, but should be 2024-10-27 02:00:00+02
```

- **Right:** the start of an hour can't come after it. PostgreSQL and DataFusion return that.
- **When:** clocks were set back, so an hour is there twice, and the moment is in the first one. `date_trunc('minute', ...)` and `time_bucket(INTERVAL '1 hour', ...)` are right. `date_diff('hour', ...)` counts such starts, so it's wrong as well.
- **Found:** 2026-12-28, while writing our own.
- **Issue:** [#30325](https://github.com/duckdb/duckdb/issues/30325), open since 2026-12-14.

### A moment `IN` a subquery with local times ignores the time zone

DuckDB:

```sql
SET TimeZone = 'Europe/Warsaw';
SELECT count(*) FROM (VALUES (TIMESTAMPTZ '2024-07-01 12:00:00+02')) a(t)
WHERE t IN (SELECT l FROM (VALUES (TIMESTAMP '2024-07-01 12:00:00')) b(l));
-- 0, but should be 1
```

- **Right:** `t = l` is true for these two in DuckDB as well, and PostgreSQL returns 1.
- **When:** the subquery has a `TIMESTAMP`, which is taken for one in UTC. A join with `t = l` is right, and so is `IN (SELECT l::TIMESTAMPTZ ...)`.
- **Found:** 2026-12-28, by our tests of time zones.
- **Issue:** none found, on 2026-12-28.

### Moments with nanoseconds ignore the time zone next to dates

DuckDB:

```sql
SET TimeZone = 'Europe/Warsaw';
SELECT TIMESTAMPTZ_NS '2024-04-01 00:00:00+02' = DATE '2024-04-01';
-- false, but should be true
```

- **Right:** it's true for a `TIMESTAMPTZ`, which goes by the local time.
- **When:** a `TIMESTAMPTZ_NS` is compared with a date or a `TIMESTAMP`. These are taken for ones in UTC, as in a cast. So filters over files from pandas, which writes nanoseconds, return rows of other hours.
- **Found:** 2026-12-28, by our tests of time zones.
- **Issue:** [#30323](https://github.com/duckdb/duckdb/issues/30323), open since 2026-12-14. It's about the casts.

### `date_diff` is one too small if a day had no midnight

DuckDB:

```sql
SET TimeZone = 'America/Havana';
SELECT date_diff('quarter', TIMESTAMPTZ '1990-04-02 05:00', TIMESTAMPTZ '1990-07-01 05:00');
-- 0, but should be 1
```

- **Right:** a new quarter started on July 1st. Without time zones, it returns 1.
- **When:** the first year, quarter or month starts on a day when clocks went from 0:00 to 1:00. Then it starts an hour later than the last one, and as the starts are compared, the last part doesn't seem to be over. That's also possible in `America/Sao_Paulo`, `Africa/Casablanca` and some others.
- **Found:** 2026-12-28, by our tests of time zones.
- **Issue:** none found, on 2026-12-28.

### `date_sub` of moments ignores microseconds

DuckDB:

```sql
SELECT date_sub('hour', TIMESTAMPTZ '2024-01-01 02:15:00.000001', TIMESTAMPTZ '2024-01-01 05:15:00');
-- 3, but should be 2
```

- **Right:** a microsecond is missing for three hours. It's 2 with `TIMESTAMP`.
- **When:** less than a millisecond is missing. Without a time zone, it's right.
- **Found:** 2026-12-28, by our tests of time zones.
- **Issue:** none found, on 2026-12-28.

### `to_timestamp` of a whole number is off by the time zone

DataFusion:

```sql
SET datafusion.execution.time_zone = 'Europe/Warsaw';
SELECT to_timestamp(1719835200), to_timestamp(1719835200.0);
-- 2024-07-01T12:00:00+02:00, but should be 2024-07-01T14:00:00+02:00 like the second one
```

- **Right:** the number counts the seconds since 1970 in UTC. PostgreSQL and DuckDB return the same for both.
- **When:** the argument is a whole number, and the session has a time zone. The time in UTC is taken for a local one.
- **Found:** 2026-12-28, while comparing engines for time zones.
- **Issue:** none found, on 2026-12-28.

### `date_diff` doesn't count the starts of weeks

DuckDB:

```sql
SELECT date_diff('week', DATE '2024-01-07', DATE '2024-01-08');
-- 0, but should be 1, because a new week starts on that Monday
```

- **Right:** the [documentation](https://duckdb.org/docs/2.0/sql/functions/date.html) says that it's "the number of part boundaries between" the two, and that weeks start on Monday. All other parts that we tried work like that, although centuries start with 2000 there, and with 2001 in `extract`.
- **When:** always, also for timestamps with and without a time zone. It returns how often seven days are over, which is what `date_sub` is for. PostgreSQL and DataFusion don't have the function.
- **We do the same,** on purpose: `date_diff('week', ...)` counts whole seven days in ours, too.
- **Found:** 2026-12-28, while adding the function.
- **Issue:** [#4635](https://github.com/duckdb/duckdb/issues/4635), closed. There, DuckDB's developers said that it should count Mondays, and [fixed it](https://github.com/duckdb/duckdb/pull/4648) in 2022. We found no newer issue. (2026-12-28)

### Comparing a time with nanoseconds goes by wrong statistics

DuckDB:

```sql
CREATE TABLE x AS SELECT TIMESTAMP_NS '2024-01-01 20:00:00' + i * INTERVAL '1 hour' AS t FROM range(10) r(i);
SELECT count(*) FROM x WHERE t::TIME_NS < TIME_NS '02:00:00';
-- 0, but should be 2, for 00:00 and 01:00
SELECT extract(hour FROM t::TIME_NS) AS h, count(*) FROM x GROUP BY h;
-- Data Corruption Error: Perfect hash aggregate: aggregate group 18446744073709551612 exceeded total groups 32
```

- **Right:** with `TIME` instead of `TIME_NS`, both are right, and so is the first one after `PRAGMA disable_optimizer`.
- **When:** the timestamps go beyond a midnight. The times of the earliest and the latest one become the smallest and the largest time, as `stats(t::TIME_NS)` shows. Here, that's 20:00 and 05:00.
- **Found:** 2026-12-29, while adding `TIME_NS`.
- **Issue:** none found in DuckDB (2026-12-29). Somebody [fixed it](https://github.com/serenedb/serenedb/pull/4224) in SereneDB, which contains DuckDB.

### `greatest` and `least` don't go by the length of intervals

DuckDB:

```sql
SELECT greatest(INTERVAL '26 hours', INTERVAL '1 day'), INTERVAL '26 hours' > INTERVAL '1 day';
-- 1 day and true. The first one should be 26:00:00
```

- **Right:** comparisons, `ORDER BY` and `max` count 24 hours for a day and 30 days for a month. PostgreSQL returns `26:00:00`.
- **When:** the longer one has fewer months or days. `greatest` and `least` compare the months first, then the days, and then the time.
- **Found:** 2026-12-28, while testing intervals with random values.
- **Issue:** [open](https://github.com/duckdb/duckdb/issues/30326). A comment on [another change](https://github.com/duckdb/duckdb/pull/29102) says that `main` is already right for intervals, after 2.0.1.

### `strptime` ignores the weekday next to a week

DuckDB:

```sql
SELECT strptime('2024 10 2', '%Y %W %u');
-- 2024-03-04, but should be 2024-03-05, the Tuesday of that week
```

- **Right:** Python returns the 5th, and so does DuckDB with `%w` instead of `%u`. The other way around, `strftime(DATE '2024-03-05', '%Y %W %u')` is `2024 10 2`.
- **When:** the week is `%W` or `%U`, and the weekday is `%u`, or a name with `%a`. The day is then the first one of the week. For ISO weeks, `%G %V %u` works.
- **Found:** 2026-12-28, while adding the function.
- **Issue:** none found (2026-12-28). [#9869](https://github.com/duckdb/duckdb/issues/9869) is related, and closed: it's about `%W` without any weekday, which means Monday since then.

### `round` changes a number that's already rounded

DuckDB and DataFusion:

```sql
SELECT round(98731019816893.97::DOUBLE, 2);  -- 98731019816893.95, but should be 98731019816893.97
```

- **Right:** the number has two digits after the point already, so it should stay as it is. It does in Python.
- **When:** the number times 100 is larger than 2^53, so a float has no room for all of its digits.
- **Found:** 2026-12-25, while comparing our `round`.
- **Issue:** none found for this (2026-12-28). [#29811](https://github.com/duckdb/duckdb/issues/29811) in DuckDB is related, and open: the same calculation is wrong for numbers that are exactly in the middle. Its [pull request](https://github.com/duckdb/duckdb/pull/29843) only covers products below 2^53, so it probably won't fix this one.

### `round` with a negative number of digits is wrong for large floats

DuckDB and DataFusion:

```sql
SELECT round(1964181474154481488::DOUBLE, -3);  -- 1.964181474154482e+18, but should be 1.964181474154481e+18
```

- **Right:** Python returns that, and so does DuckDB for `HUGEINT`.
- **When:** it divides by 1,000 first, and the closest float to that ends in .5. Ours looks at what was cut off as well.
- **Found:** 2026-12-28, by the random tests.
- **Issue:** none found (2026-12-28).

### `json_merge_patch` keeps nulls if the first value isn't an object

DuckDB:

```sql
SELECT json_merge_patch('[1]', '{"a": 1, "b": null}');  -- {"a":1,"b":null}, but should be {"a":1}
```

- **Right:** its documentation refers to [RFC 7396](https://www.rfc-editor.org/rfc/rfc7396). There, such a value is replaced with an empty object first, and null always removes a key.
- **When:** the first value is anything but an object. Within an object, it's right.
- **Found:** 2026-12-29, while we built the same function.
- **Issue:** [#29550](https://github.com/duckdb/duckdb/issues/29550), closed. The [fix](https://github.com/duckdb/duckdb/pull/29558) is from 2026-12-28.

### `uuid_extract_version` is wrong from 10 on

DuckDB:

```sql
SELECT uuid_extract_version('00000000-0000-a000-8000-000000000000'::UUID);  -- 49, but should be 10
```

- **Right:** the version is a number with four bits, so it's 10 as in PostgreSQL.
- **When:** the digit is a letter. The result is the distance between the letter and `0` in ASCII. No such version is in use, so only random bytes have one.
- **Found:** 2027-01-02, while we compared a file with random UUIDs.
- **Issue:** [#29571](https://github.com/duckdb/duckdb/issues/29571), closed. The [fix](https://github.com/duckdb/duckdb/pull/29575) is from 2026-12-14.

### `COPY` to the output removes what was written before

DuckDB:

```sh
(echo before; duckdb -c "COPY (SELECT 1 AS a) TO '/dev/stdout' (FORMAT csv)"; echo after) > out.txt
cat out.txt
# "before" isn't there. Whatever is written later leaves a gap, if it was longer than the rows
```

- **Right:** the lines `before`, `a`, `1` and `after`, as with a pipe.
- **When:** the output of the process is a file, and something was written there already. DuckDB opens the file again, which starts at its beginning and empties it. With a pipe in between, as in `duckdb ... | cat > out.txt`, it works.
- **Found:** 2026-12-29, while trying `COPY`.
- **Issue:** none found for this, on 2026-12-29. In an [older one](https://github.com/duckdb/duckdb/issues/2296), it wasn't possible at all.

## Crashes and errors

### Very long conditions end the process

DataFusion:

```bash
datafusion-cli -c "SELECT count(*) FROM (VALUES (1), (2)) AS t(x) WHERE $(seq -s ' OR ' -f 'x = %.0f' 1 10000)"
# fatal runtime error: stack overflow. Should be 2
```

- **Right:** PostgreSQL and DuckDB run this one.
- **When:** 7,000 conditions work, and 10,000 don't. `x + x + x ...` with 10,000 also ends the process. PostgreSQL and DuckDB have an error for that.
- **Found:** 2026-12-28.
- **Issue:** [#22936](https://github.com/apache/datafusion/issues/22936) for conditions and [#22229](https://github.com/apache/datafusion/issues/22229) for calculations, both open. [#16788](https://github.com/apache/datafusion/issues/16788) collects all of them.

### An aggregate that isn't used can cause an internal error

DuckDB:

```sql
SELECT (SELECT max(x) FROM (SELECT max(x) AS x, count(*) AS n FROM (VALUES (1, 5)) b(k, x) WHERE b.k = a.k))
FROM (VALUES (1), (2)) a(k);
-- INTERNAL Error: Attempted to access index 0 within vector of size 0. Should be 5 and null
```

- **Right:** PostgreSQL returns that, and DuckDB with `PRAGMA disable_optimizer`.
- **When:** it needs the `count(*)` that nobody reads, and the second `max`. Without one of them, it works.
- **Found:** 2026-12-25, by a random query in our tests.
- **Issue:** none found (2026-12-28). Others with the same message have other causes.

### `\B` in regular expressions causes an internal error

DuckDB:

```sql
SELECT regexp_replace('aéb', '\B', '-');
-- INTERNAL Error: ... Regular expression result is not valid UTF-8 - \C matched part of a character. Should be a-éb
```

- **Right:** DataFusion returns that. `\B` is any place that isn't the start or end of a word.
- **When:** RE2 only counts ASCII letters as parts of words, so it finds such a place between the two bytes of `é`. DuckDB then notices that the result isn't valid text.
- **Found:** 2026-12-24.
- **Issue:** none found for DuckDB (2026-12-28). The cause is [#677](https://github.com/google/re2/issues/677) in RE2, which is open.

### `= ANY(list)` needs memory for the square of the length

DuckDB:

```sql
SET memory_limit = '2GB';
SELECT count(*) FROM (SELECT range(i, i + 8000) AS a FROM range(7) r(i)) WHERE 5 = ANY(a);
-- Out of Memory Error. Should be 6
```

- **Right:** it returns 6 if there's enough memory. `list_contains(a, 5)` returns the same, and takes no more memory than an empty query.
- **How much:** 3.7 GB for these 7 lists, which only have 0.4 MB of numbers. With 4,000 values in each, it's 1 GB.
- **When:** `EXPLAIN` shows a join with the values of all lists, where each value has its whole list next to it. That's 8,000 times 8,000 numbers for each list that's different from the others.
- **Found:** 2026-12-27, while building lists.
- **Issue:** none found (2026-12-28).

### Parquet files with differences that are too wide

DuckDB:

```bash
duckdb -c "COPY (SELECT unnest([2147483647, -2147483648, 2147483647]::INTEGER[]) AS x)
           TO 'wide.parquet' (PARQUET_VERSION v2, DICTIONARY_SIZE_LIMIT 1)"
uv run --with pyarrow python -c "import pyarrow.parquet as pq; print(pq.read_table('wide.parquet')['x'])"
# OSError: Unexpected end of stream: InitBlock EOF
datafusion-cli -c "SELECT * FROM 'wide.parquet'"
# Parquet error: 'min_delta' too large
```

- **Right:** for 32-bit columns, `DELTA_BINARY_PACKED` should store differences with at most 32 bits, and let them wrap around. DuckDB writes up to 33. ([More](research/20261228-file-formats.md#delta-packed-integers))
- **When:** two neighbors are more than 2^31 apart, in version 2 of the format, which isn't the default. DuckDB and Polars can read the file.
- **Found:** 2026-12-23.
- **Issue:** [#27454](https://github.com/duckdb/duckdb/issues/27454), closed. The [fix](https://github.com/duckdb/duckdb/pull/30106) is from 2026-12-10, after 2.0.1.

### A subquery within an aggregate doesn't find the table around it

DuckDB:

```sql
SELECT (SELECT max(a.x + (SELECT b.k)) FROM (VALUES (1)) b(k)) FROM (VALUES (10)) a(x);
-- Binder Error: Referenced table "b" not found! Should be 11
```

- **Right:** PostgreSQL returns that. DataFusion doesn't support such queries.
- **When:** apart from its subquery, the argument of `max` is only about `a`. So DuckDB probably takes it for an aggregate of the outer query, where `b` doesn't exist. With `a.x + b.k * 0 + ...`, it works.
- **Found:** 2026-12-25, while building our subqueries.
- **Issue:** none found (2026-12-28).

### Windows fail close to the largest `BIGINT`

DuckDB:

```sql
SELECT count(*) OVER (ORDER BY x RANGE BETWEEN 1 FOLLOWING AND 5 FOLLOWING) FROM (VALUES (9223372036854775807)) t(x);
-- Out of Range Error: Overflow in addition of INT64 (9223372036854775807 + 1)! Should be 0
```

- **Right:** no number can be larger, so the frame is just empty. PostgreSQL and DataFusion return 0.
- **When:** also for the smallest number with `PRECEDING`, and for smaller types, such as -128 as a `TINYINT`.
- **Found:** 2026-12-26.
- **Issue:** none found (2026-12-28).

### Comparing nanoseconds with a date that's far away fails

```sql
-- DuckDB
SELECT TIMESTAMP_NS '2024-01-01' < TIMESTAMP '3000-01-01';
-- Conversion Error: Could not convert Timestamp to higher precision. Should be true

-- DataFusion, where TIMESTAMP has nanoseconds
SELECT TIMESTAMP '2024-01-01' < DATE '3000-01-01';
-- Cannot cast Date32 value 376200 to Timestamp(ns): converted value exceeds the representable i64 range. Should be true
```

- **Right:** the answer is clear without converting anything.
- **When:** the other side is before 1677 or after 2262, which is all that 64 bits of nanoseconds have room for.
- **Found:** 2026-12-24.
- **Issue:** none found for DuckDB (2026-12-28). [#27995](https://github.com/apache/datafusion/issues/27995) in DataFusion is related, and open: there, the column has microseconds, but what it's compared with is still converted to nanoseconds.

### Adding a day fails if that time is skipped or comes twice

DataFusion:

```sql
SET datafusion.execution.time_zone = 'Europe/Warsaw';
SELECT TIMESTAMPTZ '2024-10-26 02:30:00' + INTERVAL '1 day';
-- Error: Timestamp out of range
```

- **Right:** `2024-10-27 02:30:00+01` in PostgreSQL, and `+02` in DuckDB. Both are fine, as 02:30 comes twice on that day.
- **When:** the local time after adding days or months is there twice, or not at all. So a single such row makes a query fail.
- **Found:** 2026-12-28, while comparing engines for time zones.
- **Issue:** none found, on 2026-12-28. The same causes an [error in `date_bin`](https://github.com/apache/datafusion/issues/10308), which is open.

## Libraries that write Parquet files

What Java's `parquet-java` gets wrong is in the [note on file formats](research/20261228-file-formats.md#what-writers-and-readers-get-wrong). We only know that from its source code, and from comments in Arrow's.
