# Joins: detailed plan

For [step 3](../current_status.md#3-joins). Kuba asked for this plan on 2026-12-24, and pointed out that the order of joins and the strategy can change performance a lot. So these two get most of the space.

**Status:** Kuba agreed to it on the same day, including all of the [choices](#choices). His questions led to the parts on [why others don't do this](#why-others-dont-do-this), [what papers support](#what-papers-support-and-whats-our-own), the [order of lookups](#the-order-of-lookups), and a [test on real data](#tried-on-real-data). The [base](#the-base) was built on the same evening, and [everything](#all-kinds-of-joins-as-built) [else](#tables-and-lookups-as-built) on the day after.

**All measurements here are rough.** They're from a Graviton5 with 4 cores, while two agents were working on it. The code is in `local/experiments/joins`, which isn't checked in.

## In short

- **One table comes last, and is never stored.** All others become tables to look up keys in. The last one should be the largest that's left *after* filtering. In this design, choosing it is most of what's otherwise called the join order.
- **All lookups come before any row is copied.** So rows that have no match somewhere are gone before they cause work.
- **Decisions wait for real numbers.** Our code is generated while a query runs, so we can first read the small tables, and then decide with what we know about them.
- **Whole numbers that are close together don't need hashing,** only a bitmap that can count. Everything else gets a hash table, with a filter in front of it that switches itself off if it doesn't help.

## What matters most

### The order

Five TPC-H queries in DuckDB 2.0.1 over Parquet files, in ms. Each random order is a chain that reads one table and looks up the others one after the other. The best, median and worst of up to 6 orders, stopped after 1,500 ms:

| | DuckDB's own order | Random orders | Random, but `lineitem` comes last |
|---|---|---|---|
| Q3 | 39 | 50 / 60 / 68 | 49 |
| Q5 | 39 | 425 / over 1,500 / over 1,500 | 50 / 51 / over 1,500 |
| Q8 | 127 | 194 / 392 / 703 | 80 / 97 / 121 |
| Q9 | 175 | 218 / 365 / 848 | 144 / 163 / 173 |
| Q10 | 72 | 77 / 90 / 102 | 71 |

- **A bad order can take at least 38 times as long.**
- **Not storing the largest table avoids nearly all bad orders.** After that, the rest of the order matters much less.
- **The exception in Q5 is a trap.** If customers are joined with suppliers from the same country, that makes about 60M rows, which later joins remove again.
- **DuckDB passes filters from finished tables to the scan,** and these orders had them. They don't help against that trap.

**The largest table before filtering is often the wrong one.** Rows in TPC-H at scale factor 1:

| | `lineitem` | Left | The other large table | Left |
|---|---|---|---|---|
| Q8 | 6.0M | 44,000 | `orders`, 1.5M | 91,000 |
| Q9 | 6.0M | 319,000 | `orders`, 1.5M | 1.5M |
| Q12 | 6.0M | 31,000 | `orders`, 1.5M | 1.5M |
| Q14 | 6.0M | 76,000 | `part`, 200,000 | 200,000 |

In Q8 and Q9, `lineitem` only gets this small by looking up `part` first. So its size depends on the other tables, and not only on its own filter.

### The strategy

Looking up random keys in a hash table, with 64-bit keys and values. In ns per row and thread, with 4 threads:

| | Umbra's hash table | Ours | Ours, with a filter in front |
|---|---|---|---|
| 1M rows, 1% of the keys match | 5.2 | 8.2 | 2.1 |
| 1M rows, 50% match | 8.8 | 8.3 | 7.2 |
| 1M rows, 100% match | 12.4 | 8.1 | 11.0 |
| 8M rows, 1% match | 10.3 | 16.1 | 5.2 |
| 8M rows, 50% match | 16.3 | 16.5 | 12.8 |
| 8M rows, 100% match | 22.3 | 16.5 | 20.8 |

- **The filter pays off if at most about half of the keys match,** and is extra work if nearly all do.
- **[Umbra's table](https://db.in.tum.de/~birler/papers/hashtable.pdf) has a small filter in each slot.** It loses when most keys match, probably because the number of rows to compare varies, which the CPU can't predict. With several rows per key, it was up to 30% faster than ours.
- **Splitting both sides into partitions first** was never the fastest, with 7.8 to 27.5 ns. (That includes building the tables.)
- **Storing a row takes 10 to 50 ns** on one thread. So it's several times as expensive as looking one up.

**Keys are often whole numbers that are close together.** In TPC-H, a table's key spans at most 4 times as many numbers as it has rows. After a filter, there are larger gaps: Q3 keeps 147,000 orders, whose keys are about 40 apart. The same measurement for 1M rows, if all keys match:

| Numbers per row | Bitmap that counts | Array with a place for each number | Hash table |
|---|---|---|---|
| 2 | 4.8 ns, 0.5 MB | 7.4 ns, 8 MB | 8.0 ns, 16 MB |
| 8 | 6.5 ns, 2 MB | 8.6 ns, 33 MB | 8.1 ns, 16 MB |
| 40 | 7.5 ns, 10 MB | 11.4 ns, 165 MB | 8.0 ns, 16 MB |
| 200 | 11.2 ns, 50 MB | 14.2 ns, 825 MB | 8.5 ns, 16 MB |

- **The bitmap has a bit for each number that exists,** and next to every 64 of them, how many came before. If the rows are in the order of their keys, that's all it takes to find one.
- **It's the best choice up to about 40 numbers per row,** and it's its own filter for keys without a match. If only a few percent match, a filter in front of the hash table is already faster at 40, with 2.6 instead of 4.3 ns.

Two mistakes on the way are worth remembering. Two CRCs of the same kind with different seeds only differ by a constant, so they don't make a better hash together. And prefetching addresses that don't exist made keys without a match 8 times slower.

### What others found

- **Join orders matter much less if every table is filtered by the others first.** With Bloom filters passed back and forth between all tables, the worst random order took at most 1.6 times as long as the best, for joins without cycles. ([Zhao et al. 2025](https://arxiv.org/abs/2502.15181))
- **But these filters cost something as well.** With that approach, at least 28% of the queries in a large benchmark got more than 10% slower. Giving up on filters that don't help brought that down to 2%. ([Qiao et al. 2026](https://www.vldb.org/pvldb/vol19/p1278-qiao.pdf)) DuckDB 2.0 has the same problem: a filter that removes nothing made a join [40% slower](https://github.com/duckdb/duckdb/issues/30013).
- **A join is two steps: looking up the first match, and copying the others.** If all lookups come first, joins without cycles never make rows that are thrown away later. ([Birler et al. 2024](https://db.in.tum.de/~birler/papers/diamond.pdf))
- **Estimates are usually far off,** and matter more than how exactly costs are calculated. A formula that only counts rows was nearly as good as a tuned one. ([Leis et al. 2015](https://www.vldb.org/pvldb/vol9/p204-leis.pdf))
- **Partitioned joins aren't worth it.** In Umbra, they were clearly faster for only one of TPC-H's 59 joins. ([Bandle et al. 2021](https://db.in.tum.de/~bandle/papers/bandle-partitionVsNonPartition.pdf))
- **DuckDB and DataFusion use arrays for keys that are close together.** DuckDB does if the keys span at most 1M numbers ([source](https://github.com/duckdb/duckdb/blob/v2.0.1/src/execution/operator/join/perfect_hash_join_executor.cpp)), and DataFusion if at least 15% of the numbers in between exist, or if they span fewer than 1,024 (its settings).

## How a query with joins runs

Joins connect tables. Once we choose the last one, all others hang below it. For Q8, with `lineitem` as the last one:

```
region → nation → customer → orders → lineitem ← part
                                          ↑
                              nation → supplier
```

Every arrow is a table to look up keys in. They are built from the outside in:

1. **Read a table, and keep the rows that pass its own filter** and have a match in every table that points to it. `orders` has 457,000 rows from the right two years, and 91,000 of them are from American customers.
2. **Store these rows,** with only the columns that are needed later.
3. **Do the same for the next table,** until only the last one is left. Tables that don't depend on each other are read at the same time.
4. **Read the last table in the same way,** but instead of storing its rows, pass them on to the rest of the query.

**So a row of the last table that has a match in each table next to it is certainly part of the result.** Everything further out was already checked while building. That's the same guarantee as in the first paper above, but without passing filters back and forth, because the last table is only read once. It holds for inner joins without cycles.

If a table turns out to be empty, the query can stop right there.

### Which table comes last

**A simple rule is enough:** the next table to store is always the one with the fewest rows left. It has to be one that shares keys with only a single table that isn't finished yet, because its rows are looked up from there. Whatever is left at the end comes last. So nothing has to search through thousands of orders.

**The numbers come from three places,** from cheap to exact:

1. **Footers:** how many rows there are, after skipping row groups.
2. **A sample of each large table:** a few thousand rows from several places. The filters really run on it, so conditions that depend on each other aren't a problem. The sample is only taken if it could change the choice, because it means decompressing a page of each column.
3. **Tables that are finished.** Their size is known exactly. And the keys in the sample can be looked up in them, which says how many rows will match. Papers do the [same with indexes](https://www.cidrdb.org/cidr2017/papers/p9-leis-cidr17.pdf).

**The choice is made again whenever a table is finished,** until the first large one has to be read. Small tables come first, so by then we know most of what matters. In Q9, for example, we'd know that `part` leaves about 5% of `lineitem`, and that `orders` should come last.

**How good samples are.** 2,048 rows from 8 places in the table, compared with DuckDB's estimates and with what's really there:

| Rows left | DuckDB expects | From the sample | Really |
|---|---|---|---|
| `part`, `p_name LIKE '%green%'` | 40,000 | 11,621 | 10,664 |
| `part`, `p_size < 5` | 40,000 | 18,457 | 16,209 |
| `part`, one brand and one container | 40,000 | 0 | 211 |
| `part`, `p_retailprice > 2000` | 40,000 | **0** | **4,950** |
| `lineitem`, Q12's five conditions | 240,048 | 40,884 | 30,988 |
| `lineitem`, only green parts | no filter for that | 315,392 | 319,404 |

- **DuckDB assumed that 20% are left** for each filter on `part`, whatever it was. So does DataFusion's setting for filters that it can't estimate.
- **The last row is where samples help most.** They work with other tables as well, once those are finished.
- **Samples can't tell apart what's rare,** but "hardly any" is usually all we need to know.
- **They miss rows that are close together,** as with the prices. So a sample needs more than 8 places, or the smallest and largest values of row groups as a second opinion.

**Why a rough estimate is enough** (our reasoning, not measured): if two tables are about equally large, both choices are fine. A mistake is only expensive if one is much larger, and that's easy to see in a sample.

### Tried on real data

We tested the rule before building anything, on 2026-12-24, with the 113 queries of the [Join Order Benchmark](#choices). They join 4 to 17 tables with up to 36M rows, about movies and actors. A script chose the order, and DuckDB 2.0.1 ran both that one and its own. So only the order is different. Best of 3 runs each, on 4 cores that other agents used as well:

| Time compared with DuckDB's own order | With samples | With exact numbers |
|---|---|---|
| Average | 0.87 | 0.84 |
| Median | 0.92 | 0.92 |
| 9 of 10 queries are below | 1.14 | 1.11 |
| At least 10% faster | 53 queries | 54 |
| At least 10% slower | 15 queries | 13 |
| The worst | 1.5 | 1.5 |

- **The simple rule is slightly better than DuckDB's optimizer.** The time for choosing isn't included, though, while DuckDB's times include its own.
- **Samples are nearly as good as exact numbers,** with 3% more time on average. They had 2,048 rows from 64 places in each table.
- **One query isn't in the last row,** where our order took 3.7 times as long (82 instead of 22 ms). One of its tables ends up empty, so our engine could stop before reading the last one, which DuckDB doesn't do in that order.
- **For TPC-H's joins,** both orders took the same time, within 6%, except for Q5 with 43 instead of 37 ms. As planned, `orders` came last in Q8, Q9 and Q12, and `part` in Q14.
- **All results were the same.**

**What the test added to the plan:** a finished table can filter every other one that has the same key, not only the one that looks it up in the end. In Q5, the five Asian countries then also filter `customer`, and 78,000 instead of 380,000 rows are stored. The table above is from before that.

Source: `local/experiments/joins/job.py`, which isn't checked in

### The order of lookups

A row usually has to be looked up in several tables, and one without a match is gone. So the order matters here as well, and it adapts while the query runs. (Kuba asked for that)

- **It's the [order of filters](20261223-operators-architecture.md#strings) that we have already.** Threads measure how long each lookup takes and how many rows it removes. The one that removes the most rows for its time comes first, together with the other filters on the table. That also accounts for lookups in large tables being slower, because they miss the cache.
- **It goes for every table that's read,** and not only for the last one.
- **It starts with a guess from the sample,** where the share of matches in each finished table is known already. (Not [built](#whats-left) yet)

Three things are different from normal filters:

- **Some lookups have to wait for others,** if their key comes from another table. So they only move among those that are possible.
- **A lookup that removes nothing still has to be done,** if the query needs columns from there, or if a row can match several times. It comes last, when the fewest rows are left. Only the Bloom filter in front of it can be left out.
- **Lookups are more often related.** Two of them can remove the same rows, and then the second one is less useful than what was measured when it came first. We only measure the first one today, so this has to be tried.

**Copies have an order as well,** which is the opposite: the table with the fewest matches per row comes first.

### Many matches, and cycles

- **All lookups come first, and then the copies.** If a row has several matches in several tables, those with the fewest matches are copied first.
- **Tables should hang on keys that are unique, or nearly.** That avoids the trap in Q5, where customers and suppliers only share a country. Whether a key is unique is often visible in the footer, if there are about as many numbers as rows. Otherwise, the sample shows how often keys repeat.
- **If several tables have the same key,** they form a chain, from the smallest to the largest. In Q9, `part` filters `partsupp`, which has only 43,000 of its 800,000 rows left before it's stored.
- **Outer joins limit the choice,** because rows without a match have to stay. A table whose rows are all kept can't be filtered by the other one.
- **If joins form a cycle,** one condition doesn't fit into this picture. It becomes a filter as soon as both of its columns are there. In Q5, that's the condition that customer and supplier are from the same country.

### What can still go wrong

- **Two large tables that hardly filter each other.** One of them has to be stored. That's the same for every engine.
- **A large table is stored although the last one only needs a few of its rows.** The example is `orders` in Q9, if `lineitem` came last. Choosing by what's left avoids that in TPC-H, but not always. A filter in the other direction would help, and is a [loose idea](#loose-ideas).
  - **This looked like the main risk of the plan.** In the paper with the Join Order Benchmark, plans that store all tables but one took up to 6.8 times as long as the best ones, because of large tables. ([Leis et al. 2015](https://www.vldb.org/pvldb/vol9/p204-leis.pdf), table 2) Their tables weren't filtered by the smaller ones first, as ours are, and with that, it [didn't happen](#tried-on-real-data).
- **Reading is ignored so far.** The rule only counts rows. But a slow filter, such as `LIKE` on 4M names, is cheaper if another table has already removed most rows. That's probably why some queries were up to 1.5 times slower than in DuckDB's order.
- **Cycles where every key repeats often,** such as finding triangles in a graph. That needs other algorithms.

### What papers support, and what's our own

Kuba asked how much of this comes from the literature.

| Part of the plan | Where it's from |
|---|---|
| All lookups before any copies | Proven for joins without cycles by [Umbra's authors](https://db.in.tum.de/~birler/papers/diamond.pdf) |
| Smaller tables filter larger ones, and the largest comes last | [Predicate transfer](https://arxiv.org/abs/2502.15181). But it takes the largest table before filtering |
| Looking up samples in other tables | [Leis et al. 2017](https://www.cidrdb.org/cidr2017/papers/p9-leis-cidr17.pdf), with indexes |
| Taking the largest table after filtering | Our own, because of what we saw in TPC-H |
| No filters back from the last table to the others | Our own simplification. Predicate transfer needs them, because its tables are joined in any order afterwards |
| **A simple rule instead of an optimizer that searches** | **Our own.** Zhao et al. think that a random order would be good enough with their filters. Umbra's authors keep a classical optimizer, and add lookups and copies to it |

So the parts are well supported, but nobody has published this combination. The evidence for it is our [test](#tried-on-real-data), which used a single machine and DuckDB's engine.

### What stays open for later

**The rule only makes a plan, and doesn't run it.** That's a requirement for the base, so that we can replace the rule without touching the rest:

- **A plan says which table is stored when, and who looks it up.** The engine runs any plan of this kind, whoever made it. It can also store the result of a join. So a classical optimizer could take the place of the rule, or compete with it.
- **Finished tables can change the plan,** but only through the same interface.

These are the cases where we'd need more than the rule, and what each would take:

| Later | What it takes |
|---|---|
| Looking up rows in an external database, instead of reading a table | A new way to get rows. Deciding late helps, because we then know how many keys there are |
| Grouping before a join | The rule has to compare two plans, and needs an estimate of the number of groups |
| Tables that don't fit in memory | Splitting both sides into partitions, as another way to run a join |
| Files that are sorted by the key | Merging them, also as another way to run a join |
| Cycles where keys repeat often | [Another kind of copying](https://db.in.tum.de/~birler/papers/diamond.pdf), which looks at two tables at once |

### What's left for an optimizer

This only replaces the search for a join order, and the estimates behind it. Everything else is still needed: moving filters down to the tables, reading only the columns that are needed, turning subqueries into joins, and grouping before a join if that's better.

The optimizer's plan has a list of [what the work on joins taught us](20261225-optimizer-plan.md#what-the-work-on-joins-taught-us).

### Why others don't do this

- **The idea is old, but was considered too slow.** Filtering all tables by each other goes back to Yannakakis in 1981. Few systems use it, because doing it with hash tables cost more than it gained. Bloom filters changed that in the last few years. ([Zhao et al. 2025](https://arxiv.org/abs/2502.15181), section 2.2)
- **They are getting there.** DuckDB 2.0 filters the last table with Bloom filters, and there's an [extension](https://duckdb.org/community_extensions/extensions/robust) that goes further. Umbra's authors proposed to do all lookups first.
- **Most engines fix the whole plan before they start.** Then there's only one chance to be right, and a better number that comes later is of no use. Spark is an exception, and [plans again](https://spark.apache.org/docs/3.5.6/sql-performance-tuning.html) between the stages of a query. For us, it's cheap, because each pipeline is compiled on its own, in about 0.1 ms.
- **Samples used to be expensive.** On a hard disk, 10 random rows took 30 ms. ([Leis et al. 2017](https://www.cidrdb.org/cidr2017/papers/p9-leis-cidr17.pdf))
- **They have more to choose from** (our reasoning). With indexes and tables that are sorted or spread over several machines, there are many more plans. We only have files, which have to be read as a whole anyway.

## The tables

**Building** works like [`GROUP BY`](20261223-grouping-results.md): each thread sends its rows to partitions, by the first bits of their hash or of the number itself, and each partition is then finished by one thread, without locks. Rows are stored like groups, so much of the code that moves them exists already.

**What was planned** is here, and there are a few differences to what was [built](#tables-and-lookups-as-built). **Which kind it becomes is decided once all rows are there.** By then, we know their number, the smallest and largest key, and whether keys repeat:

| | When | What it is |
|---|---|---|
| **Bitmap** | One whole number or date as the key, with at most about 40 numbers per row | A bit for each number, and counts. Rows are in the order of their keys. If keys repeat, another list says where the rows of each key start |
| **Hash table** | Everything else | 8 bytes for each different key: a part of its hash, and where its rows are. Rows with the same key are next to each other |

**Looking up** goes in rounds over a batch, without branches that the CPU can't predict: hash all keys and prefetch, compare, and only those that landed on another key go on to the next round. So it takes about the same time for any share of matches.

**The filter in front** of a hash table is a Bloom filter. It's one more filter in the [order that adapts](20261223-operators-architecture.md#strings) while a query runs. The one difference to other filters is that it can be left out completely, because the lookup finds the same rows. DuckDB decides that with the first 20 batches, according to [the change that added it](https://github.com/duckdb/duckdb/pull/19502). Ours could change its mind later.

**Our hash has only 32 bits,** which is too few to both choose a slot and tell keys apart in large tables. So joins need one with 64.

## How it fits into the engine

- **A lookup is a filter that brings new columns.** Batches already [read their columns only when asked](20261224-strings-and-floats-plan.md#how-it-works), and only for the rows that are left. Columns from other tables can work in the same way. So aggregates, groups and sorting don't have to know about joins.
- **The code for the last table is generated when all others are finished.** Then the largest possible number of rows is known, which sums and counts need to stay narrow. Before that, a join could have as many rows as both tables multiplied.
- **Row groups are skipped** by the smallest and largest key of finished tables, like for a condition in the query.
- **IO:** the first row groups of the next tables are already fetched while the others are built, with a small part of the memory budget. This was [planned](20261223-execution-and-io.md#plan) from the start.
- **Memory:** stored tables count towards the limit of the query, which fails if it's reached.
- **A row without a match never causes an error,** as with other conditions. So whatever can fail is calculated after the lookups. DuckDB fails there.

## SQL

**What comes with it:**

- **`JOIN ... ON`, `USING`, and tables separated by commas,** with conditions in `WHERE`. Names for tables, and columns such as `o.o_orderkey`.
- **Inner, `LEFT`, `RIGHT` and `FULL` joins,** and `SEMI` and `ANTI` joins, which subqueries need later.
- **Several keys, and keys of all types.** Text, decimals and dates, and whole numbers of different sizes.
- **Other conditions next to the keys,** such as `a.x = b.x AND a.y < b.y`.
- **Conditions in an `OR`** that imply something for a single table are used there as well. Q7 and Q19 need that.

**What stays an error for now:** joins without any equality, which come with the [subqueries](20261225-subqueries-plan.md#without-an-equality), and joining a number with text, which the other two convert.

**Where both engines agree, we do the same:** null never matches, `NaN` matches `NaN`, and 0 matches -0. `SELECT *` has the columns of all tables, but those in `USING` only once. A name that exists in two tables is an error. (Tried on 2026-12-24 with DuckDB 2.0.1 and DataFusion 56.0.0)

**11 of TPC-H's 22 queries run** since 2026-12-25: 1, 3, 5 to 10, 12, 14 and 19. Three of them need [simple subqueries](#simple-subqueries).

## The base

**Built** on 2026-12-24. Inner joins work from SQL to result, over tables in memory, Parquet, JSON and CSV files, also mixed. All 113 queries of the Join Order Benchmark and 9 of TPC-H's give the same results as in DuckDB. The other two that should run, Q1 and Q6, have no joins.

```
SQL → conditions are split → the rule makes stages → pipelines for the next stage → run it
                                   ↑ asked again after every finished table
```

- **The rule is a plain function.** It gets what the query needs of its tables, and what's known about those that are finished, and returns a list of stages. A stage says which table is read, which stored ones it looks up, and by which keys it will be found later. The engine runs any valid list, and the tests pass in random ones.
- **The rule** went by the sizes of whole tables at first. Now it uses [samples](#the-order-as-built).
- **A lookup is one of the filters of a batch,** so it's a part of the adaptive order already.
- **A match is only the number of a row,** and stored tables keep such numbers for the tables below them. So nothing is copied before the last table, and then only the columns that something asks for.
- **The code for the last table** is generated once all others are finished, with the exact smallest and largest values of the stored columns, and the most matches per key.
- **What all sides of an `OR` have in common** is taken out of it, which Q19 needs.

**It wasn't fast at first,** which wasn't the goal. It [is now](#tables-and-lookups-as-built). These are the times of the base, best of 9 runs in ms on a busy Graviton5 with 4 cores, so they're rough:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| Q3 | 60 | 61 | 54 |
| Q5 | 66 | 107 | 142 |
| Q7 | 51 | 127 | 101 |
| Q8 | 66 | 86 | 75 |
| Q9 | 128 | 149 | 90 |
| Q10 | 116 | 121 | 101 |
| Q12 | 47 | 66 | 72 |
| Q14 | 49 | 57 | 34 |
| Q19 | 50 | 85 | 32 |
| 10M rows, all match one of 1M | 75 | 92 | 167 |
| The same, 1% match | 47 | 55 | 116 |

Source: `cargo bench -p cli -- "joins,"`

**What was missing at first** came with the [other kinds of joins](#all-kinds-of-joins-as-built): keys whose calculation or conversion can fail, `NATURAL JOIN`, brackets, and text from `CASE` or `coalesce` as a key. These are still open:

- **Conditions on one table that can fail** are only checked at the end, so they don't make a stored table smaller.
- **Stages run one after the other,** apart from [small tables](#small-tables-at-the-same-time) since 2026-12-25.

**Where a query could have more than 2^32 rows after joining,** and has groups, it's built for that many, and fails if there really are more. Multiplying the most matches of all tables often gives a far too high number, so it doesn't fail right away.

## The order, as built

**Built** on 2026-12-25, with samples, filters between tables, and row groups that are skipped. It does what's [planned](#which-table-comes-last), with a few additions.

### How good it is

**Against DuckDB, on the Join Order Benchmark:** 16.9 instead of 22.8 seconds for all 113 queries. We're faster on 97 of them, and take 0.73 of the time for the median query. The slowest ones compared with DuckDB are 16a (1.56 times as long), 8d and 17f. All results are the same. We store 31M rows there, and DuckDB 91M.

**Against the best order that we found,** by trying every table as the last one, and 12 random orders per query:

| | Queries | Ours / best, all together | Median | 9 of 10 below | Over 1.5x |
|---|---|---|---|---|---|
| TPC-H | 9 | 1,037 / 965 ms | 1.06 | 1.14 | 0 |
| Synthetic | 24 | 2,904 / 2,433 ms | 1.04 | 1.88 | 5 |
| Join Order Benchmark | 113 | 22,621 / 20,604 ms | 1.10 | 1.42 | 8 |

**So the [goal](#goals) of at most 1.5x wasn't met for 13 of 146 queries:**

- **4 synthetic ones,** which took up to twice as long. That's fixed, see [below](#tables-and-lookups-as-built).
- **5 short ones,** with at most 22 ms of work, where most of the difference is the time for samples. The worst is 5b, with 9.0 instead of 3.0 ms.
- **4 with hardly any rows left,** where a sample can't tell the last tables apart.

With the fast lookups, it's met for all 33 queries of TPC-H and the synthetic ones, and the worst one takes 1.23 times as long as the best order. The Join Order Benchmark wasn't compared with other orders again.

These are CPU times of all threads, measured by the agent that built it on a busy Graviton5 with 4 cores, because the elapsed times jumped around. Source: `cargo bench -p cli --bench orders -- tpch`, and the same with `job`

### Is it overfitted to the Join Order Benchmark?

**It doesn't look like it.** Kuba asked, because the rule was developed with that benchmark at hand. So on 2026-12-25, an agent added TPC-DS, which it was never tuned on, and 42 new synthetic joins. Compared with the best order that was found, in CPU time on a busy Graviton5:

| | Joins | Ours / best, all together | Median | 9 of 10 below | Over 1.5x, and by 1 ms |
|---|---|---|---|---|---|
| TPC-H | 9 | 1.05 | 1.04 | 1.10 | 0 |
| **TPC-DS** | 163 | 1.07 | 1.04 | 1.22 | 2 |
| Synthetic, as before | 24 | 1.09 | 1.07 | 1.19 | 0 |
| Join Order Benchmark, 1a to 15d | 55 | 1.11 | 1.10 | 1.42 | 4 |
| **Join Order Benchmark, 16a to 33c** | 58 | 1.14 | 1.11 | 1.50 | 5 |
| Synthetic, new | 42 | 1.20 | 1.09 | 1.28 | 2 |

- **The second half of the Join Order Benchmark** was only measured on 2026-12-26, on a quiet machine, because it had run out of memory before. It's nearly as good as the first half.
- **Samples cost more than wrong orders there.** Our orders alone take 1.05 times as long as the best ones, and the samples that find them add another 8%. In 23b, they take a third of the CPU time.
- **The largest gaps in that half** are 18b (1.66), 23b (1.65), 29a (1.59), and 29b and 33b (both 1.58).
- "Best" is the best of every table as the last one and 12 random orders, so there could be a better one.
- **A weakness that the new ones found:** three tables with the same key, where a filter leaves 90% of the rows or more. We take 1.5 times as long as the best order there.
- **The three constants stay as they are:**
  - **How long strings count** (`BYTES_PER_ROW`) was chosen on the Join Order Benchmark. Without it, 29 of 65 queries there change their order, and are 2% slower in total. It also helps one synthetic query with long text by 1.14x, and TPC-H and TPC-DS don't change at all.
  - **When a filter is worth it** (`ENOUGH_REMOVED`, 15%) hardly matters: from 5 to 50%, a single query changed, by 1%. But few queries test it so far.
  - **When a table is looked up early** (`ENOUGH_FASTER`, 0.8) is about the same with 1.0, and worse with 0.4.

### How it works

- **A sample has 64 places with 256 rows each,** from 3 to 16 row groups. The real filters run on it, and about 4,096 keys of the rows that pass are looked up in finished tables. The same query always gets the same estimates.
- **It's only taken if it can pay off:** if the smallest table that could be next has more rows than could be stored in that time. That's 150,000 rows for each table to sample. For remote files it's 2.5M, which is a guess.
- **A sample takes** about 1 ms of CPU time for numbers in DuckDB's files, 5 for PyArrow's `lineitem` with its large pages, and 1.3 to 3 for text, JSON and CSV. In both benchmarks, that's about 4% of the work.
- **Finished tables filter others** if that removes at least 15% of the rows, also if something else looks them up in the end.
- **Row groups are skipped** by the smallest and largest key of a finished table. If it has at most 10,000 rows, all of its keys are compared with the row groups. That took one query from 15 to 6 ms.
- **Conditions about several tables,** such as `a.x < b.y`, are checked right after the lookups, if each row has only one match there. Otherwise they still wait until all matches are copied.
- **Queries without joins** take as long as before, within 1%.

### What didn't help

- **Counting how long a table takes to read,** by its size or for slow filters such as `LIKE`. The latter made one query 3 times slower. What helps a bit is to read a table later if the result needs its strings: 2% in total, and up to 40% with few rows.

### What's left

- **The order of lookups doesn't start with a guess** from the sample yet, but only adapts while the query runs.
- **Nothing was measured on S3,** where a query first has to wait for the samples.
- **Fetching the next tables early,** and reading large ones at the same time. For small ones, that's [built](#small-tables-at-the-same-time).

## Tables and lookups, as built

**Built** on 2026-12-25, and merged with the order of joins. Measured by the agent that built it, on a busy Graviton5 with 4 cores.

### How fast it is

**Faster than DuckDB and DataFusion on all 36 queries,** by 1.3 to 4.4x. Some of them, best times in ms:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| 10M rows, all match one of 1,000 | 18 | 16 | 5.9 |
| 10M rows, all match one of 1M | 34 | 39 | 13.8 |
| The same, 1% match | 27 | 24 | 7.2 |
| Keys far apart | 90 | 80 | 35 |
| Text keys | 204 | 240 | 100 |
| Two keys | 96 | 109 | 53 |
| 16 matches for each row | 58 | 37 | 16 |
| Two tables with 10M rows each | 155 | 162 | 115 |
| TPC-H's Q3 | 38 | 42 | 22 |
| Q5 | 40 | 51 | 29 |
| Q9 | 79 | 82 | 39 |
| Q19 | 38 | 51 | 15 |

Source: `cargo bench -p cli -- "joins,"`

### Kinds of tables

There are four instead of the [two that were planned](#the-tables). Which one it becomes is decided once all rows are there. In ns per key on one thread, if all keys match:

| | When | Few keys | 1M keys |
|---|---|---|---|
| **Subtract the smallest key** | Every number in between exists | 0.5 | 0.5 to 0.8 |
| **Bitmap that counts** | At most 100 numbers per key, or 1M in total | 1.3 | 2.9 |
| **Hash table with the keys in it** | All other keys that are a single number | 3 | 4.7 |
| **Hash table with parts of the hash** | Text, or several keys | 3.5 | 5.8 |

- **The limit for bitmaps is 100 numbers per key, and not 40.** Real kernels made the difference to the hand-written ones from the plan.
- **The Bloom filter is part of the lookup,** so that the hash is only calculated once. It's only filled once as many keys were looked up as there are in the table, and at most a third of them matched. Then each thread measures now and then whether it still helps. With 1M keys of which 1% match, a lookup takes 3.0 instead of 4.4 ns.
- **Hash tables are built without partitions.** All threads fill the same one, with atomic instructions. So rows whose key is the only one of its kind never have to move.
- **A match is the number of a key** and not of a row. Rows with the same key are next to each other.

### Whole tables rule each other out

**Tables with the same key skip what the others don't have, before anything is read.** The smallest and largest key of each file are in its footer. If one table ends at key 3M and another one at 10M, 70% of the latter's row groups aren't needed. This fixed the four slow queries from [above](#how-good-it-is), such as from 55 to 23 ms of CPU time. It's only right for inner joins.

### Small tables at the same time

**Built** on 2026-12-25, with a better rule since the day after. A small table keeps only one thread busy, so several of them are read at once. A table only joins the others if all of this is true:

- **Only one thread could read it,** because it's a single piece of work.
- **No table that's finished, or read at the same time, could filter it.**
- **The last table has at least 8 times as many rows,** so that storing the small one is right in any case. With 2 instead of 8, some queries were a bit faster, but a single thread could also have to store a million rows for nothing. Remote tables don't need this condition, because most of the time goes into waiting there.
- **The footer doesn't rule out all rows of the first one.** Then the query is probably done after it.

If one of them fails or has no rows, the ones after it in the usual order are cancelled. So the outcome never depends on which thread is faster.

Best of 12 runs in ms on a quiet Graviton5 with 4 cores, with only this turned on and off, from the agent that built it. The CPU time stays the same:

| | One by one | At once |
|---|---|---|
| TPC-DS's Q33 | 16.2 | 13.9 |
| Q25 | 17.6 | 15.8 |
| Q29 | 21.8 | 19.6 |
| Q64 | 55.6 | 50.2 |
| Q17 | 21.8 | 20.0 |
| Q72 | 55.9 | 52.7 |
| Q26 | 12.5 | 11.8 |
| Q83 | 16.7 | 17.0 |
| Three tables with 1,000 rows | 2.8 | 2.5 |
| Three tables with 100,000 rows | 9.4 | 8.2 |
| The first one is empty, which nobody knew | 1.0 | 1.2 |

- **Three remote tables take about as long as one.** That was only tested with a storage that waits 50 ms for each read.
- **The last row is the price.** The others have started already, and their code was compiled for nothing.

### Grouping by the row of a table

**Built** on 2026-12-26. In `SELECT c.name, c.city, sum(o.price) FROM orders AS o JOIN customers AS c ... GROUP BY c.name, c.city`, the number of the row of `c` is enough as a key. So the texts aren't hashed and compared for every order, and are only read once for each group. If only the best 10 groups are needed, that's 10 rows.

- **Rows with the same values count as one,** also those with nulls, and so does the row that stands for no match in outer joins. To find them, the stored rows are put into a hash table by these columns. That isn't needed if the keys show that all rows are different, such as if the customer's number is one of them.
- **It's only done if a key is text,** and there are at least 2 rows to group for each row of the table. If it isn't known how many rows are left, a sample says so, if that's cheaper than finding equal rows for nothing. Otherwise, it's guessed from how many rows the filters left in the other tables.
- **That guess took three tries.** At first, it assumed that all rows are left, which made TPC-DS's Q83 slower (17.1 instead of 15.1 ms). Then it compared the rows that are left of another table with all of its rows. But a calendar has 73,000 days, and `inventory` only 1,821 of them, so a year looked like 0.5% of its rows, and is 20%. That made a query with four texts as keys take 33 instead of 9 ms. Now it compares with the range of the keys in the last table, if that has fewer numbers. For this query, it guesses 2.35M rows, and 2.34M are right.
- **Not for** floats as keys, several sets of keys as in `ROLLUP`, and columns of the table that's read last.

CPU time in ms, from the agent that built it:

| | Before | Now |
|---|---|---|
| 72 synthetic queries, 10M rows joined with 1,000 to 1M | 12,300 | 4,600 |
| The best of them | 235 | 41 |
| TPC-DS's Q4 | 593 | 251 |
| TPC-DS's Q11 | 394 | 157 |
| TPC-DS's Q74 | 112 | 85 |
| TPC-DS's Q31 | 120 | 98 |

The queries of TPC-DS ran on a busy machine, and with changes by others in between.

- **The limit of 2 rows is a bit too careful for long texts:** with about one row for each row of the table, two long keys take 38 ms, and would take 30. For short ones, 10 rows looked better in the grid, but that made Q87 slower (43.5 instead of 41.8 ms), and didn't help Q38. The numbers come from one grid on Graviton5.
- **Q38 got about 4% slower,** 37.0 instead of 35.7 ms. Probably because each of its three parts takes a sample of its own, but nobody has checked that.

### Looking up by a unique part of a key

**Built** on 2026-12-26. With a key such as `tenant = ... AND id = ...`, the id alone may already say what the tenant is. Then only the id is looked up, with a bitmap or by its distance to the smallest one, and the other numbers are just compared.

- **It's decided when the table is built,** first with 1,024 rows, and then with all of them. The part doesn't have to be unique itself, as long as rows with the same id have the same in all other parts.
- **Only for keys of numbers.** With a text as another part, following the addresses of all texts took longer than it saved.
- **It also helps `INTERSECT`** and everything else that joins by several columns.

In ms, on a quiet Graviton5 with 4 cores, for 10M rows joined with a table of this size, before → now:

| | 1,000 | 100,000 | 3M |
|---|---|---|---|
| Two numbers | 16.2 → 11.0 | 25.5 → 15.7 | 74.3 → 41.2 |
| Half of the rows match | 16.3 → 11.7 | 22.6 → 16.0 | 62.4 → 38.6 |
| Number and text, where it isn't used | 31.1 → 31.7 | 49.1 → 49.0 | 117.9 → 117.6 |
| Only the last row shows that it isn't unique | 16.3 → 16.5 | 28.7 → 26.2 | 79.0 → 78.5 |
| Two rows for each id, next to each other | 12.8 → 13.0 | 15.0 → 15.6 | 46.1 → 46.3 |

**Loose idea:** the same for parts that are nearly unique, with a short list for each value. (Claude)

### Tried, but not built

**Several cheap lookups in one kernel,** as in the [loose idea](20261223-operators-architecture.md#strings) about merging filters. In ns per row, for three small tables:

| Rows that pass each one | Separate, as today | One loop |
|---|---|---|
| All | 3.4 | 2.7 |
| 90% | 5.4 | 2.7 |
| 50% | 2.8 | 2.7 |
| 10% | 1.4 | 2.7 |

So it only pays off clearly if most rows pass, but not all of them.

**Filters by other keys of a finished table.** Today, a finished table filters others by the key that it's looked up by. It could also filter tables that have one of its other keys. An agent counted how often that would be possible, if the finished table has lost at least half of its rows: in 5 of 99 queries of TPC-DS (Q10, Q24, Q69, Q72 and Q85), in none of the Join Order Benchmark and TPC-H, and in 0.6% of 2,533 open queries of SQLStorm. So it's rare. (2026-12-26)

### Not measured yet

The M4, whose caches are different, and S3. Some limits, such as the 100 numbers per key, are from Graviton5.

**Which rows a `LIMIT` without `ORDER BY` returns** can now differ between two runs of a join. We [never promised](../clarifications.md#order-of-rows) an order for joins.

## All kinds of joins, as built

**Built** on 2026-12-25: `LEFT`, `RIGHT`, `FULL`, `SEMI`, `ANTI` and `NATURAL JOIN`, `USING`, brackets, and any mix of them, with any conditions. Joins without an equality work as well, such as `ON a.x < b.x`, `BETWEEN`, `OR`, or no condition. In plans, there are three more kinds for [subqueries](20261225-subqueries-plan.md): whether there's a match as a value, the same for `IN` with nulls, and at most one match.

- **Tables that are only connected by inner joins form a group,** and can be read in any order, as before. Every other join is a link between two such groups, a left and a right one.
- **Either side can be stored.** If it's the right one, the left one looks up its rows, and keeps those with a match, without one, or all. If it's the left one, the right one marks what it finds, and then the stored rows are read again, with their marks.
- **Everything that makes a scan smaller asks first whether that's allowed:** filters from finished tables, and [skipping by whole tables](#whole-tables-rule-each-other-out). A table whose rows are all kept can't be filtered by the other side.
- **Outer joins become simpler ones where that's possible.** If a condition after a `LEFT JOIN` can't be true for null, it's an inner join, and `WHERE b.x IS NULL` makes it an anti join.
- **If one part has to run first,** such as for `a LEFT JOIN b JOIN c ON coalesce(b.y, a.y) = c.y`, it becomes a query of its own, whose result is a table.
- **Without an equality,** all rows have the same key. If a key has at least 8 rows on average, they are sorted by one of the ranges, and a binary search finds which ones can match. A kernel checks the other conditions.
- **Tests:** 51 joins that are difficult for some reason, in all orders, and random ones with up to 9 tables in 17 orders each, all against DuckDB. For `IN` with nulls, every combination.
- **Conditions about several tables calculate with 64 bits,** so `a.i + 1 >= b.i` can't overflow for 32-bit integers. They're about pairs of rows, and most of these aren't in the result, so an error would depend on how the join runs. That's how it is in DuckDB, which fails for some of them and not for others.
- **A cast or calculation that fails in the key of a join is an error, but only for rows that we get to anyway.** (Kuba) Checking every row was built first, and then nothing could be skipped anymore: a join with a second one that lets us skip most row groups took 76 ms of CPU time. Now it's 4.6, the same as with `TRY_CAST`. So whether a query fails can depend on the plan, but not on threads, with one exception: with a `LIMIT`, one of them can find a bad row while another one has enough already. That's how it is in the others as well, which we tried on 2026-12-25 with 200,000 rows, one of which has a text that isn't a number:

  | | PostgreSQL 18.7 | DuckDB 2.0.1 | DataFusion 56 |
  |---|---|---|---|
  | A single join on the cast | Error | Error | Error |
  | A second join rules the row out | Works | Works | Error, or works if the other join is written first |
  | The other table is empty | Works | Works | Works |
  | A condition on its own table rules it out | Works | Works | Works |
  | `LIMIT 10`, with the bad row further back | Works | Works | Works |

- **Every condition of a left join can cause an error:** `LEFT JOIN b ON a.kind = 1 AND a.s::BIGINT = b.id` also fails for a bad `s` where `kind` isn't 1, because such a condition doesn't remove rows of `a`. `CASE WHEN a.kind = 1 THEN a.s::BIGINT END = b.id` works.
- **Conditions in `WHERE` about a single table run early, but only fail for rows that have a match everywhere.** The query first assumes that nothing fails. If something does, the join runs once more, with these conditions after all joins, and that decides. So nothing is slower as long as nothing fails.
- **Null in a range:** if a stored table is sorted by a range, rows with null there stay with their key, with a number above the largest value. Other joins with the same key still have to find them.

**How fast they are,** best times in ms, measured by the agent that built them, on a busy Graviton5 with 4 cores. The same query differed by up to 1.8x between two runs, so anything up to about 1.3x could be a tie:

| | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| Left join, few rows match | 225 | 232 | 70 | 3.2x |
| Anti join, small right side | 163 | 110 | 42 | 2.6x |
| Full join | 176 | 135 | 56 | 2.4x |
| TPC-H's Q13, by hand | 206 | 151 | 76 | 2.0x |
| Semi join with more conditions | 380 | 227 | 112 | 2.0x |
| An equality and `BETWEEN` | 550 | 688 | 283 | 1.9x |
| TPC-H's Q22, by hand | 34 | 28 | 20 | 1.4x |
| Left join with more conditions | 440 | 173 | 171 | 1.0x |
| **Only `<`** | 30 | 262 | 52 | **0.6x** |
| **Semi join, only `<`** | 40 | 53 | 73 | **0.6x** |
| **`OR` of two equalities** | 59 | 29 | 31 | **0.9x** |

**Inner joins didn't get slower:** 1.00 times the CPU time of before on average, over 32 queries, and at most 1.04.

### Faster ranges

**Also built** on 2026-12-25, because the last three in the table above were slower than others. CPU time in ms, on a busy machine. Ours is the median, DuckDB's the best of 3:

| | Before | Now | DuckDB | Against DuckDB |
|---|---|---|---|---|
| `l.v BETWEEN s.id AND s.id + 2`, 10M and 1,000 rows | 18,629 | 267 | 12,140 | 46x |
| An equality and `BETWEEN` | 380 | 29 | 845 | 29x |
| Only `<`, 1M and 1,000 rows | 45 | 12.9 | 44 | 3.4x |
| Semi join, only `<` | 133 | 17.5 | 60 | 3.4x |
| `OR` of two equalities | 59 | 59 | 113 | 1.9x |

- **DataFusion** is about as fast as we are for `OR`, with 68 against 60 ms of elapsed time, and slower for the others.
- **Both ends of a range are used now.** Before, `s.id` and `s.id + 2` counted as two different orders, so only one of them was.
- **Pairs in the range aren't checked again,** and marking a whole range takes the same time however long it is.
- **The search** first compares with the smallest and largest value, and looks for the second end in growing steps from the first one. That took `BETWEEN` from 568 to 267 ms. A search without branches helped there, but made the others 12 to 15% slower.
- **The rule for the order had to change as well.** It counted a key that's the same constant in all rows as a connection between two tables. So a query with a semi join without an equality and a `FULL JOIN` could end up without any possible order, and crashed. Others went through all pairs of two tables that are really connected through a third one. If the rule doesn't find an order now, the query fails with an error.

### What's left

From the last report of the agent that built all kinds of joins, on 2026-12-25:

- **The search for the ends of a range** is ordinary Rust, and not generated code.
- **Semi joins with `<`** search in sorted rows, although the smallest or largest value would be enough. `<>` has no shortcut either.
- **Columns that are only needed for a range** are stored, even if nothing reads them after that.
- **A calculation with `BIGINT` that can overflow** is never used as a range, so such joins go through all pairs.
- **Reading doesn't stop** once all rows are marked.
- **Not measured:** ranges with text as another key, and stored tables that are larger than the caches.
- **91 mistakes were put into the code on purpose,** and 82 are noticed. Six of the others can't change a result, and three only matter in cases that are hard to test, such as more than 4 billion rows. None of the gaps hid a real bug.
- **26 more mistakes on purpose never ran,** in the older code for stored tables: nulls and strings in stored columns, places of rows, the Bloom filter while it's being built, memory, copies of matches, and skipping by the ranges of whole tables. The list is gone, so it has to be made again.

**Limits to check on the M4,** because they were only measured on Graviton5, or are guesses:

| Limit | Where | Based on |
|---|---|---|
| Sorting the rows of a key from 8 on | `ENOUGH_TO_SORT` in `joins/places.rs` | Measured. The best value was 4 to 8 with 1M inner rows, and 8 to 16 with 20,000 |
| A thread's table for `GROUP BY` may grow to 64 MB if memory is scarce | `LARGEST_TABLE` in `groups/early.rs` | A guess. Graviton5 has 48 MB of L3 |
| It grows if a merge leaves less than a quarter | `MANY_SHARED`, in the same file | A guess |
| Merging from half of the memory limit on | `limit.rs` | A guess |
| How large sorted parts are | `joins/places.rs`, `groups/running.rs` | Never varied |

## Simple subqueries

**Built** on 2026-12-25. Subqueries in `FROM` that only choose, calculate and filter rows are [merged into the query around them](#choices), also over several levels, with joins inside, and next to other tables. Their columns are simply expressions over the tables, which go wherever the names are used. So nothing after the front end knows about them, and unused columns are never read or calculated.

- **`WITH` works in the same way.** If a name is used several times, its tables are read as often.
- **Names for columns,** as in `FROM (SELECT ...) AS s (a, b)`, also work for tables.
- **All other subqueries,** such as with groups, `DISTINCT` or `LIMIT`, have [their own note](20261225-subqueries-plan.md).
- **TPC-H's Q7, Q8 and Q9** run as they are in the benchmark, and give the same results as in DuckDB with any table as the last one.

## Who builds what

1. **The base, first:** several tables in the front end and in plans, one simple hash table, lookups as filters, and inner joins from SQL to result. The last table is simply the largest one.
2. **Then three agents:**
   - **Tables and lookups:** bitmaps, generated kernels, filters in front, building in parallel, and keys of all types.
   - **The order:** samples, the rule from above, the order of lookups, cycles, conditions from `OR`, and skipping row groups.
   - **Kinds of joins:** outer, semi and anti joins, several matches, and conditions next to the keys.

## Testing

- **Random joins against DuckDB:** 2 to 6 tables, connected in all ways, with nulls, keys that repeat a lot or never match, empty tables, and all types.
- **Every table is forced to be the last one.** The result has to be the same each time. The same goes for both kinds of tables, and for filters that are on or off.
- **The order is tested on its own:** for each query, all choices are run, and the one that was picked mustn't be much slower than the best.

## Goals

- **Faster than DuckDB and DataFusion** on TPC-H's joins, and on synthetic ones: small and large tables, few and many matches, skewed keys, and text.
- **The chosen order takes at most 1.5 times as long as the best one,** for every query in the benchmark. That's what makes it reliable, and not only fast on average.
- **Queries without joins don't get slower.**

## Choices

1. **Agreed: the approach itself,** which means choosing the last table with samples and real numbers, instead of a classical optimizer that searches through all orders with estimates. The [optimizer note](20261223-query-optimizer.md#rules-first-e-graphs-maybe-later) had planned "a proper way to choose the join order", and this would be it.
2. **Agreed: no promised order of rows for joins** without `ORDER BY`. Otherwise, we couldn't choose the last table freely. DuckDB returned a different order in each of three runs.
3. **Agreed: simple subqueries in `FROM`,** without groups or limits, are merged into the query around them. It's a small addition, and Q7, Q8 and Q9 then run as well. [Built](#simple-subqueries).
4. **Agreed: the Join Order Benchmark** as another indicator besides TPC-H. It has 113 queries over real movie data with 21 tables, up to 17 joins, and columns that depend on each other. TPC-H's data is too even to show bad estimates. The data is 3.6 GB as CSV, and [CWI](https://event.cwi.nl/da/job/imdb.tgz) still offers it. The queries are on [GitHub](https://github.com/gregrahn/join-order-benchmark).

## Loose ideas

**Racing all tables:** (Kuba, 2026-12-25) build all of them at the same time. The last one that's still running becomes the one that's read at the end, and all that finished before are looked up. So nothing has to be estimated.

- **A variant from Claude:** only race the tables that could be stored next, and always continue with the one that has kept the fewest rows so far. The first one to finish is then the smallest after filtering, and not the fastest to read. The others have stored at most about as many rows by then, and these go through the lookups first when their table is read to its end.
- **When it could help:** if samples are weak, such as for very rare matches, or with files on S3, where threads would be waiting anyway.

From Claude, without any commitment:

- **Filters in the other direction:** if the last table only needs a few rows of a large one, collect its keys first, and only store those.
- **Turning around:** if a table is much larger than expected while it's being stored, make it the last one instead.
- **Grouping while joining:** if the group is the join key, as in Q3, sums could be kept right in the table. Papers call this a group join.
- **Values inside the hash table:** with a single small value per key, that saves a cache miss. It took 6.9 instead of 8.1 ns with 1M rows, if all of them match.
