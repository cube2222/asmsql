# Choices to review

**Goal:** Kuba is mostly hands-off while steps 2 to 13 of the [action plan](../current_status.md) are built. This lists what Claude chose in the meantime, where Kuba would normally have been asked. Each entry says what was chosen, why, and what else was possible.

What Kuba agrees to moves to [clarifications.md](../clarifications.md), and this file is deleted at the end.

## Chosen

- **An error in a condition of a `CASE` can disappear if its results are the same.** For example, in `CASE WHEN x + 1 > 5 THEN 'a' ELSE 'a' END`, nobody needs `x + 1`. That follows from the decision that errors may disappear because of an optimization. The other way would be to always calculate the condition.
- **`concat(s || (n + 1), '!')` fails if `n + 1` is too large, also where `s` is null.** Before, it didn't fail there. DuckDB fails, too.
- **A recursion such as `SELECT n + 1 FROM r` without a condition counts as endless,** although it would fail after billions of rounds, once `n` gets too large. There's no result either way. If something can fail, it first gets about 131,000 rows for that, so `n * 2` still says "out of range".
- **Expressions can only be 1,000 levels deep,** as in DuckDB. PostgreSQL still runs `x + x + ...` with 3,000. Conditions with `AND` and `OR` don't count, so there can be thousands of them.
- **A condition of an outer join that can't be calculated is only an error for rows that have a match.** So `a LEFT JOIN b ON a.k = b.k AND a.s::BIGINT > 5` works if the rows with a bad text have no match. PostgreSQL, DuckDB and DataFusion do the same.
- **A subquery is still filtered by a single table if that's a slow file,** such as CSV, but the attempt gives up after the first 20th of the table if too many rows pass. The plan was to never try it with slow files. That would have made queries slower where few rows pass, such as 22 instead of 15 ms.
- **`SELECT 'a' || (x + 1) FROM t ORDER BY y LIMIT 10` makes the text only for the 10 rows of the result,** because `x + 1` could be too large in another row, and that error doesn't count. Text that can't fail, such as `upper(name)`, is still made while reading the table. Waiting with that as well wasn't faster, because rows that can't be among the first 10 are skipped before anyway, and it took up to 40% longer with a large limit.
- **Subqueries over lists number the different lists, and not the rows,** which was the idea in the workdoc. So equal lists are only calculated once, and the same goes for long texts. Only `EXISTS` and `IN` that just look into a list number the rows. Three cases with 1.5M very short lists got slower because of that, such as 18 instead of 12 ms, and most others much faster, such as 56 instead of 2,100.
- **`~` comes after `||`, like `LIKE`,** as in DuckDB and DataFusion. In PostgreSQL, `~` comes first, so `'ab' ~ 'a' || 'b'` is `trueb` there. And `LIKE` comes before `=` now, as in PostgreSQL and DuckDB.
- **A pattern that ends with the character from `ESCAPE` is always an error.** In PostgreSQL and DuckDB, it's only one if the text matches up to there.
- **`LIKE` doesn't get a kernel for each pattern that repeats,** which was a part of the direction for calculated patterns. It would be about twice as fast at best, not counting the time for generating it. We're faster than DuckDB already in most cases, and searching for all patterns at once would gain far more. Regular expressions do get such kernels, because there it's worth it.
- **Reading JSON and CSV counts towards the memory limit,** as for Parquet. So a file with very long lines can fail now, where it worked before.
- **The process keeps at most 1 GB of freed memory, plus twice what the largest query has needed.** Before, it could keep any amount, and grew with every run of some queries. About every third run of such a query takes 20 to 30 ms longer now. Another way would have made many queries about 10% slower.
- **Decimal constants become the closest float.** Before, one with more than 15 digits could become the float next to it, and then `x = 25240886.583138626` didn't find that number. Decimal columns that are cast to floats still round like before, so the two can differ in the last digit.
- **`arg_max` and `row_number() = 1` take the first row in the table if several have the same key.** In DuckDB, it's any of them, and changes between runs. It costs 0 to 3% if many rows have the same key. If hardly any have, it's 8 to 12% with 100 to 1,000 groups, and up to 7% with more. The rule is that it may cost about 10%.
- **`count_if` of no rows is 0,** like any other count. In DuckDB, it's null.
- **`DISTINCT ON (a) ... ORDER BY b` works,** as in DuckDB. PostgreSQL and DataFusion only allow it if `a` comes first in the order.
- **A broken regular expression is an error right away if it's a constant,** even if the table is empty. If it's calculated, it's only one for rows that need it.
- **If several conditions of a filter could fail, they run in the order in which they're written.** So one of them can still fail for a row that a later one would have ruled out. If only one of them can fail, that never happens. The other engines can also fail there.
- **A join key that's a text and can't be calculated can fail the query,** even if an earlier condition about another table rules that row out. Keys that are numbers already work like that, as decided for errors in keys.
- **A subquery within a name from `WITH` that's used several times is calculated once and stored,** like the name itself. If a `UNION ALL` is used several times, each use reads its tables again, but only up to 100 tables, or four times as many as the statement has. Beyond that, its rows are stored, which takes memory.
- **An interval with months can't be a column of a result,** such as `SELECT age(a, b)`, because months have different lengths. Adding it to a date, comparing it and `extract(year FROM age(a, b))` work. That's going to work once intervals keep their parts, which Kuba has decided.
- **`date_diff('week', a, b)` counts Mondays.** DuckDB 2.0.1 counts how often seven days are over, but its documentation and its developers say that it should be Mondays.
- **The 21st century starts with 2001,** as in PostgreSQL. In DuckDB's `date_trunc` and `date_diff`, it's 2000.
- **`approx_count_distinct` is exact with groups, or below 8M rows.** Otherwise, it's an estimate that's usually off by 0.81%, because that's much faster there: 70 instead of 343 ms for 100M different numbers.
- **`approx_quantile` is always exact,** because that's faster than the approximate one in DuckDB. As there, the result has the type of the values, so the one between 1 and 2 is 2.
- **Quantiles go by the fraction as it's written.** So `percentile_disc(0.07)` of 1 to 100 is 7. In PostgreSQL, it's 8, because 0.07 * 100 is a bit more than 7 with floats.
- **`quantile_cont` of decimals is a float,** like `median` and `avg`. In DuckDB, it's a decimal.
- **A quantile below 0 is an error.** In DuckDB, `quantile_cont(x, -0.3)` counts from the end.
- **`mode` takes the first value in its order if several come equally often,** as in PostgreSQL. In DuckDB, it can be any of them.
- **`corr` is null if one side is always the same,** as in PostgreSQL and DataFusion. In DuckDB, it's `NaN`.
- **In `SELECT a + 1 AS b, b * 2`, a column called `b` still comes first,** also one of the query around it. So a query from PostgreSQL means the same with us. DuckDB takes the new name instead of a column of the query around it.
- **Constants are keys in `GROUP BY ALL`,** as in DataFusion. So `SELECT 5, sum(x) FROM t GROUP BY ALL` returns nothing for an empty table, and in DuckDB a row.
- **`0x1F` is 31,** as in PostgreSQL. DuckDB returns 0, with the name `x1F`.
- **`hash(x)` returns other numbers than DuckDB,** and 62 bits instead of 64, because we have no unsigned integers yet.
- **Timestamps with `Z` or an offset in CSV and JSON files have a time zone now.** Before, they were read as timestamps in UTC. So `t > '2024-07-01'` means midnight in the zone of the machine now, and they're printed with an offset, such as `+02`. DuckDB does the same. The same goes for Parquet columns that are marked as UTC. On a machine in UTC, only `+00` is new.
- **A day in `time_bucket(INTERVAL '1 day', t)` starts at local midnight,** like in `date_trunc`. In DuckDB, it starts at midnight in UTC.
- **`'+02:00'` can't be used as a time zone,** because it means the opposite in PostgreSQL and DataFusion. Only names such as `Europe/Warsaw` work.
- **`'...'::TIMESTAMP` ignores an offset in the text,** as in PostgreSQL and DuckDB. So `'2024-07-01 12:00+02'::TIMESTAMP` is 12:00. Before, it was 10:00, in UTC.
- **A window over days with a time zone is an error if the zone changes its clocks,** such as `RANGE BETWEEN INTERVAL '7 days' PRECEDING AND CURRENT ROW`. Hours work, and so does casting to `TIMESTAMP` first.
- **`ASOF JOIN` with `MATCH_CONDITION` keeps rows without a match,** as in Snowflake, where that syntax is from. With DuckDB's `ASOF JOIN ... ON`, they're left out, as in DuckDB.
- **If several rows are equally good in an `ASOF JOIN`, it's the first one in the table.** In DuckDB and Snowflake, it can be any of them.
- **`ASOF JOIN` by text is an error.** DuckDB allows it, but it's hardly ever needed.
- **`generate_series` over dates returns timestamps without a time zone,** as in DuckDB and DataFusion. In PostgreSQL, they have one.
- **`SELECT generate_series(1, 3)` is a list,** as in DuckDB. In PostgreSQL, it's three rows. In `FROM`, it's always rows.
- **If clocks are set forward at midnight, only that day of a series starts at 1:00.** In PostgreSQL and DuckDB, all days after it do as well.
- **A series that would make more than 280 trillion values is an error right away,** unless the query may not need all of them.
- **If two items in `SELECT` have the same name from `AS`, it's always the last one that's meant,** as in DuckDB. Before, `ORDER BY` took the first one. In PostgreSQL, it's an error.
- **`strptime` and `to_date` need texts that fit the format as a whole.** PostgreSQL ignores what comes after the date, and takes missing parts as the first ones, which hides mistakes. DuckDB does the same as we do.
- **`to_char`, `to_date` and `to_timestamp` take both kinds of formats:** with a `%`, it's one as in C, such as `%Y-%m-%d`, and otherwise one as in PostgreSQL, such as `YYYY-MM-DD`.
- **`YYYY-MM-DDTHH24:MI` gives `2024-03-05T16:06`.** PostgreSQL takes the `TH` in there as an ending, as in `5th`, and prints `2024-03-05THH24:06`.
- **An `ASOF JOIN` stores the left table if the right one has at least 32 times as many rows.** That takes far less memory, such as 170 instead of 554 MB for 1,000 trades and 10M prices. Close to that limit, it takes about 1.3 times the CPU time, for less than half of the memory.
- **A constant counts as the time in an `ASOF JOIN` if it has a name,** such as `p.day <= a.cutoff` where `cutoff` is the same for all rows. `p.day <= DATE '2024-01-01'` stays an error, as in DuckDB.

## Waiting for Kuba

Nothing yet.
