# As-of joins, and joins with two inequalities

**Goal:** joins that go by time, without making pairs that nobody needs. That's a part of step 10 of the [action plan](../current_status.md).

- **"The latest price before each trade":** an as-of join. We don't have its syntax yet, and written with `LATERAL`, it's the query where we're [furthest behind DuckDB](../benchmarks.md#where-were-slower).
- **"The rate that was valid then"** and **"sessions that overlap":** two inequalities. Today, we go through everything that fits one of them.
- **"How many sessions were active in each minute":** the same, but only totals are needed, and no pairs at all.

## What others do

- **DuckDB** splits both tables by the other keys, sorts both by time, and then goes through them together. If the left table has at most 64 rows, it compares all pairs instead, and keeps the best one with `arg_max`. Otherwise it has to sort the right table, however few rows the left one has: 48 GB for a billion rows. ([Planning AsOf Joins](https://duckdb.org/2025/02/19/asof-plans))
- **DuckDB with two inequalities** sorts both tables by one of them, and goes through them in the order of the other one, with a bitmap of the rows so far. That's 20 to 100 times as fast as all pairs. ([IEJoin](https://duckdb.org/2022/05/27/iejoin))
- **ClickHouse** has as-of joins with hash tables, or by sorting both. ([Documentation](https://clickhouse.com/docs/en/sql-reference/statements/select/join))
- **DataFusion** 56 has `ASOF JOIN ... MATCH_CONDITION`, as in Snowflake, and keeps rows without a match. We haven't looked into how it works.
- **Papers about intervals** sort both tables by their start, and look ahead from each row for as long as others start before it ends. Splitting the time into parts first makes most comparisons unnecessary. ([Bouros et al.](https://www.cs.uoi.gr/~nikos/TKDEsteroids.pdf)) An index like HINT stores an interval in several places. In two datasets with long intervals, that was 5 to 6 times on average. ([HINT](https://ar5iv.labs.arxiv.org/html/2104.10939))

**None of these pages** mentions deciding from the real number of rows which table to sort, or avoiding pairs if only totals are needed.

## Baseline

On the Graviton5 with 8 cores, in ms, with the whole process and next to other jobs, so only roughly. The data and queries are in `local/experiments/asof/`.

| | DuckDB | Ours |
|---|---|---|
| 10M trades, the latest of 10M prices | 584 | - |
| 1,000 trades, the same prices | 299 | - |
| The same with `LATERAL` and `LIMIT 1` | 117 | 83 |
| 10M trades, the valid one of 240,000 rates | 1,789 | 494 |
| 5M sessions, active ones for 43,200 minutes | 2,305 | 267 |
| 5M sessions that overlap for the same user | 1,218 | 444 |

## Design

### 1. As-of joins as a lookup

We already store a table by its other keys, and can sort the rows of each key by a second value. A lookup then finds one row: the last one that isn't later. For everything after it, that's like a lookup with a unique key.

- **Syntax:** DuckDB's `ASOF JOIN ... ON`, also with `USING`, and Snowflake's `MATCH_CONDITION`. With `LEFT`, `RIGHT`, `FULL`, `SEMI` and `ANTI`, as in DuckDB.
- **Written in other ways,** it has to become the same: `LATERAL (... ORDER BY t DESC LIMIT 1)`, the same as a subquery in `SELECT`, and `(SELECT max(b.t) ... WHERE b.t <= a.t)`.
- **Which row:** if several have the same time, the first one in the table, as for `row_number() = 1`. In DuckDB, it's any of them. Conditions about only the right table apply before the match, as there. Null never matches.
- **A second inequality between both tables is an error,** as in DuckDB. It isn't clear whether it should apply before or after the match.

**Where we can go further:**

- **Don't sort what's in order.** Files are often written in the order of time, and splitting rows by key keeps that. So check while storing.
- **Search from where the last row was.** If the left table is in the order of time as well, the next match is close. Otherwise, search for many rows of a batch at the same time, so that they don't wait for memory one by one. Measure which is faster while the query runs.
- **Skip what's too late.** Rows after the latest one on the left never match, so whole row groups can be skipped.

### 2. The other way around, if the left table is smaller

Store the left table, sorted by time. For each row on the right, find the first one on the left that isn't earlier, and only keep the best row there. At the end, a row without one of its own takes the one before it.

So 1,000 trades and a billion prices need memory for 1,000 rows, and nothing on the right is sorted. We already do that [for sums](../../crates/compiler/src/optimizer/joins/running.rs), and have aggregates that keep a best row. Which way is used is decided from the exact number of rows, once one of the tables is stored.

### 3. Two inequalities

For `r.valid_from <= t.t AND t.t < r.valid_to`, the stored table is sorted by one of the two. The rows that pass the first condition are then the first ones, up to some place. What's missing is which of these pass the second one.

**A pyramid of maxima finds exactly these.** For every 8 or 16 neighboring rows, it stores the largest `valid_to`, for every 8 or 16 of those numbers again the largest one, and so on. The search only goes down where something passes, and compares 8 or 16 numbers at once with SIMD.

- **Hardly any work is wasted.** Each match costs a few steps at most, also with a few very long intervals, which are the hard case for simple approaches.
- **It takes about an eighth of the memory** of the column, and nothing is stored twice.
- **It works for any two inequalities,** such as `a.salary > b.salary AND a.tax < b.tax`, and not only for intervals.
- **If periods never overlap,** which is common for prices and rates, that's seen while storing. Then it's an as-of lookup with one more comparison.

The larger table is never sorted or stored. That should beat sorting both, unless both are huge.

### 4. Totals without pairs

If only `count`, or `sum` and `avg` of whole numbers and decimals are needed, no pairs have to be made. The active sessions of a minute are those that have started, minus those that have ended. So each session adds its value at the first minute after its start, and subtracts it at the first one after its end. One pass over the minutes at the end adds everything up.

- **Sessions that end before they start** never match, so they are filtered first.
- **Floats** keep the way with pairs, because subtracting them would leave rounding errors. So do `min` and `max`.

### 5. Measure

- The queries above, and "the latest one before" from the benchmark.
- With few and many keys, sorted and shuffled files, one very long interval, and all rows overlapping.
- The usual joins must not get slower.

## Results

### Step 1, on 2026-12-28

**How it runs** is in the [architecture](../architecture/joins-and-subqueries.md#how-a-join-runs) now. In ms, the best of 3, with the whole process and next to other jobs. The CPU time of all threads hardly depends on these jobs.

| | DuckDB | CPU time | Ours | CPU time |
|---|---|---|---|---|
| 10M trades, the latest of 10M prices | 647 | 2,562 | 111 | 351 |
| The same, trades shuffled | 675 | 2,718 | 162 | 669 |
| The same, prices shuffled | 671 | 2,736 | 141 | 549 |
| The same, both shuffled | 703 | 2,879 | 221 | 895 |
| Without a key | 353 | 1,247 | 99 | 367 |
| Without a key, trades shuffled | 550 | 1,782 | 258 | 874 |
| 3M different keys | 711 | 2,521 | 212 | 711 |
| 10M trades, the rate of 31,000 days | 449 | 1,405 | 40 | 128 |
| 1,000 trades, 10M prices | 357 | 1,147 | 70 | 182 |
| The same with `LATERAL` and `LIMIT 1` | 134 | 376 | 59 | 164 |
| `max(time)` before each of 10M trades, as a subquery | - | - | 165, before it was 3,200 | - |

The usual joins take as long as before. Of 11 that we compared, 10 had the same CPU time within about 3%, and the sessions that overlap for the same user took 13% less.

**What we tried, in CPU time for all 10M rows:**

- **Not sorting what's in order:** 351 instead of 549 ms, compared with the same prices shuffled. For that, each thread's rows are put back into the order of the table. Finding out that there's nothing to sort takes about as long as reading the numbers once.
- **Searching from the last match** takes about 6 ns for each row if both are in order.
- **For all rows of a batch at once,** splitting the range in half each time took 85 ns with 1,000 keys, and 140 without a key. With a pyramid that compares 8 numbers at once, the whole query took 669 instead of 1,294 ms, and 901 instead of 1,781. It's only built if the first way takes more than 15 ns, because it costs about 5% otherwise.
- **Skipping what's too late** also works for all other joins with inequalities, and in both directions. It goes by what's known before anything is read, and by filters. With `t.time < '2026-01-04'`, a tenth of the trades, the first query takes 44 ms instead of 351. In the queries above, nothing can be skipped.

**Choices:**

- `MATCH_CONDITION` keeps rows without a match, because that's how Snowflake does it.
- Other conditions in `ON` decide what can be a match, also those about both sides, such as `a.x <> b.x`. That's the same in DuckDB.
- It's an error if the right side has nanoseconds and the left one doesn't, because several times could then count as the same one.
- With `LIMIT 1` but without an inequality, a subquery is grouped now, and not sorted anymore. For the latest of 10M prices for each of 1,000 symbols, that's 98 instead of 208 ms of CPU time, and 168 instead of 555 MB.
- `ORDER BY time DESC, id DESC LIMIT 1` is an as-of lookup as well. If one of the keys is a text, or can fail, all pairs are still made.

**What's left after step 1:** if the key comes from one table and the time from another one, as in `lineitem JOIN orders ... ASOF JOIN prices`, the first two are joined and stored before. A lookup that gets its numbers from several tables would avoid that.

### Step 2, on 2026-12-28

**How it runs** is in the [architecture](../architecture/joins-and-subqueries.md#how-a-join-runs), too. 10 million prices, and the latest one for each trade. Measured like step 1, but with more jobs running, so the CPU time in ms says more than the wall time, which was about the same for both ways:

| Trades | DuckDB | Memory | Prices stored (step 1) | Memory | Trades stored | Memory |
|---|---|---|---|---|---|---|
| 1,000 | 1,202 | 688 MB | 170 | 552 MB | 163 | 170 MB |
| 1,000, with `LATERAL` and `LIMIT 1` | 389 | 253 MB | 170 | 552 MB | 165 | 169 MB |
| 100,000 | 1,280 | 681 MB | 176 | 557 MB | 226 | 191 MB |
| 100,000, prices shuffled | 1,433 | 668 MB | 338 | 571 MB | 308 | 211 MB |
| 300,000 | 1,326 | 715 MB | 190 | 557 MB | 250 | 240 MB |
| 625,000 | 1,381 | 725 MB | 199 | 556 MB | 291 | 317 MB |

Only reading the three columns of the prices already takes 68 ms and 164 MB. So 1,000 trades need about 6 MB on top of that, instead of 390.

**When it's used:** if the prices have at least 32 times as many rows. At 33 times, it takes 1.3 times the CPU time, but 43% of the memory. At 16 times, that's 1.4 times and 57%. From about 100 times on, it's faster if the prices aren't in the order of time. The trades are stored first, so their number is exact. If there turn out to be too many, the prices are stored after all, and the trades are read again from memory. Every file is read only once in any case, which also matters for CSV and S3.

**How it became faster,** in CPU time for 100,000 trades:

- **Prefetching the slots,** with a loop for a single number instead of one for any: 232 instead of 267 ms, and 328 instead of 451 with shuffled prices.
- **From the last row of a batch to the first one:** the first price for a trade is then often the best one already.
- **Remembering the last match for each key,** also if keys have only a few rows on the left, as long as there are fewer than 65,536 of them. For 10,000 trades, that was a third of the time.

**Not possible this way,** so the right side is stored as in step 1: `RIGHT` and `FULL`, and further conditions about both sides, such as `a.x <> b.x`. A trade without a price of its own couldn't take the one before it then.

**What the tests found:**

- A trade with null as its time got the price of the trade before it. These rows are left out now.
- **Two mistakes in step 1:** `ASOF JOIN` said that there's no inequality if the time on the left was a constant, such as `(SELECT DATE '2024-01-01' AS day) AS a`, or was calculated from an outer join, such as `coalesce(x, 5)`. DuckDB can run both, and so can we now. With a literal in the condition itself, it's still an error, as in DuckDB.
- With `a ASOF LEFT JOIN b ... LEFT JOIN c ON b.x = c.x`, `b` could find the matches for `a` before it had looked up `c`, and then nothing could do that anymore. That was only in step 2, and never on `main`.

### Step 3, on 2026-12-28

**How it runs** is in the [architecture](../architecture/joins-and-subqueries.md#how-a-join-runs). CPU time in ms, next to other jobs, with DuckDB 2.0.1 and DataFusion 56:

| | DuckDB | DataFusion | Before | Now |
|---|---|---|---|---|
| 10M trades, the valid one of 240,000 rates | 7,602 | 11,242 | 1,787 | 221 |
| The same, and one more rate for each symbol is always valid | 7,836 | - | 1,801 | 400 |
| The same, with `valid_to IS NULL OR t < valid_to` | 9,245 | - | 2,312 | 226 |
| 5M sessions that overlap for the same user | 4,357 | 18,271 | 1,275 | 753 |
| 5M sessions during 2,000 incidents, without a key | 4,665 | 7,983 | 4,689 | 222 |
| The same, and one more incident lasts all month | 65,051 | 7,948 | 4,764 | 286 |
| `EXISTS` for these sessions | 20,647 | - | 4,469 | 222 |
| 300,000 rows with `a.salary > b.salary AND a.tax < b.tax` | 189 | more than 34,000 | 35,070 | 51 |
| All rows of a key overlap, 250M pairs | 2,387 | - | 234 | 414 |

- **The smaller table is stored** for every kind of join, also without a key.
- **The last one got slower.** If nearly all pairs in a range match, there's nothing to skip, and most of the time goes to the pairs themselves.
- **Memory** for the sessions grew from 570 to 695 MB, because each row also has its end as a number until the table is built.

**What went further than the design:**

- **With a third inequality,** such as `a.id < b.id`, the choice of two matters. For `b.id > a.id AND b.ended > a.started`, half of all rows pass. So the table collects all of these numbers, and once its rows are there, a sample of 2,048 says which ones grow together. If a start is larger, so is the end, but an id may say nothing about either.
- **For `EXISTS`,** if the smaller side is stored, each of its rows only has to be found once. So it's taken out of a copy of the pyramid after that. With 50,000 rows that all overlap with each of a million others, that's 22 ms.
- **`valid_to IS NULL OR t < valid_to`** is a single inequality if null counts as the largest number. That works if another condition already rules out rows without a `t`.
- **Numbers of 64 bits with an offset,** such as `a.ts < b.ts + 300` for unix timestamps. An addition like that could be too large, so it was only checked at the end, for all pairs. If the statistics of the file rule that out, no plan can fail, and it's a condition like any other. For sessions during incidents, that's 235 instead of 6,517 ms of CPU time, and DuckDB takes 4,534.
- **The first inequality is searched like in as-of joins,** from the last match or with the pyramid from step 1. For small tables, one simple search after the other turned out to be the fastest.

**Not done:** a pyramid over the smallest numbers as well, which would find whole blocks that match. And as-of lookups with a second inequality still try one row after the other.

### Step 4, on 2026-12-28

**How it runs** is in the [architecture](../architecture/joins-and-subqueries.md#how-a-join-runs). 5 million sessions, 50 million pairs with a minute, and up to 1,297 sessions at the same time. CPU time in ms, all measured one after the other, next to other jobs:

| | DuckDB | Memory | Before | Memory | Now | Memory |
|---|---|---|---|---|---|---|
| Active sessions in each of 43,200 minutes | 7,133 | 953 MB | 694 | 1,632 MB | 265 | 192 MB |
| The same with `LEFT JOIN` | 7,221 | 992 MB | 783 | 1,653 MB | 260 | 189 MB |
| `count(*)`, `sum(price)` and `avg(pages)` | 7,412 | 1,003 MB | 816 | 2,824 MB | 386 | 260 MB |
| For each of 50 countries, with a calendar for each | 536,975 | 1,989 MB | 2,066 | 1,645 MB | 564 | 1,326 MB |
| The same as `GROUP BY s.country, m.minute` | 7,537 | 980 MB | 870 | 2,017 MB | 570 | 1,381 MB |
| 1M long sessions in each of 720 hours, 91M pairs | 2,065 | 175 MB | 217 | 81 MB | 39 | 79 MB |
| The same for each number of pages, up to 50 | 2,724 | 225 MB | 638 | 2,028 MB | 72 | 146 MB |

With fewer other jobs, the first one took 200 instead of 651 ms of CPU time, and about 50 instead of 170 ms in total. DuckDB took 2,305.

**Where the time of the first one goes now:** 56% is adding the sessions to their minutes, in generated code. 29% is calculating these minutes, and 6% is putting pairs together. Reading both columns of the sessions takes an eighth, and 135 of the 190 MB. Before, 36% went to searching for the minutes, and 21% to copying.

- **The place of a minute is calculated.** Calendars are evenly spaced, so nothing has to be searched for. That's checked when the table is stored, and ends at the first gap that's different. It's also used for all other ranges and for as-of joins.
- **It's known how many groups there are,** so the table of a thread is made for all of them, up to 8 MB. Before, most rows went through partitions, and the first query took 813 MB. The number of a group then takes the place of its hash, for another 10%.
- **`GROUP BY s.country, m.minute`:** if a key is from the sessions, all different countries are looked for first. The calendar gets a row for each of them and each minute, and the rest is the same as with a calendar per country. That's only worth it with at least 16 times as many pairs as groups. How many there are is estimated from how long the first 16,384 sessions are, and how far the minutes are from each other. If sessions are filtered, a tenth of them is expected to be left. Looking for the countries stops once there are too many.
- **`LEFT JOIN`** keeps minutes without any session, with a count of 0.

**What we tried:** with numbers as hashes in a table that doesn't fit all groups, groups with numbers next to each other want the same slots, and that took three times as long.

- **Only going by the number of sessions and groups,** for `GROUP BY s.country, m.minute`. If each session only lasts for a minute, making all groups took 532 instead of 282 ms, and three times the memory. With 4 minutes, it was 545 instead of 437, and with 8, 559 instead of 619. That's why a few sessions are looked at first now.

**What's left:** if a filter leaves most of the sessions, pairs are still made in some cases where they aren't needed. The same goes if nothing is known about the minutes before they are read, such as in a CSV file.

### Step 5, on 2026-12-29

**As-of joins by text work,** and so do ranges with text on both sides, such as `t.day >= r.valid_from AND t.day < r.valid_to`. How that runs is in the [architecture](../architecture/joins-and-subqueries.md#how-a-join-runs). CPU time in ms, next to other jobs. The times are text, such as `2026-01-01 12:30:00`:

| | DuckDB | Memory | Ours | Memory |
|---|---|---|---|---|
| 10M trades, the latest of 10M prices | 5,467 | 1,810 MB | 705 | 885 MB |
| 10M trades with only the day, the rate of 31,000 days | 2,780 | 899 MB | 100 | 72 MB |
| 10M trades, the valid one of 240,000 rates | 54,742 | 289 MB | 415 | 156 MB |
| 2M random texts on both sides | 1,272 | 656 MB | 1,239 | 750 MB |

With real timestamps, the first one takes 362 ms and 631 MB.

- **The design was to compare the first 8 bytes,** and the whole text only where these are equal. But all days of a month have the same first 8 bytes, so nearly all rows would need the second step. Now each text gets a number that's exact, and nothing after that knows about texts.
- **The number is calculated** if the texts have a similar form. At each position, there's a smallest and a largest byte, so a text is a number with a different base for each digit. Up to 2^61, that's enough for times with nanoseconds over some years. 16 bytes are added up at once.
- **A text that isn't stored gets an odd number** between its neighbors, so `<` and `<=` are always right.
- **Otherwise, the different texts are sorted,** and a binary search finds the place. It compares the first 8 bytes before it loads anything else, which made the last query three times as fast.
- **Only the right side can be stored,** also if the left one is far smaller. The numbers only say how two texts compare if one of them is stored, but the best of several prices for a trade is found by comparing prices with each other.
- **By JSON or lists, it's still an error.**

**What's left:** `valid_to IS NULL OR t.day < valid_to` with text is checked for each row that the other condition finds.

## Tests

- Random tables and conditions, compared with DuckDB, and with a simple version that compares all pairs. All ways have to be forced with an option, since tests are small.
- Equal times, nulls, `NaN`, infinite timestamps, empty tables, and the smallest and largest numbers of a type.
- Queries on realistic data for the end-to-end suite.

## Steps

1. As-of lookups with their syntax, and the other ways to write them: done
2. The other way around, and the choice between the two: done
3. The pyramid for two inequalities: done
4. Totals without pairs: done
5. As-of joins by text, such as dates that are stored as text: done
6. Any of several equally good rows can be the match (Kuba, 2026-12-28), as long as the same query returns the same rows each time. So find out whether steps 1 and 2 get faster without the first one in the table: the place in each slot, and sorting rows with the same time.

After each step: measure, write down the result here, and report, so that it can be merged.
