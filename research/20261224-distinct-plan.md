# Distinct counts: detailed plan

For a part of [step 4](../current_status.md#4-distinct-counts-functions-and-subqueries). Kuba asked for this plan on 2026-12-24.

**Status:** Kuba agreed to it on the same day, including the [choices](#choices) at the end, and it was built on the same evening. So all 43 ClickBench queries run.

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

## Results

Measured by the agent that built it, on a busy Graviton5 with 4 cores, so these are rough. "CPU" compares the CPU time with the better of the two, which other programs disturb less.

**ClickBench,** in ms:

| | DuckDB | DataFusion | Ours | Speedup | CPU |
|---|---|---|---|---|---|
| Q5 | 46 | 57 | 21.9 | 2.1x | 2.4x |
| Q6 | 86 | 78 | 35.0 | 2.2x | 2.1x |
| Q9 | 57 | 78 | 29.9 | 1.9x | 2.6x |
| Q10 | 91 | 101 | 36.9 | 2.5x | 2.6x |
| Q11 | 23 | 25 | 8.6 | 2.7x | 2.5x |
| Q12 | 25 | 26 | 8.9 | 2.8x | 2.6x |
| Q14 | 112 | 113 | 40.3 | 2.8x | 2.9x |
| Q23 | 279 | 350 | 111.5 | 2.5x | 3.0x |

**Synthetic data,** with 20M rows, or 5M for text. All 22 queries are faster than in both, by 1.2 to 4.2x, and by 1.6 to 5.4x in CPU time:

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| All values, few different ones | 66 | 55 | 34.3 | 1.6x |
| All values are different | 194 | 245 | 54.3 | 3.6x |
| Few keys, many values | 216 | 361 | 92.5 | 2.3x |
| Many keys, few values | 304 | 442 | 128 | 2.4x |
| One key has most of the rows | 232 | 482 | 152 | 1.5x |
| Two distinct counts | 478 | 719 | 164 | 2.9x |
| `SELECT DISTINCT`, many rows | 173 | 260 | 57.6 | 3.0x |
| Text, few keys | 77 | 98 | 62.0 | 1.2x |
| Text, all pairs different | 295 | 278 | 116 | 2.4x |

Source: `cargo bench -p cli -- "distinct, "`

**What's different from the plan:**

- **Without a key, there's sometimes still a second grouping:** if other aggregates are calculated as well, or if the value can be null. If all aggregates are about the same value, its nulls are filtered out before, so that this isn't needed.
  - **There was a bug in that at first:** if the filter of the query failed for such a row, the query succeeded instead of failing. Now nulls are only filtered out early if the filter can't fail. (Fixed on 2026-12-25)
- **`SELECT DISTINCT ... LIMIT 10` stops reading** once it has enough groups, and so does `GROUP BY` without aggregates. It doesn't if a row could fail.
- **Finding out which slots of a table are used,** without a branch for each, made all kinds of `GROUP BY` faster. With only different keys, it took 56 instead of 73 ms of CPU time.

**What didn't help:**

- The same for merging and partitioning, where there are no empty slots.
- A separate grouping for the other aggregates. It saved 7 to 15% with few keys and many values, and cost up to 60% more otherwise.

**What's left:** strings of a key are copied once for every pair, which is probably why text has the smallest lead.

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
