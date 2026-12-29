# Groups with a `LIMIT`, by their keys

Designed on 2026-12-29. It comes from ClickBench Q18, where ClickHouse takes 15 ms on 32 cores and we take 81, although we're faster in most others. (Kuba)

**Goal:** if only the first groups by their keys are needed, we skip the rows of all others as early as possible.

```sql
SELECT day, count(*), sum(price) FROM sales GROUP BY day ORDER BY day DESC LIMIT 7    -- the last days, which is common
SELECT "UserID", "SearchPhrase", count(*) FROM hits GROUP BY 1, 2 LIMIT 10            -- a first look at some data
```

**What we do today:** all groups are made and counted, and then nearly all are thrown away. For plain rows, we already skip. These are ms with other jobs running:

| | Plain rows | Groups |
|---|---|---|
| The 10 smallest `UserID`s of 10M rows | 12.5 | 52 |
| The last 7 days of 14M sales | 8 | 35 |

## What others do

- **ClickHouse** keeps the best keys that each thread has seen so far, and skips rows with worse ones. Threads share the best limit, and row groups in Parquet are skipped by it as well. Without an `ORDER BY`, it acts as if there were one by all keys. It stops trying if under 10% of the first 65,536 rows are skipped. (Its settings `enable_group_by_top_k_optimization` and `group_by_top_k_optimization_observation_rows`, tried in 27.1.1. On 10M rows of ClickBench, Q18 takes about 50 ms with it, and 180 without.)
- **DuckDB and DataFusion** seem to make all groups in Q18, going by their times. Look into their code before writing that anywhere else.

## Why it's right

The limit is the key of the 10th best group so far. It only gets better, and it's never better than the 10th best of all groups. So no row of a group in the result is ever skipped, and all counts are exact. Rows with the same key as the limit have to stay.

## How it runs

1. **The limit,** as for [plain rows](../architecture/grouping-and-sorting.md#how-limit-min-and-max-avoid-work): threads share it, generated code compares each row with it, and the scan starts with the best row groups and skips those that can't have a match.
2. **It comes from new groups only.** A row of a group that's already there can't change it. So each thread only looks at the keys that its table has just added. With few groups, that costs nothing, and nobody has to find out whether it's worth it.
3. **Only the first key of the order is compared** in the scan. That's before the other columns are read, such as the text in Q18.
4. **Groups that are worse than the limit** can stay in the tables until the end. They only take memory, and there are few once the limit is good.

**Here we go further than ClickHouse:** the check is a part of the generated filter, so columns that come after it aren't decoded for the rows that it skips. It works for all file formats and sources, and also through joins: if the key is a column of one table, that one's scan skips.

## When it applies

- **`GROUP BY` with `ORDER BY` and `LIMIT`,** if the order starts with a key of the groups. Further ones can be anything, as in `ORDER BY day, count(*) DESC`. Then the limit is only about the first key, and rows with the same one stay.
- **Without an `ORDER BY`,** as if there were one by the keys. Which key comes first is our choice, for example a number that has statistics. We never pick groups by how much of the file they let us skip: these mostly have few rows, so somebody who looks at them would be misled. (Kuba)
- **Also with** `WHERE`, `OFFSET`, `DISTINCT` with aggregates, expressions as keys, nulls, both directions, and texts as the first key.
- **Not with** `HAVING`, `GROUPING SETS`, or anything else between the groups and the `LIMIT` that leaves out groups. `ROLLUP` could work, but isn't worth it.
- **`SELECT DISTINCT ... LIMIT`** without aggregates already stops at the first rows that are enough, which is better.

## Tests

- **Against DuckDB,** with an order: random tables with few and many groups, nulls, equal first keys, all types as keys, `OFFSET`, joins, and limits larger than the number of groups. In all ways of grouping (`all_grouping_engines`), with small batches and row groups.
- **Without an order:** every returned group has to have the same totals as in the full result, and there have to be as many as asked for.
- **That it skips something:** a sorted file, where all but a few row groups aren't read. The record of the query should say so.

## Measure

- Both queries at the top, for sorted, partly sorted and random keys, with 10, 1,000 and 100,000 as the `LIMIT`, and with 5, 10,000 and 10M groups. Nothing should get slower than today.
- ClickBench Q18, and all other groups in our benchmark.
