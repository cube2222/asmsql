# Distinct counts: detailed plan

For a part of [step 4](../current_status.md#4-distinct-counts-functions-and-subqueries). Kuba asked for this plan on 2026-12-24.

**Status:** Kuba agreed to it on the same day, including the [choices](#choices) at the end. One agent builds it since then.

**What it's for:** 8 of ClickBench's 43 queries need `COUNT(DISTINCT x)`, and they are the last ones that don't run. TPC-H's Q16 needs it as well, next to other things.

## The idea

**A distinct count is two groupings.** The first one finds all different pairs of key and value, and the second one counts them for each key:

```sql
SELECT region, COUNT(DISTINCT user) FROM t GROUP BY region
-- is the same as
SELECT region, count(user) FROM (SELECT region, user FROM t GROUP BY region, user) GROUP BY region
```

**We already have the expensive part.** The first grouping is an ordinary `GROUP BY`, which is one of our [biggest leads](20261223-grouping-results.md#against-duckdb-and-datafusion). Best of at least 4 runs in ms on a Graviton5 with 4 cores, over 10M rows from ClickBench. Another agent was working on the same machine, so these are rough:

| Query | DuckDB | DataFusion | Our first grouping |
|---|---|---|---|
| Q5, `COUNT(DISTINCT "UserID")` | 40 | 43 | 18.9 |
| Q6, the same for text | 72 | 61 | 29.1 |
| Q9, users by region | 56 | 67 | 23.1 |
| Q10, the same with a sum, an average and a count | 84 | 88 | 29.4 |
| Q11, users by phone model | 19 | 20 | 6.8 |
| Q14, users by search phrase | 102 | 90 | 23.9 |
| Nearly all pairs are different | 119 | 130 | 44.2 |

**The second grouping should add little.** It only sees each pair once, and there are fewer keys than pairs. This is an expectation, and not measured yet.

## How it works

1. **The first grouping runs as it does today:** a small table in each thread, partitions, and then each partition is merged by one thread. Its key is the key of the query together with the value.
2. **As soon as a partition is merged, its pairs go into the second grouping,** in the same thread, while they are still in the cache. The second one has a table in each thread and partitions as well.
3. **Then the second one is merged,** and `HAVING`, sorting and `LIMIT` come after it as usual.

**Large groups are no problem.** Partitions are chosen by the hash of the whole pair, so the values of a very common key are spread over all threads.

**Without a key,** there's no second grouping. The result is how many pairs there are, which each thread knows after merging its partitions.

**Other aggregates** in the same query, such as `sum(y)`, are calculated for each pair first, and then added up for each key. Our groups can be merged in this way already.

**Several distinct counts** in one query, such as `COUNT(DISTINCT a), COUNT(DISTINCT b)`, get a first grouping each, which all read the same batches. They meet in the second one. The other aggregates only go through one of them.

**Statistics:** if the footer or the bounds show that a value can't repeat within a group, nothing changes for now. That could be used later.

## Another way that we don't plan

**A set of values for each group,** which grows with the group. With many small groups, that's a lot of tiny tables, and with a huge one, a single set that all threads need. Two groupings avoid both, and need hardly any new code that has to be fast.

## What comes with it

- **`COUNT(DISTINCT x)`,** for values of all types, and also for expressions such as `COUNT(DISTINCT x + 1)`.
- **`sum`, `avg`, `min` and `max` with `DISTINCT`,** which only differ in the second grouping. For `min` and `max`, `DISTINCT` doesn't matter.
- **`SELECT DISTINCT`,** which is a `GROUP BY` of all columns.
- **Grouping the result of another grouping** then works in the engine. Subqueries with `GROUP BY` in `FROM` need the same, as in TPC-H's Q13.

**DuckDB and DataFusion agree** on the details, so we do the same: nulls don't count, but `SELECT DISTINCT` returns one. `NaN` is equal to itself, and 0 to -0. Without any rows, the count is 0. (Tried on 2026-12-24 with DuckDB 2.0.1 and DataFusion 56.0.0)

**Not included:** `COUNT(DISTINCT a, b)` with several columns, approximate counts, and `FILTER`.

## Who builds it

One agent. It mostly changes grouping (`build/groups.rs`, `build/states.rs`, `runtime/src/groups.rs`), which [joins](20261224-joins-plan.md) don't touch. Both change the front end and `lib.rs`, so merging them takes some care.

## Testing

- **Random queries against DuckDB:** with and without keys, with one or several distinct counts next to other aggregates, nulls, all types, and `HAVING`, sorting and limits after them.
- **The same with every strategy forced,** as for [grouping](../current_status.md#the-second-slice): tiny tables, partitions that are always split, and bad hashes.
- **Uneven data:** one key with nearly all rows, one value with nearly all rows, and all pairs different.

## Goals

- **All 43 ClickBench queries run,** and the 8 new ones are faster than in both DuckDB and DataFusion.
- **It's also faster on synthetic data,** with few and many keys, few and many values per key, and skew.
- **Queries without `DISTINCT` don't get slower.**

## Choices

Kuba agreed to all of these:

1. **Two groupings,** instead of a set for each group.
2. **`SELECT DISTINCT` and the other aggregates with `DISTINCT` are included,** as they're nearly free.
3. **Start now, next to the base for joins,** instead of waiting for it. Both change the front end, but otherwise they hardly overlap. The remote machine has enough room for two agents.
