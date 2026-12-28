# Bugs in other engines

Bugs that we came across in other engines and libraries while testing ours.

- **What belongs here:** wrong results, crashes, and errors where a valid query should work. Each one with the shortest query that shows it, and the version.
- **What doesn't:** where engines simply made another choice. That's in the [note on semantics](sql-semantics.md).
- **None of them are reported yet,** and we haven't searched whether others did.

All were found with DuckDB 2.0.1 and DataFusion 56.0.0, on 2026-12-24 or the day that's noted.

## DuckDB

### Comparing a date with `date_trunc` leaves out rows

```sql
SELECT count(*) FROM (SELECT DATE '1994-02-03' + i::INTEGER AS d FROM range(3) t(i))
WHERE DATE '1994-02-03' >= date_trunc('hour', d);  -- 0, but the first of the three should count
```

- **When:** the first argument is `hour` or shorter, and `d` is a date. With `day` and longer ones, it's right.
- **Why:** `EXPLAIN` shows that the condition became `d < DATE '1994-02-03'`, and with `PRAGMA disable_optimizer`, the result is right. Our guess is that it's rewritten to `d < DATE '1994-02-03' + 1 hour`, and that the hour is then lost, because the comparison is about dates.
- **Found by** a random query in our tests.

### `date_trunc` can return a later time

```sql
SELECT date_trunc('second', TIMESTAMP_NS '1969-12-31 23:59:59.999999999');  -- 1970-01-01 00:00:00
```

The start of a second can't come after it. Timestamps with nanoseconds are rounded to the closest microsecond first. DataFusion returns `1969-12-31 23:59:59`.

### `\B` in regular expressions causes an internal error

```sql
SELECT regexp_replace('aéb', '\B', '-');
-- INTERNAL Error: ... Regular expression result is not valid UTF-8 - \C matched part of
```

`\B` is any place that isn't the start or end of a word. RE2 also finds one between the two bytes of `é`, and DuckDB then notices that the result isn't valid text. DataFusion returns `a-é-b`.

### `NaN` in Parquet files from PyArrow

A file from PyArrow with the values 1, 2, 3 and `NaN`. The footer says that the largest value is 3, and [doesn't mention](research/20261228-file-formats.md#floats-in-the-footer) the `NaN`:

| | DuckDB | DataFusion | Without using the footer |
|---|---|---|---|
| `count(*)` with `x > 100` | 0 | 0 | 1, as `NaN` is larger than all other values in both |
| `count(*)` with `x < 100` | **4** | 3 | 3 |
| `max(x)` | 3 | 3 | `NaN` |

Parquet's specification says that readers shouldn't rely on these bounds when they look for `NaN`. We do the same as the others for filters, [on purpose](sql-semantics.md#floats), but not for `max`.

### Comparing nanoseconds with a date that's far away fails

```sql
SELECT count(*) FROM (SELECT TIMESTAMP_NS '2024-01-01 00:00:00' AS t) WHERE t < TIMESTAMP '3000-01-01 00:00:00';
-- Conversion Error: Could not convert Timestamp to higher precision
```

The answer is clear without converting anything. DataFusion fails as well.

### Errors that no row needs

```sql
WITH i(k, y) AS (VALUES (1, 10), (99, 0)), o(k) AS (VALUES (1), (2))
SELECT k, (SELECT sum(100 // y) FROM i WHERE i.k = o.k) AS s FROM o;  -- Division by zero
```

No row of `o` has 99, so nothing has to be divided by 0. With `WHERE k < 50` at the end, which changes nothing, it works. DataFusion fails with both (with `/`, as it has no `//`). It's debatable whether that's a bug, but at least the condition shouldn't matter. (Found on 2026-12-25)

### Parquet files with differences that are too wide

For 32-bit columns, `DELTA_BINARY_PACKED` should store differences with at most 32 bits, and let them wrap around. DuckDB writes up to 33. Readers that follow the specification strictly can't read such files. ([More](research/20261228-file-formats.md#delta-packed-integers), found on 2026-12-23)

### An aggregate that isn't used can cause an internal error

```sql
-- a(k, x) with (1, 10), (2, 20), and b(k, x) with (1, 5), (1, 7)
SELECT (SELECT max(x) FROM (SELECT max(x) AS x, count(*) AS n FROM b WHERE b.k = a.k) AS s) FROM a;
-- INTERNAL Error: Attempted to access index 0 within vector of size 0
```

It needs the unused `count(*)`, and depends on the data. PostgreSQL 18.7 returns 7 and null. Found by a random query in our tests, on 2026-12-25.

### `round` changes a number that's already rounded

```sql
SELECT round(98731019816893.97::DOUBLE, 2);  -- 98731019816893.95
```

The number has two digits after the point already, so it should stay as it is, and it does in Python. DataFusion 56.0.0 has the same mistake. Found while comparing our `round`, on 2026-12-25.

### `IN` in the condition of an outer join can cause an internal error

```sql
CREATE TABLE t AS SELECT i AS x FROM range(3) r(i);
SELECT count(*) FROM t a LEFT JOIN t b ON a.x IN (SELECT x FROM t) JOIN t c ON a.x > c.x;
-- INTERNAL Error: Attempted to access index 2 within vector of size 2
```

- **When:** another join with an inequality comes after it. With `a.x = c.x`, or with that join first, it works. With more columns, the message is about vectors of different types.
- **It also happens** with `NOT IN`, `FULL JOIN` and `PRAGMA disable_optimizer`. After that, the whole database has to be opened again.
- **Found by** our random joins on 2026-12-28. Now they only have such a condition in the last join.

### A subquery within an aggregate doesn't find the table around it

```sql
SELECT (SELECT max(a.x + (SELECT max(c.k) FROM c WHERE c.k = b.k)) FROM b) FROM a;
-- Binder Error: Referenced table "b" not found!
```

Apart from its subquery, the argument of `max` is only about `a`. So our guess is that DuckDB takes it for an aggregate of the outer query, where `b` doesn't exist. PostgreSQL 18.7 runs it. Found by the agent that built our subqueries, on 2026-12-25.

### Windows fail close to the largest `BIGINT`

```sql
SELECT x, count(*) OVER (ORDER BY x RANGE BETWEEN 1 FOLLOWING AND 5 FOLLOWING)
FROM (VALUES (9223372036854775807), (9223372036854775806)) AS t(x);
-- Out of Range Error: Overflow in addition of INT64 (9223372036854775807 + 1)!
```

Nothing can be further than the largest number, so its frame is just empty. PostgreSQL returns 0 and 1. (2026-12-26)

### `= ANY(list)` needs memory for the square of the length

```sql
SELECT count(*) FROM (SELECT i, 5 = ANY(a) AS f FROM (SELECT i, range(i, i + 8000) AS a FROM range(7) AS r(i))) WHERE f;
```

- **This takes 3.6 GB,** for 7 lists with 0.4 MB of numbers in total. With 4,000 values in each it's 1 GB, and with 16,000, it fails with a limit of 6 GB. The result is right if there's enough memory.
- **`list_contains(a, 5)`** returns the same, and takes no more memory than an empty query.
- **When:** it seems to need lists that are different from each other. With the same list in every row, the memory only grew evenly.
- **Found by** the agent that built lists, on 2026-12-27, in version 2.0.1.

### `LIMIT` is ignored if there are more groups than rows

```sql
CREATE TABLE t AS SELECT i AS x FROM range(5) r(i);
SELECT x FROM t GROUP BY x, ROLLUP (x) LIMIT 7;  -- 10 rows
```

It probably thinks that groups can't be more than the 5 rows of the table, so that the limit makes no difference. With `SET disabled_optimizers = 'statistics_propagation'`, there are 7. (Found by the random tests on 2026-12-28, in version 2.0.1)

### Comparing the year of a timestamp with nanoseconds is always true

```sql
CREATE TABLE t (n TIMESTAMP_NS);
INSERT INTO t VALUES ('1994-09-23'), ('2019-05-16'), ('2043-12-04');
SELECT count(*) FROM t WHERE extract(year FROM n) > 2100;  -- 3, but should be 0
```

`date_part('year', n)` does the same, but `year(n)` is right, and so is `extract(year FROM n)` in a result. So it's probably about the statistics: as microseconds, these numbers would be about 25,000 years later. (Found by the random tests on 2026-12-28, in version 2.0.1)

### `round` with a negative number of digits is wrong for large floats

```sql
SELECT round(1964181474154481488::DOUBLE, -3);  -- 1.964181474154482e+18, but should be 1.964181474154481e+18
```

It divides by 1,000 first, and the closest float to that ends in .5. The same with `HUGEINT` is right. We look at what was cut off as well. (Found by the random tests on 2026-12-28, in version 2.0.1)

## DataFusion

### Sums of floats in sliding frames lose rows

```sql
SELECT i, sum(x) OVER (ORDER BY i ROWS 1 PRECEDING) AS s
FROM (VALUES (1, 1e16::DOUBLE), (2, 1::DOUBLE), (3, 1::DOUBLE), (4, 1::DOUBLE)) AS t(i, x);
-- the last two are 0, but 1 + 1 is 2
```

It seems to subtract the values that leave the frame, and 1e16 + 1 has no room for the 1. After that, all later rows are wrong. DuckDB returns 2. (2026-12-26)

### `INTERSECT ALL` and `EXCEPT ALL` ignore how often a row occurs

```sql
SELECT * FROM (VALUES (1), (1)) INTERSECT ALL SELECT * FROM (VALUES (1));  -- 1 twice, but should be once
SELECT * FROM (VALUES (1), (1)) EXCEPT ALL SELECT * FROM (VALUES (1));     -- nothing, but should be 1 once
```

In standard SQL, a row that's in the first query twice and in the second one once is once in both results. DuckDB returns that. (Found on 2026-12-25)

### `ROLLUP` over a constant in the result returns it for the total as well

```sql
SELECT 'x' AS a, count(*) AS n FROM (VALUES (1), (2)) AS t(k) GROUP BY ROLLUP (1)
```

Both rows have `x`. In the one for the total, it should be null, as in PostgreSQL 18.7 and DuckDB. Tried on 2026-12-25 with DataFusion 56.0.0.

### Very long conditions end the process

```sql
SELECT count(*) FROM (VALUES (1), (2)) AS t(x) WHERE x = 0 OR x = 2 OR x = 4 ...;  -- and so on, up to 19998
```

- **What happens:** `fatal runtime error: stack overflow`. 3,000 conditions work, and 10,000 don't. It's the same for `x + x + x ...`. (2026-12-28)
- **Others:** PostgreSQL and DuckDB run this one, and have an error for a sum that's too long.

### The same as in DuckDB

- **`NaN` in files from PyArrow,** **nanoseconds compared with the year 3000,** and **errors that no row needs,** all as above.

## Libraries that write Parquet files

What Java's `parquet-java` gets wrong is in the [note on file formats](research/20261228-file-formats.md#what-writers-and-readers-get-wrong). We only know that from its source code, and from comments in Arrow's.
