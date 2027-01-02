# Joins and subqueries

What we read, measured and tried about joins, subqueries and recursion. How they work is on the [architecture page](../architecture/joins-and-subqueries.md), and how fast they are in the [benchmarks](../benchmarks.md).

**About the numbers:** they're from 2026-12-24 to 27, on a Graviton5 with 4 cores that was mostly busy with other work, so they're rough. DuckDB is version 2.0.1, and DataFusion 56.0.0.

## The order of joins

### What a bad one costs

- **At least 38 times as long:** TPC-H's Q5 takes DuckDB 39 ms, and with random orders 425 to over 1,500, where we stopped.
- **If the largest table isn't stored, nearly all orders are fine.** The exception in Q5 is to join customers with suppliers from the same country, which makes about 60M rows. So keys should hardly repeat.
- **"The largest" has to mean what's left.** In Q9, `lineitem` has 6M rows, but only 319,000 are for the right parts. All 1.5M `orders` are left. It's similar in Q8, Q12 and Q14.

### Samples compared with estimates

How many rows are left, from 2,048 rows at 8 places of the table:

| | DuckDB expects | Our sample | Really |
|---|---|---|---|
| `p_name LIKE '%green%'` | 40,000 | 11,621 | 10,664 |
| `p_retailprice > 2000` | 40,000 | **0** | **4,950** |
| `lineitem`, only green parts | No filter for that | 315,392 | 319,404 |

- **DuckDB assumed that 20% are left** after any filter on `part`.
- **Samples help most with other tables,** as in the last row. Their keys are looked up in those that are finished.
- **They miss rows that are close together,** such as high prices. So ours have 64 places now.
- **They are nearly as good as exact numbers,** which only made the Join Order Benchmark 3% faster.

### How good our orders are

CPU time compared with the best order that we found. We tried every table as the last one, and 12 random orders, so there could be better ones:

| | Joins | All together | 9 of 10 are below | Over 1.5x |
|---|---|---|---|---|
| TPC-H | 9 | 1.05 | 1.10 | 0 |
| **TPC-DS** | 163 | 1.07 | 1.22 | 2 |
| Join Order Benchmark | 113 | 1.11 to 1.14 | 1.42 to 1.50 | 9 |
| **New synthetic ones** | 42 | 1.20 | 1.28 | 2 |

- **It doesn't look overfitted.** The rule was developed with the Join Order Benchmark at hand. The two in bold were only added afterwards, and do about as well.
- **Samples cost more than wrong orders.** In the second half of the Join Order Benchmark, our orders alone take 1.05 times as long as the best ones, and samples add another 8%.
- **A weakness:** if three tables have the same key, and a filter leaves at least 90% of the rows, we take 1.5 times as long.
- **The rule works in another engine, too.** With our orders, DuckDB took 0.87 times as long for the Join Order Benchmark as with its own, on average.

Source: `cargo bench -p cli --bench orders`

### When joins form a cycle

One key has to be left out, and compared later. TPC-DS Q59 joins the sums of two years by week, and by the id of the store, which each sum only has through another table. Looking up only the week gives 200 pairs for each row. Once a row has found its only match in a table, it also has that one's keys, so the id can be a part of the next lookup. In a small copy of Q59, that takes 9 instead of 32 ms of CPU time. TPC-DS Q72 takes 136 instead of 190, Q85 59 instead of 75, and the others in TPC-DS, TPC-H and the Join Order Benchmark as long as before. (Graviton5 with 8 cores, 2026-12-29)

**A table can be stored twice,** and then it has to get the longer key the second time. With more data, Q72 first stores the sales by order, so that they can filter the returns for its outer join. Until 2027-01-02, it then only stored them by item. So each row of the inventory was compared with all sales of its item, and only then by week. At scale factor 10, it now takes 246 instead of 366 ms. (Graviton5 with 8 cores)

**What would help Q72 even more** is to read only the weeks that the sales have: 108 ms, if the query says so itself. Most of `inventory` is skipped then. But that's a filter by another key than the one that a table is looked up by, which [few queries could use](#tried-and-dropped).

### What's from papers, and what's our own

- **All lookups before any copies:** proven for joins without cycles by [Umbra's authors](https://db.in.tum.de/~birler/papers/diamond.pdf).
- **Smaller tables filter larger ones:** from [predicate transfer](https://arxiv.org/abs/2502.15181). If all tables filter each other first, the worst random order took at most 1.6 times as long as the best.
- **Looking up samples in other tables:** from [Leis et al. 2017](https://www.cidrdb.org/cidr2017/papers/p9-leis-cidr17.pdf), with indexes.
- **Our own:** going by what's left *after* filtering, no filters back from the last table, and most of all, **a simple rule instead of a search.** We don't know of anybody who has published this combination.

**Two warnings from papers:**

- **Plans that store all tables but one** took up to 6.8 times as long as the best ones. ([Leis et al. 2015](https://www.vldb.org/pvldb/vol9/p204-leis.pdf), table 2) But their tables weren't filtered by smaller ones first. With that, it didn't happen to us.
- **Filters that don't help** made at least 28% of the queries in a large benchmark more than 10% slower. Giving up on them brought that down to 2%. ([Qiao et al. 2026](https://www.vldb.org/pvldb/vol19/p1278-qiao.pdf))

### Why other engines don't do this

- **Filtering all tables by each other is from 1981,** but cost too much before Bloom filters. ([Zhao et al. 2025](https://arxiv.org/abs/2502.15181), section 2.2) DuckDB has an [extension](https://duckdb.org/community_extensions/extensions/robust) for it now.
- **Most fix the whole plan before they start,** so better numbers come too late. For us, waiting is cheap, because each pipeline is compiled on its own.
- **Samples used to be expensive.** On a hard disk, 10 random rows took 30 ms. ([Leis et al. 2017](https://www.cidrdb.org/cidr2017/papers/p9-leis-cidr17.pdf))

### When the rule isn't enough

- **Cycles where every key repeats often,** such as triangles in a graph. Umbra's authors have [an operator](https://db.in.tum.de/~birler/papers/diamond.pdf) for that.
- **The last table only needs a few rows of a large one.** A filter in the other direction would help.
- **Slow filters.** The rule counts rows, but `LIKE` on 4M names is cheaper once other tables have removed most of them.

## Kinds of tables

Time for a lookup in ns, on one thread, if all keys match:

| | Few keys | 1M keys |
|---|---|---|
| Subtracting the smallest key | 0.5 | 0.5 to 0.8 |
| Bitmap that counts | 1.3 | 2.9 |
| Hash table with the keys in it | 3 | 4.7 |
| Hash table with parts of the hash | 3.5 | 5.8 |

- **Storing a row takes 10 to 50 ns,** so several times as long as looking one up.
- **Why a bitmap and not an array,** as in [DuckDB](https://github.com/duckdb/duckdb/blob/v2.0.1/src/execution/operator/join/perfect_hash_join_executor.cpp) and DataFusion: for 1M keys with 8 numbers for each, it took 6.5 ns and 2 MB, and an array 8.6 ns and 33 MB.
- **Why the Bloom filter is separate:** [Umbra's table](https://db.in.tum.de/~birler/papers/hashtable.pdf) has a tiny one in each slot. In our version of it, a lookup took 5.2 ns if 1% of the keys match, and 12.4 if all do. Our table took 8.2 and 8.1, and with a separate filter 2.1 and 11.0. So it's best to have one that can be turned off.

**What else paid off:**

- **Looking up only the unique part of a key,** as the id in `tenant = ... AND id = ...`: 41 instead of 74 ms for 10M rows and 3M keys. With text as the other part, it saved nothing.
- **Grouping by the row of a stored table** instead of its texts: 4.6 instead of 12.3 s of CPU time for 72 synthetic queries. The hard part is to guess how many rows there are to group. A calendar has 73,000 days, but `inventory` only 1,821 of them. So we go by the range of keys in the last table.
- **Reading small tables at the same time:** 5 to 15% for most queries of TPC-DS that we looked at.

- **Conditions about one side of an outer join as a part of its key,** such as `a.k < 2` in `a LEFT JOIN b ON a.k < 2`. With 300,000 rows on both sides, that takes 6 ms. DuckDB 2.0.1 takes 21.5 s, because its `EXPLAIN` shows a join that compares all pairs. With `a.three = b.three AND a.k < 6`, where a third of the rows has the same key, it's 7 ms and 18.9 s. If every row only has one match, it saves less: joining `lineitem` with `orders` got 1.3 to 1.5 times as fast. (2026-12-28)
  - **It doesn't help** if a condition is about both sides, and can overflow, such as `a.k + b.k < 4` with 64 bits. Without an equality, that still compares all pairs.

## Tried and dropped

- **Splitting both sides into partitions** was never the fastest, with 7.8 to 27.5 ns per row. In Umbra, it clearly won for only one of TPC-H's 59 joins. ([Bandle et al. 2021](https://db.in.tum.de/~bandle/papers/bandle-partitionVsNonPartition.pdf))
- **Several small lookups in one kernel.** For three tables, that takes 2.7 ns per row. Separate ones take 3.4 if all rows pass, 5.4 if 90% pass each one, 2.8 with 50%, and 1.4 with 10%. So it only pays off if most rows pass.
- **Filters by other keys of a finished table** than the one that it's looked up by. Only 5 of TPC-DS's 99 queries and 0.6% of SQLStorm's could use that.
- **Counting how long a table takes to read,** by its size or for slow filters. One query got 3 times slower.
- **Checking all keys for errors,** even in rows that another table rules out. Then no row groups can be skipped, and one join took 76 instead of 4.6 ms of CPU time.
- **Prefetching addresses that don't exist** made keys without a match 8 times slower.

## Subqueries

### What papers say

- **Running a subquery for each row is hopeless.** TPC-H's Q4 took HyPer 158 s like that, and 7 ms as a join. ([Neumann and Kemper 2015](https://dl.gi.de/items/137d6917-d8fe-43aa-940b-e27da7c01625), section 5)
- **One method works for every query:** collect all different values that the outer rows pass in, calculate the subquery for all of them at once, and join the result. With an equality, it can group by its own column instead, but then it also calculates groups that nobody needs. (Sections 3 and 4)
- **Nested ones have to be handled from the outside in.** Otherwise, the values of all levels are combined. One query ran out of 120 GB in Umbra, and took 33 ms after that was changed. ([Neumann 2025](https://dl.gi.de/items/b9df4765-d1b0-4267-a77c-4ce4ab0ee62d), sections 2.3 and 5) In our own test with four levels, grouping by own columns made 394,813 rows on the third one, instead of 144,190. So we don't do that if a level further in uses the outer row.

### Who can do what

- **CockroachDB and SQL Server** have lists of rules. What these don't cover runs once per row, such as some queries with `DISTINCT` or groups.
- **Materialize** found the general method on its own, because its engine can't run anything once per row. ([One of its developers](https://scattered-thoughts.net/writing/materialize-decorrelation), 2021, also about the two above)
- **Umbra and DuckDB** use the general method. Of 40 kinds that we tried, DuckDB only rejected `(k, x) = (SELECT ...)`.
- **DataFusion** rejects many, such as values without an aggregate or an equality, and `LIMIT` for each outer row.

**TPC-H and TPC-DS don't test the general method.** All of their subqueries that depend on the outer query have an equality with it. Only `EXISTS` sometimes has a `<>` as well.

### When outer tables should filter a subquery

A subquery that groups 10M rows by 1M keys, in ms, by how many of the keys the outer query needs:

| Keys | No filter | 0.1% | 10% | 30% | 50% | All |
|---|---|---|---|---|---|---|
| Close together | 33 | 13 | 17 | 24 | 28 | 37 |
| Far apart | 40 | 19 | 28 | 42 | 53 | 72 |
| Text | 79 | 40 | 54 | 77 | 105 | 170 |

- **It pays off up to about a third of the keys,** or [less](../../crates/compiler/src/optimizer/outer_first.rs) with fewer than 2,000 groups.
- **A wrong choice isn't a disaster,** with a factor of about 2 in both directions, except with few groups.

**With few groups, a lookup costs more than it can save** (2027-01-01). Since groups are made by the codes of a dictionary, adding a row to one of a few hundred takes about 1 ns. A lookup takes 4, so it's a loss even if only 1% of the rows are left. CPU time in ms with and without the filter, for the 6M rows of `lineitem` and by how many of them are left:

| Groups | What's calculated | 1% | 10% | 30% | All |
|---|---|---|---|---|---|
| 84 months | `count(*)` | 33, **16** | 63, **34** | 73, **36** | 75, **21** |
| | 4 sums | 59, 57 | 95, **74** | 110, **77** | 115, **60** |
| | A text | **33**, 72 | **69**, 90 | 86, 93 | 106, **75** |
| 10,000 suppliers | `count(*)` | 35, 30 | 39, 32 | 47, **34** | |
| | 4 sums | **63**, 79 | **69**, 80 | 87, 84 | |
| 200,000 parts | `count(*)` | **64**, 92 | **79**, 99 | 105, 112 | |
| | 4 sums | **92**, 144 | **114**, 147 | **141**, 159 | |
| 1.5M orders | `count(*)` | **66**, 100 | **78**, 111 | 111, 126 | |
| | A text | **69**, 161 | **90**, 175 | **129**, 188 | |

- **A simple formula fits all 60 measurements:** in ns for each row, a group takes 1, 2 from 2,000 groups on, and 8 from 100,000 on. Each number that's added up takes 1 more, and each text 8. A lookup takes 4, and then 3 more for each row that's left.
- **It matters for dashboards,** which join several groupings by month. We filtered the later ones by the months of the first, although all rows have one of them. That took 121 instead of 42 ms of CPU time, and 64 instead of 35 by a text with 7 values.
- **What's still worth it with few groups:** leaving out whole row groups, for example if a file is sorted by time.

### Over a list from the outer row

**With the list as the key, time goes with the square of its length.** In `(SELECT max(v) FROM unnest(g.l) AS u(v))`, each value of the list gets a row, and all of them are grouped by the whole list. For one list, in ms and MB:

| Values | Function | By the list | By a number | DuckDB |
|---|---|---|---|---|
| 10,000 | `count(DISTINCT v)` | 129, 803 MB | 3.5, 31 MB | 5, 130 MB |
| 20,000 | `count(DISTINCT v)` | 313, 3,495 MB | | |
| 80,000 | `count(DISTINCT v)` | Not tried | 5.7, 63 MB | 9, 141 MB |
| 80,000 | `max(v)` | 3,100, 37 MB | 3.9, 36 MB | 6, 131 MB |

- **DuckDB numbers the outer rows,** but only if one of the values is a list. ([`PerformDuplicateElimination`](https://github.com/duckdb/duckdb/blob/v2.0.1/src/planner/binder/query_node/plan_subquery.cpp)) So a list that's in many rows is calculated again for each.
- **For long texts, it still has the problem.** `count(DISTINCT w)` over the 40,000 words of a text took 71 s and 5.7 GB. For 10,000, it was 138 ms, and ours takes 4.
- **We number the different values instead,** so equal ones are only calculated once. That costs looking up each list twice per outer row.
- **Subqueries within each other** can use the same number. Subtracting the smallest value of a list from each of its 10,000 values takes 4 ms and 30 MB, and DuckDB 503 ms and 3 GB.
- **If one needs all pairs of values,** each of them still gets a copy of the list. With 5,000 values, that's 69 ms and 223 MB, and with 10,000, 2 s and 806 MB. DuckDB needs 0.8 s and 3.9 GB for the latter. We don't know why the time grows that much there.

**Which one is better depends on how many are equal.** For 1.5M lists with 3 values each, in ms:

| | By the list | Different values | Rows | DuckDB |
|---|---|---|---|---|
| `max(v)`, all different | 2,100 | 55 | | 461 |
| `max(v)`, 70 different ones | 18 | 11 | | 448 |
| `EXISTS`, all different | 23 | 25 | 11 | 445 |
| `EXISTS`, 70 different ones | 10 | 11 | 10 to 12 | |
| `v % 10 = k % 10` with `IN`, all different | 43 | 47 | 18 | |
| The same, 70 different ones | 12 | 15 | 18 | |

So `EXISTS` and `IN` number the rows if they only look into a list, and all others the values. For values that are mostly different, numbering rows could also be faster for all others. We haven't tried that, because it would have to be decided from the data.

(Graviton5 with 8 cores, 2026-12-28. The column for DuckDB with `EXISTS` is for a similar condition)

**No join is faster still.** Since 2027-01-01, most of these subqueries become functions of the list. CPU time in ms, for 15M values:

| | 1 value in each list | 5 | 1,000 | DuckDB with 5 |
|---|---|---|---|---|
| `ARRAY(SELECT x + 1 ...)` | 567 → 301 | 883 → 142 | 182 → 99 | 7,898 |
| `ARRAY(SELECT x ... ORDER BY x)` | 548 → 270 | 1,560 → 133 | 897 → 238 | 15,368 |
| `SELECT sum(x) ...` | 547 → 156 | 659 → 62 | 115 → 34 | 5,701 |
| `SELECT sum(x) ... WHERE x > 3` | 548 → 304 | 661 → 140 | 115 → 93 | 7,193 |
| `SELECT count(*) ...` | 544 → 49 | 642 → 22 | 111 → 13 | 5,993 |
| `SELECT string_agg(x, ',') ...` | 586 → 252 | 960 → 94 | 319 → 171 | 7,788 |
| `EXISTS (... WHERE x = 'w7')` | 347 → 89 | 147 → 34 | 191 → 82 | 4,187 |
| `z IN (SELECT x ...)` | 567 → 190 | 203 → 69 | 90 → 35 | 55,207 |

- **Keys with values,** as Google Analytics stores them in BigQuery: with 2M events of 3 to 5 parameters, `(SELECT p.value FROM unnest(params) AS u(p) WHERE p.key = 'page')` takes 147 ms, and took 761. DuckDB takes 6,867.
- **With numbers, each row was stored together with its list.** For 1M rows that share 10 lists with 1,000 values after a join, that needed more than 7 GB. Now it's 49 MB, and 0.5 s of CPU time with a regular expression.
- **If lists repeat, numbers had one advantage:** each different list was only calculated once. With 70 different ones in 500,000 rows, `ARRAY(SELECT upper(x) ...)` took 92 ms with the join, and 192 as a function. So a batch calculates equal lists only once now, if the first 128 rows show that it pays off. That's 67 ms, and it also helps `list_transform`, `list_filter` and `list_sort`.
- **What's still slower:** if there are thousands of different lists, and each comes many times, a batch of 2,048 rows hardly has one twice. With 2,000 different ones in 3M rows, `upper` takes 210 ms in place of 158. All other forms are at most 5% slower there, and most are faster.

### With an inequality

**A single one doesn't need pairs.** For `(SELECT sum(t.x) FROM t WHERE t.y < o.y)`, we sort the outer values, add each row of `t` to the first one that it counts for, and at the end each group to the next one. With 1M rows in `t` and 5,000 outer ones, that takes 29 ms. All pairs take 3,174, and DuckDB 15,525. With 2 outer rows per key, pairs are faster (23 against 36 ms).

**Finding where a range ends** is faster with a plain search for each row if there are few rows for each key, and in other ways if there are many. CPU time of the plain search, compared with what we do:

| Rows for each key | One inequality, and hardly any row matches | Two, in any order | Two, in the order of time |
|---|---|---|---|
| 9 | -14% | | |
| 14 to 16 | -3 to -9% | +5% | +8% |
| 64 | | +8% | +21% |
| 141 | -4 to -7% | | |
| 256 | | +40% | +68% |
| 1,024 | | +70% | +113% |

If it's always near one end of the range, as in the second column, the CPU can predict the plain search. Nobody knows that before, so we leave it as it is. (4 to 14M stored rows, Graviton5 with 8 cores, 2027-01-02)

**For two,** DuckDB has a [join](https://duckdb.org/2022/05/27/iejoin) that sorts both tables, and goes through one of them with a bitmap of the other one's rows. We only sort the smaller one, and find its matches with a [pyramid of the largest numbers](../architecture/joins-and-subqueries.md#how-a-join-runs). For 5M sessions and 2,000 incidents, that takes 222 ms of CPU time, and DuckDB 4,665. If one more incident lasts all month, it's 286 against 65,051. (Graviton5 with 8 cores, 2026-12-28)

**Filters on text of several tables** have to come before the pairs, also if these tables are within a `WITH`. SQLStorm's `tpch/26230` takes 8 ms like that, and didn't finish within 30 s before.

**Pairs that other tables would repeat are compared first,** in a query of their own. In `nation LEFT JOIN customer ON c_name LIKE '%' || n_name || '%' LEFT JOIN orders ON ...`, each nation would be compared with all customers again for each of its orders. SQLStorm's `tpch/1713` has this shape. It takes 0.17 s now, and DuckDB 0.43. Before, it didn't finish within 10 s. If too many pairs match, everything runs together as before. The result can still be huge then, and no order helps with that. (Graviton5, 2026-12-28)

**`LATERAL` with a `LIMIT`** makes all pairs, unless it's [the best match by time](#joins-by-time). It drops some once they take 256 MB. Doing that from the start took 50% more CPU time. For 128M pairs, we needed 1.1 s and 1,035 MB, and DuckDB 3.6 s and 80 MB.

### About two tables

**If a subquery is all that connects two tables,** joining these first makes all pairs of their rows:

```sql
SELECT count(*), sum(o_totalprice) FROM supplier JOIN orders
ON o_orderkey IN (SELECT l_orderkey FROM lineitem WHERE l_suppkey = s_suppkey)
```

We now [put the different pairs](../architecture/joins-and-subqueries.md#how-subqueries-run) of `l_suppkey` and `l_orderkey` between them. Clock time in ms at scale factor 1, with at most 3 GB of memory, and 6 GB for DuckDB:

| | DuckDB | Before | Now |
|---|---|---|---|
| 100 suppliers | 1,051 | Out of memory | 46 |
| All 10,000 suppliers | Over 70,000 | Out of memory | 102 |
| `EXISTS`, 100 suppliers | 1,160 | Out of memory | 39 |
| The same, and both are also from the same nation | | 335 | 44 |
| `LEFT JOIN`, 100 suppliers with few matches | 205 | 5,455 | 62 |

- **DuckDB makes all pairs as well.** Its plan has a product of both tables. It doesn't seem to keep all of them, because it needs less memory.
- **In SQLStorm, it's a common shape.** Of our 4,724 open queries, 123 have a subquery about two tables. 18 of these ran out of 3 GB before, and all of them have a result now. DuckDB takes over 20 s for 7 of the 18. The others took 25% less CPU time together.
- **It can be slower if few pairs are needed,** because that's not known before. `tpch/1280` only needs three orders, and takes 445 instead of 299 ms of CPU time.
- **It's only done if there are more pairs than rows in the subquery.** With 5 regions and 150,000 customers, looking for a match for each pair takes as long as before (81 ms of CPU time for 1.5M orders). With 25 nations and 1.5M orders, it's 214 instead of 1,060 ms for 6M items. It could start earlier: a pair took about 50 ns there, and [the rule](../../crates/compiler/src/optimizer/joins/between.rs) assumes 5.
- **None of the queries in TPC-DS and in our benchmark for subqueries** had this shape.
- **With an aggregate, it was fast before,** as in `o.date >= (SELECT max(l.date) FROM l WHERE l.s = s.id AND l.o = o.id)`: the subquery is grouped by both keys, so it's a table between them anyway.
- **`NOT EXISTS` and `NOT IN` gain nothing.** Their result has nearly all pairs. With all suppliers and orders, that still runs out of memory.

(Graviton5 with 8 cores, 2026-12-30, next to other jobs)

## Rows that come many times

If a key has several rows on both sides, a join makes all pairs of them, even if only totals are needed. That's common by mistake: two `LEFT JOIN`s from the same customer, one with their orders and one with their payments, multiply each other. We [group one side first](../architecture/joins-and-subqueries.md#grouping-before-the-joins) then. Clock time in ms, over TPC-H at scale factor 1:

| | DuckDB | Before | Now |
|---|---|---|---|
| `customer` with itself, by nation: `count(*)` | 30 | 796 | 4 |
| Three times `customer`, by nation: `count`, `sum`, `avg` | 6,593 | Over 20 s | 7 |
| `orders` with itself, by a text with 5 values | Over 20 s | Over 20 s | 52 |
| All lines with their supplier, and all customers from the same nation | 76 | 3,786 | 34 |
| The same with all orders of these customers | 87 | Too many rows | 40 |
| The same without `GROUP BY` | Over 20 s | Over 20 s | 21 |
| `sum(s_acctbal * c_acctbal)` for each nation | 415 | 66 | 7 |
| `count(DISTINCT c_mktsegment)` for each nation | 976 | 84 | 6 |
| Two `LEFT JOIN`s from `supplier`, with `count(DISTINCT x)`, `sum` and `avg` | 4,240 | 6,329 | 50 |
| SQLStorm's `tpch/12622`, with 7 tables | 137 | Too many rows | 73 |

(Graviton5 with 8 cores, 2026-12-30, next to other jobs, and with the time for starting the program)

### What others do

- **The idea is from 1995.** Yan and Larson called it [eager aggregation](https://www.vldb.org/conf/1995/P345.PDF), and counted the rows of the side that has nothing to add up. (We only know this from other pages)
- **DuckDB has a [rule for it](https://github.com/duckdb/duckdb/blob/v2.0.1/src/optimizer/partial_aggregate_pushdown.cpp).** It groups both sides of a single inner join if each has at least 2 or 8 times as many rows as different keys, by its estimates. With `DISTINCT`, a filter or an order in an aggregate, for a product of both sides, for more than one set of keys, or if a value could fail, it doesn't. For `LEFT JOIN`, there's only a way for a single `count`.
- **With counts that go from table to table,** pairs are never made. In Spark, that made a benchmark with many-to-many joins 24 times faster, and TPC-H and TPC-DS hardly at all. All keys of the groups have to be in one table. ([Lanzinger et al.](https://arxiv.org/abs/2406.17076), Table 3)
- **We found nothing like it in DataFusion.**

### Where we go further

- **It's decided with exact numbers,** one group after the other, and not by estimates for the whole query. So it can group two of three tables, or one side with several tables.
- **A join that makes far too many pairs stops.** For the text with 5 values, no statistics say that there are only 5. The join finds that out after 32 million pairs, which take about 10 ms on 8 cores, and then knows it for certain. DuckDB goes on.
- **More queries can do it:** products and sums of both sides, `count(DISTINCT x)`, `ROLLUP`, keys and conditions about both sides, no keys at all, and any aggregates next to a `LEFT` or `FULL JOIN`.
- **It never makes a query fail.** DuckDB has to leave out everything that could, and doesn't notice if a sum needs more than 128 bits. We go back to the plan from before.

### What it costs

- **Queries that don't need it:** nothing that we can measure. In TPC-H, TPC-DS and the Join Order Benchmark, CPU time was 1.002, 0.995 and 0.997 times what it was before.
- **Floats:** a sum is as exact as before or better, because `x * 6000` rounds once, and adding `x` up rounds 6,000 times. For `sum(a.x * b.y)`, infinity and zero need care: `inf * 0` is `NaN`, but `inf` times the sum of all `y` isn't. So groups also have the smallest and largest `y`.

## Joins by time

How they run is in the [architecture](../architecture/joins-and-subqueries.md#how-a-join-runs). All numbers are CPU time on Graviton5 with 8 cores, next to other jobs, from 2026-12-28 and 29. The queries are in the group `periods` of the benchmark, and in `local/experiments/asof/`.

### What others do

- **DuckDB** splits both tables by the other keys, sorts both by time, and goes through them together. If the left table has at most 64 rows, it compares all pairs instead, and keeps the best one with `arg_max`. Otherwise it has to sort the right table, however few rows the left one has: 48 GB for a billion rows. ([Planning AsOf Joins](https://duckdb.org/2025/02/19/asof-plans))
- **ClickHouse** has as-of joins with hash tables, or by sorting both. ([Documentation](https://clickhouse.com/docs/en/sql-reference/statements/select/join))
- **DataFusion** 56 has `ASOF JOIN ... MATCH_CONDITION`, as in Snowflake. We haven't looked into how it works.
- **Papers about intervals** sort both tables by their start, and look ahead from each row for as long as others start before it ends. ([Bouros et al.](https://www.cs.uoi.gr/~nikos/TKDEsteroids.pdf)) An index like HINT stores an interval in several places. In two datasets with long intervals, that was 5 to 6 times as fast on average. ([HINT](https://ar5iv.labs.arxiv.org/html/2104.10939))

**None of these pages** mentions deciding from the real number of rows which table to sort, or avoiding pairs if only totals are needed.

### As-of joins

| | DuckDB | Memory | Ours | Memory |
|---|---|---|---|---|
| 10M trades, the latest of 10M prices | 2,562 | - | 351 | - |
| The same, both shuffled | 2,879 | - | 895 | - |
| 1,000 trades, 10M prices | 1,202 | 688 MB | 163 | 170 MB |
| 10M trades, 10M prices, with times that are text | 5,467 | 1,810 MB | 705 | 885 MB |

- **Files are often in the order of time.** Finding out that there's nothing to sort takes about as long as reading the numbers once.
- **Searching from the last match** takes about 6 ns for each row if both tables are in order. Otherwise, a pyramid that compares 8 numbers at once is faster than halving the range: 669 instead of 1,294 ms with 1,000 keys. It's built once a search takes more than 15 ns.
- **Storing the left table** if it's far smaller is mostly about memory. With 33 times as many prices, it takes 1.3 times the CPU time, but 43% of the memory. From about 100 times on, it's faster if the prices aren't in the order of time.
- **Texts become numbers.** Comparing the first 8 bytes isn't enough, because all days of a month have the same ones. But each position only has a few different bytes, so a time fits into 61 bits, even with nanoseconds. For texts without such a form, a sorted list of all of them takes 1,239 ms for 2M rows on each side, and DuckDB 1,272.
- **Which of several equal rows is the match** isn't promised, so they aren't sorted. If prices only have a day, that takes 229 instead of 274 ms. When the left table is stored, a place for each match still makes it the same row each time. That takes 6 to 10% of the memory with 300,000 trades, but no time.

### Two inequalities

| | DuckDB | DataFusion | All pairs in one range | With a pyramid of the ends |
|---|---|---|---|---|
| 10M trades, the valid one of 240,000 rates | 7,602 | 11,242 | 1,787 | 221 |
| 5M sessions that overlap for the same user | 4,357 | 18,271 | 1,275 | 753 |
| 5M sessions during 2,000 incidents, without a key | 4,665 | 7,983 | 4,689 | 222 |
| The same, and one more incident lasts all month | 65,051 | 7,948 | 4,764 | 286 |
| The valid rate again, with times that are text | 54,742 | - | - | 415 |
| 300,000 rows with `a.salary > b.salary AND a.tax < b.tax` | 189 | more than 34,000 | 35,070 | 51 |
| All rows of a key overlap, 250M pairs | 2,387 | - | 234 | 414 |

- **If nearly all pairs match, the pyramid only costs time,** as in the last row. A second one over the smallest numbers could find whole blocks that match. We left it out, because it would cost all other joins something, and most of the time goes to the pairs themselves then.
- **With a third inequality, the choice of two matters.** For `b.id > a.id AND b.ended > a.started`, half of all rows pass. A sample of 2,048 stored rows shows which numbers grow together.

### Totals without pairs

| | DuckDB | With pairs | Without |
|---|---|---|---|
| 5M sessions, active ones in each of 43,200 minutes | 7,133 | 719 | 214 |
| The same for each of 50 countries | 7,537 | 821 | 516 |
| 1M sessions of 4 days, for each hour and number of pages | 2,724 | 616 | 62 |

- **Another key can cost more than it saves.** With a country from the sessions, each minute needs a group for every country. If each session only lasts for a minute, that took 486 instead of 268 ms. So a sample says how long they are.
- **Numbers of groups as hashes** only work in a table with room for all groups. In a smaller one, neighbors want the same slots, and it took three times as long.

### What's left

- If the key is from one table and the time from another one, as in `lineitem JOIN orders ... ASOF JOIN prices`, these two are joined and stored first. A lookup that gets its numbers from several tables would avoid that. Cycles of joins [can do that](../../crates/compiler/src/build/across.rs) for keys already.
- As-of joins with other conditions about both sides, such as `a.x <> b.x`, try one row after the other, and can't store the left side.
- `valid_to IS NULL OR day < valid_to` with text is checked for each row that the other condition finds.
- Totals still make pairs if a filter leaves most sessions, or if nothing is known about the minutes before they are read, as in a CSV file.

## Recursion

- **PostgreSQL rejects** aggregates over the recursion, its name twice, and having it on the inner side of an outer join. DuckDB allows them, but `max(n)` then goes on with null forever.
- **DuckDB 2.0 keeps hash tables** between rounds, and runs small rounds on one thread. That took one query from 4.05 to 0.095 s. ([DuckDB, 2026](https://duckdb.org/2026/08/25/how-duckdb-runs-recursive-ctes-faster)) A round with one row still takes about 5 µs.

**What made ours fast:** if each new row needs only one of the last round, it makes no difference where a round ends. So all rows are a queue, and nothing is planned or compiled between rounds. If the second part only calculates and filters, generated code even goes on to the next round. In ms:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| A series, 100,000 rounds | 286 | 3,392 | 0.5 |
| A chain, 5,000 rounds over 20,000 rows | 1,446 | 989 | 2.5 |
| `UNION`, everything reachable in a graph | 116 | 23 | 8.4 |

(Only the chain was measured in all three at the same time)

**The queue needs all other tables stored.** For a few rows over a large table, that took up to 7 times as long. So rounds are planned one by one until they took as long as storing probably would. In the worst of 14 queries, this takes 1.95 times as long as the better way.

## Limits to measure on the M4

They're from Graviton5, or guesses, and the M4 has other caches. `optimizer` is in `crates/compiler/src`, and the rest in `crates/runtime/src`.

| Limit | Where | Based on |
|---|---|---|
| Bitmaps for up to 100 numbers per key, or 1M in total | `joins/index.rs` | Measured |
| Bloom filters if at most a third of the keys match | `joins/filter.rs` | Measured |
| Sorting the rows of a key from 8 on | `ENOUGH_TO_SORT` in `joins/places.rs` | Measured. Best were 4 to 8 with 1M inner rows, and 8 to 16 with 20,000 |
| Grouping by a stored row if there are 2 for each | `optimizer/joins/by_row.rs` | Measured. With long texts, 1 is better |
| What a group and a lookup take, for leaving out a filter | `optimizer/in_vain.rs` | Measured |
| A sample costs as much as storing 150,000 rows | `sample_price` in `joins/mod.rs` | Measured. 17 times that for remote files is a guess |
| A thread's groups may take 64 MB if memory is scarce | `LARGEST_TABLE` in `groups/early.rs` | A guess. Graviton5 has 48 MB of L3 |
| That's if merging leaves less than a quarter | `MANY_SHARED`, same file | A guess |
| Merging early from half of the memory limit on | `limit.rs` | A guess |
| How large sorted parts are | `joins/places.rs`, `groups/running.rs` | Never varied |

## Open questions

- **How good are our orders on S3,** where a query first has to wait for samples?
- **Would lookups gain from a better start?** The first order only goes by how long each one probably takes, although the sample knows how many rows it removes.
- **What does a round cost that has to be planned,** as with `DISTINCT` or the name twice? With `UNION`, it also reads all rows so far.
- **How fast are joins by a range** with text as another key?
