# Reading a table only once for several subqueries

For step 13 of the [action plan](../current_status.md). Designed on 2027-01-01. Nothing is built, and the [suggestion](#what-we-suggest) is to leave it for now.

**Goal:** if several subqueries read the same table, such as six totals for a dashboard, it's only read once.

```sql
SELECT (SELECT count(*) FROM sales WHERE quantity BETWEEN 1 AND 20), (SELECT avg(paid) FROM sales WHERE quantity BETWEEN 21 AND 40)

-- becomes
SELECT count(*) FILTER (WHERE quantity BETWEEN 1 AND 20), avg(paid) FILTER (WHERE quantity BETWEEN 21 AND 40)
FROM sales WHERE quantity BETWEEN 1 AND 20 OR quantity BETWEEN 21 AND 40
```

**In short:**

- **It's below the bar.** That was 5% of a benchmark. We would get 2.4% of TPC-DS at scale factor 1, 4.1% at 10, and next to nothing in TPC-H, ClickBench and the Join Order Benchmark. In 1,146 queries of SQLStorm, it's 0.1%.
- **But single queries get 3 to 5 times as fast,** and for these, changing the plan is enough. Written by hand in the merged form, our engine as it is runs TPC-DS Q9 in 8 instead of 24 ms, and Q88 in 9 instead of 37.
- **DuckDB and DataFusion don't do it.** They read `store_sales` 15 times in Q9. Spark can, but leaves it off in most cases, because it can't tell when it makes a query slower.
- **We could tell.** The footers say how many bytes each subquery reads, alone and together. That decides 28 of 29 measurements right.

## How much there is to gain

### Reading the same column again

Counters in the reader noted each column of a row group that a query reads, and how long that took. If several scans read the same one, the longest stays, and the others could be saved. As a share of the whole time, at most:

| | On the clock | CPU time | Of that, decompressing |
|---|---|---|---|
| TPC-H | 6.6% | 8.1% | 6.1% |
| TPC-H, scale factor 5 | 7.5% | 8.2% | 7.3% |
| TPC-DS | 5.3% | 7.8% | 3.4% |
| TPC-DS, scale factor 10 | 7.3% | 8.8% | 3.6% |
| Join Order Benchmark | 3.4% | 3.9% | 2.4% |
| ClickBench | 0% | 0% | 0% |

That's what it would be if reading something for the second time cost nothing. In ClickBench, each query has a single scan, so it wasn't measured.

**It's not the same thing everywhere:**

- **TPC-DS:** most of it is subqueries that don't need each other, above all in Q9, Q28, Q88, Q44 and Q61.
- **TPC-H:** Q21 joins `lineitem` with itself. In Q17, Q18 and Q2, a grouping of a table filters the same table, so the second scan needs the result of the first.
- **Join Order Benchmark:** these are samples. Their pages are decompressed again for the real scan.

### Subqueries that could become one

These have the same tables and joins, and only differ in conditions and aggregates. If all but the longest cost nothing:

| | Queries | Saved at most |
|---|---|---|
| TPC-DS | Q9 (15 subqueries), Q88 (8), Q28 (6), Q44 (4), Q90 (2) | 3.2%, and 5.2% at scale factor 10 |
| TPC-H | Q11 | 0.6%, also at scale factor 5 |
| SQLStorm, every fourth of the open queries | 66 of 1,146 | 0.1% |
| Join Order Benchmark, ClickBench | None | 0% |

In SQLStorm, 29 of these 66 only look something up in `date_dim`, such as the latest year, which takes less than a millisecond. Only 9 of them would get more than 10% faster.

That's far less than others report. A [study at Microsoft](https://www.vldb.org/pvldb/vol20/p623-bruno.pdf) (section 5.1) found candidates in 43% of 1.1 million queries of customers. But theirs also have a grouping that's joined with its own table, and candidates aren't always faster.

### Merged by hand

The same queries in the merged form, with `FILTER`. Best of 9 runs, and 5 at scale factor 10. CPU time in brackets, all in ms:

| | As it is | Merged | Scale factor 10 | Merged |
|---|---|---|---|---|
| Q9 | 24 (99) | **8 (27)** | 139 (835) | **34 (199)** |
| Q88 | 37 (128) | **9 (24)** | 154 (900) | **30 (144)** |
| Q28 | 27 (118) | 31 (133) | 154 (987) | 159 (1,079) |
| Q28 with a [group for each part](#step-3-distinct) | 27 (118) | **17 (55)** | 150 (988) | **64 (360)** |
| Q90 | 8 (16) | 6 (11) | 15 (49) | 10 (29) |
| A dashboard with six totals over three tables of TPC-H, on the right at scale factor 5 | 17 (63) | 16 (69) | 54 (265) | 50 (293) |

All of TPC-DS takes 2,300 ms, and 7,877 at scale factor 10. So Q9, Q88 and Q90 together would save 2.0 and 3.0% of it, and 2.4 and 4.1% with Q28.

The dashboard doesn't gain anything, because its totals hardly share a column.

## When it pays off

Two to eight totals over the 6M rows of `lineitem`. CPU time in ms:

| | Apart | Merged | |
|---|---|---|---|
| 2, 4 and 8 sums of one column, for 10% of the rows each | 54, 99, 189 | 32, 34, 50 | −41, −66, −74% |
| 2 and 4 sums of different columns, filtered by the same one | 72, 118 | 52, 61 | −27, −49% |
| 2 sums of different columns, filtered by different ones | 60 | 58 | −3% |
| A sum of 10% of the rows, and another one of all | 52 | 51 | −3% |
| Each only needs another tenth of the file | 13 | 14 | +12% |
| One needs 2% of the file, and the other one all of it | 27 | 47 | **+78%** |
| 2 × `max` of a text | 36 | 106 | **+197%** |
| 2 × `count(DISTINCT x)`, for 10% and 50% of the rows each | 67, 70 | 51, 73 | −24, +4% |
| `count(DISTINCT x)` for 10% of the rows, and a sum of all | 41 | 53 | +29% |

- **Merging saves what both of them read.** How many rows pass a filter hardly matters.
- **It costs what one of them wouldn't have read.** Merged, every column is read wherever any of them needs rows.
- **`min` and `max` can be [nearly free](../research/20261228-grouping-and-sorting.md)** on their own, because footers say which row groups can have the best value. That doesn't work with other aggregates next to them.

**So the rule is to compare bytes,** which the footers know exactly, for the columns and row groups that are left after skipping:

- **Apart:** for each subquery, its columns in the row groups that it needs.
- **Merged:** the columns of all of them, in the row groups that any of them needs.

They are merged if that saves at least a tenth of the bytes. For all 29 measurements without `max` and `DISTINCT`, this is what the footers would have said, and what happened:

| | Bytes | CPU time |
|---|---|---|
| 2, 4 and 8 sums of one column, for 10% of the rows each | −50, −75, −88% | −41, −66, −74% |
| 2 and 4 sums of different columns, filtered by the same one | −32, −57% | −27, −49% |
| 2 sums of different columns, filtered by different ones | 0% | −3% |
| Each only needs another tenth, or another half of the file | +20, +33% | +12, +35% |
| One needs 2% of the file, and the other one all of it | +105% | +78% |

The only wrong decision was for two sums of different columns without any filter. Merging them would save 6%, although the bytes are the same.

With joins, the work for the joins is saved as well, so the same rule is careful enough there.

## What others do

| | What | When |
|---|---|---|
| DuckDB 2.0.1, DataFusion 56 | Nothing. Q9 has 16 scans in both, and Q88 has 32. DuckDB's [`common_subplan`](https://blobs.duckdb.org/slides/DiDi-08.pdf) only shares parts that are the same | |
| [Spark 4.2](https://github.com/apache/spark/pull/55298) | Merges totals without groups, with `FILTER`. Q9 is 3.7 times as fast, and Q28 3.4 times | If only one has a filter. With two different ones, it's off by default, because it may read files that each of them would skip |
| [Athena](https://cdn.amazon.science/24/f4/bd95d35b4a02bea58fb588d80f84/computation-reuse-via-fusion-in-amazon-athena.pdf) (sections 1 and 5) | The same, and also turns a join of a grouping with its own table into a window | By rules of thumb for each kind. All of TPC-DS gets 14% faster, with 3 TB |
| [SQL Server, a prototype](https://www.vldb.org/pvldb/vol20/p623-bruno.pdf) (sections 1, 2.2 and 5) | The most complete one, with joins and different groups. Q88 is 6.3 times as fast, Q9 5.5 times | By cost. Forced, 7 of 26 queries get slower, down to half the speed |

**Where we go further:** the others decide by rules or estimates, and we know the bytes before we start.

## Three ways to do it

| | What it could save in TPC-DS, at most | |
|---|---|---|
| **1. One query with `FILTER`s** | 3.2 and 5.2% of the time | Only the planner changes. The joins, the hash tables and the filters are shared as well |
| 2. Several pipelines over the same batch | 4.9 and 6.6% of the CPU time | Also helps different groupings, as in Q44, Q61, Q14 and Q23. But parts would have to run at the same time, which [we left out](independent-parts.md) |
| 3. Keeping decompressed pages for a second scan | 3.4 and 3.6% of the CPU time | The only one that helps TPC-H (6 to 7%) and the samples of the Join Order Benchmark (2.4%). It needs memory for whole columns, and reading them from there isn't free either |

The first one brings most of what there is in TPC-DS for the least work. The third is about other queries, so it would be a separate idea.

## The rule

A new one in `optimizer/similar.rs`, which runs before all others. It looks at all queries of a program:

1. **Find those with the same source.** Each is a total over a table, or over the same tables with the same joins. Their order doesn't matter.
2. **Split the conditions** into those that all have, and the rest.
3. **Decide by bytes,** as above. With more than two, it starts with the pair that saves the most, and adds others as long as that helps.
4. **Make a new query** with the common conditions, and with `OR` between the others. The value of each aggregate is null where its own condition isn't true, as the front end already does for `FILTER`.
5. **The old queries read a column of its result.** That has a single row, so the planner already turns it into constants.

**What has to stay right:**

- **Aggregates have to ignore nulls.** `count`, `sum`, `avg` and most others do. `array_agg` keeps them, so it isn't merged. `count(*)` becomes the count of a value that's 1 if the condition is true.
- **Nothing may fail for a row that a subquery rules out.** `CASE` and `OR` protect that, also [with 128 bits](../../crates/compiler/src/optimizer/large_decimals.rs).
- **If one subquery fails, all of them do.** That's so today as well: constants always run first, also those in a `CASE` that doesn't need them.
- **Left out** are queries with random numbers, a `LIMIT`, `EXISTS`, and everything with `min` or `max` that footers could answer.
- **Which subqueries run first** doesn't matter anymore, so the same plan comes out every time.

## Steps

If somebody builds it: each one is measured on its own with TPC-DS, TPC-H and the table above, and stays out if it doesn't help.

1. **Totals over the same table,** for constants and for subqueries in `FROM`. That's Q9 and dashboards.
2. **The same over equal joins.** That's Q88 and Q90.

Only if these two went well:

<a id="step-3-distinct"></a>
3. **`count(DISTINCT x)`.** With a `FILTER`, that's slow today. If the conditions exclude each other, as the ranges in Q28 do, their number can be a key: `GROUP BY CASE WHEN a THEN 1 WHEN b THEN 2 END`.
4. **Groups with the same keys.** A group only exists for a subquery if it has a row there, so each needs a count as well.

**Tests:** it's one more [optimization](../../crates/compiler/src/optimizer/rules.rs), so all random tests compare queries with and without it. Random statements with several totals over the same tables come on top, compared with DuckDB, and always merged or never. And a test for each row of the table above says what the planner decides.

## What we suggest

**Leave it for now.** All three ways stay below 5% in TPC-DS at scale factor 1, and SQLStorm, which is the closest that we have to what people write, hardly has such queries.

**What would change that:**

- **People who ask for many totals over the same columns of one table,** each with another condition. Then the first step alone is worth it: it's one rule in the planner, and such statements get 3 to 5 times as fast. The dashboard above isn't one of them, because its totals are about different columns.
- **Slow tables,** such as large files on S3, where reading something again costs far more than here. That wasn't measured.

## How it was measured

On a Graviton5 with 8 cores. The two tables about whole benchmarks and the queries that were merged by hand are from runs with nothing else next to them. The first runs had other programs next to them, and showed larger gains: everything took twice as long, and Q9 seemed to be 5 times as fast at scale factor 1. The table with totals over `lineitem` is about CPU time, which hardly changes with that.

The counters are in a parked commit, "Only for measuring: what each scan of a Parquet file reads". Similar parts were counted from what `--record` says about each part.
