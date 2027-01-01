# Working with dictionary codes instead of values

Designed on 2026-12-31.

| Step | State |
|---|---|
| 1. [Joins](#joins) | Built. TPC-DS takes 3.5% less CPU time, and 31 of 99 queries at least 5% less |
| 2. [Groups](#groups) | Built. ClickBench Q5, Q16 and Q36 take 32 to 43% less CPU time, and TPC-H Q1 34% |
| 3. Conditions | Not planned for now |

**Goal:** if a column only has codes for the entries of a dictionary, do expensive things once for each entry, and not for each row. ([Step 13](../current_status.md) of the action plan, which Kuba wants)

**In short:**

- **Joins gain the most:** looking up a key once for each entry could save 4 to 7% of TPC-DS, and up to a quarter in single queries. That wasn't on our list so far, and DuckDB does it already.
- **Groups come second:** they hardly matter for a whole benchmark, but six of 277 queries take 7 to 43% less time, such as `count(DISTINCT UserID)` and TPC-H Q1.
- **Conditions are third.** They get five times as fast, but hardly any query spends much time there.
- **Counting codes for a sum isn't faster,** so it's out.

## How much time it is today

All queries on one core, with timers around each batch. The fastest of 3 runs, as a share of the CPU time:

| | ClickBench | TPC-H | TPC-DS | Join Order Benchmark |
|---|---|---|---|---|
| Looking up keys of joins that have codes | 0% | 1.9% | **11.0%** | 4.9% |
| The same for all other keys | 0% | 9.3% | 1.7% | 16.5% |
| Finding and changing groups, if all texts in the key have codes | **2.9%** | 1.5% | 0% | 0% |
| The same if one of them has none | 7.9% | 0.1% | 1.5% | 0% |
| The same if all keys are numbers, with codes or without | 4.1% | 2.0% | 2.9% | 0.3% |
| Turning codes into numbers | 2.2% | 3.8% | 6.2% | 1.2% |
| Conditions about numbers | 0.8% | 1.5% | 1.4% | 1.6% |
| Looking up texts and results of functions by code | 0.9% | 0.7% | 0.4% | 0.2% |

- **Functions of texts already run once for each entry,** also the hash of a key. That's why so little is left there.
- **All of this together is 24 to 31% of the CPU time.** The rest doesn't change, such as [decompressing](../research/20261230-where-the-time-goes.md) and storing tables for joins.

## What a row costs

Small C programs with one operation each, on Graviton5, in ns for each row. They're in `local/experiments/dictionary-codes`. In the engine, everything around it comes on top.

| | As today | By code |
|---|---|---|
| **Join:** 2,048 keys, 10% have a match, in a hash table | 2.1 | **0.55** |
| The same with an array instead of a hash table | 0.9 | 0.55 |
| 16,384 keys, in a hash table or an array | 2.4, 1.2 | 1.45 |
| **Groups:** `count(*)` and a sum by text, 24 bytes each, 2,048 entries | 4.7 | **0.6 to 1.0** |
| The same with 124,000 to 131,000 entries | 11.8 | 1.6 |
| **Condition** as a bit for each row, 64 entries | 0.33 | **0.06** |
| 4,096 entries, any of them can pass | 0.38 | 0.36 |
| 4,096 entries, but only one passes, or all that do are next to each other | 0.38 | 0.06 |
| **Sum,** 64 entries, by counting codes | 0.26 | 0.32 |
| **Sum,** 64 entries, looking up 16 codes at once | 0.26 | 0.11 |

- **Counting is slower,** because the CPU has to load and store a counter for each row. Today, it only loads a value, and adds two at once.
- **Large dictionaries gain less in joins,** since their entries don't fit into the fastest cache. With 65,536 entries for each 131,072 rows, it was slower than today.
- **For the groups,** both columns are from different programs, and "by code" doesn't have the step at the end of each dictionary, see [below](#groups).

## What others do

| | |
|---|---|
| DuckDB 2.0.1 | [Joins](https://raw.githubusercontent.com/duckdb/duckdb/v2.0.1/src/execution/join_hashtable.cpp) look up each entry once, and keep where its match is. [Groups](https://raw.githubusercontent.com/duckdb/duckdb/v2.0.1/src/execution/aggregate_hashtable.cpp) do the same with a single key and fewer than 20,000 entries. [Hashes](https://raw.githubusercontent.com/duckdb/duckdb/v2.0.1/src/common/vector_operations/vector_hash.cpp) of entries are kept as well. [Conditions](https://raw.githubusercontent.com/duckdb/duckdb/v2.0.1/extension/parquet/decoder/dictionary_decoder.cpp) run once for each entry, and each row looks up a byte |
| [ClickHouse](https://raw.githubusercontent.com/ClickHouse/ClickHouse/master/src/Common/ColumnsHashing.h) | Keeps the group and the hash of each entry, for groups by its own type `LowCardinality` |
| [DataFusion](https://github.com/apache/datafusion/pull/21765) | Groups by columns with a dictionary have a path of their own since 2026 |
| [Velox](https://raw.githubusercontent.com/facebookincubator/velox/main/velox/docs/develop/aggregations.rst) | Doesn't use the codes of a file, but gives each different value of a key a small number. Several keys become a single number, and groups an array with up to 2M places |
| [Parquet-Select](https://www.microsoft.com/en-us/research/uploads/prod/2023/06/parquet-select-sigmod23.pdf) | Picks the codes of rows that are left while they're still packed. TPC-H Q6 gets 3.1 times as fast, and 1.7 times if the file has Snappy |

**Where we'd go further:**

- **Groups don't need a hash table at all** while a dictionary lasts, and several keys can share one array. DuckDB still goes to a slot of its table for each row, and only does that for a single key.
- **Joins never make the key,** unless something else needs it.
- **Rows and entries decide,** as they come, and not a fixed limit such as 20,000.

<a id="joins"></a>
## Step 1: joins

```sql
SELECT d_year, sum(ss_net_paid) FROM store_sales JOIN date_dim ON ss_sold_date_sk = d_date_sk WHERE d_moy = 11 GROUP BY 1
```

`ss_sold_date_sk` has at most 1,792 entries in a row group, and about 120,000 rows. Before, each row turned its code into a number and looked for that in `date_dim`.

1. **When a dictionary is new,** its entries go through the same lookup as rows do, 2,048 at once. So nothing new is needed for keys that are calculated, such as `x + 1`, or for texts. What comes out is a number for each entry: that of its match, or none.
2. **The reader puts that number in place of the value,** in the same loop that unpacks the codes. So it takes as long as reading the values.
3. **A small kernel leaves out the rows without a match.** The key itself is never there.

**When it's used** (`runtime/src/joins/by_code.rs`):

- **Once as many rows were looked up as there are entries.** If later dictionaries have about as many rows as the ones before, they don't have to wait, if it's already known how fast both ways are.
- **If it's faster.** Each thread measures 4 batches of both ways, and does that again after 512. So nobody needs a limit for the size of a dictionary. If its entries don't fit into the cache, or the stored table is only a range of numbers, the usual way wins.
- **It pauses** if there are no codes, or too few rows for each dictionary twice in a row: for 64 batches at first, and then for twice as many each time.

**What stays as it is:** joins by several columns, by time (`ASOF`), and tables on disk. So does a number that something else needs later, because it can't be read twice, and keys that null can be a part of, as with `IS NOT DISTINCT FROM`. Outer joins, `EXISTS`, several matches and further conditions work with the number of the match, so nothing changes for them.

**The interface has two more functions,** `dictionary` and `read_as`. A format that doesn't have them works as before. Only Parquet has them so far. For texts, codes already come through `read`.

**What it brings,** in CPU time on one core, compared with the same version without it:

| | All queries | At least 5% less | Most |
|---|---|---|---|
| TPC-DS | **-3.5%**, and -3.0% when it was measured again | 31 of 99 | Q96 -17%, Q88, Q70 and Q3 -11% |
| Join Order Benchmark | -1.4% | 6 of 113 | 17c -30%, 17d -29%, 17b -14% |
| TPC-H | -0.6% | 1 of 22 | Q5 -6% |
| ClickBench | -0.2% | 0 of 43 | It has no joins |

**What we've tried:**

- **Passing on the codes themselves** needed more code and was a bit slower, because looking up the number was a step of its own.
- **Leaving out rows without a match with a loop in Rust** took 2 ns for each row, and made Q88 of TPC-DS 28% slower. Our release builds check for overflows, so such loops belong in a kernel.
- **Keeping codes for numbers that are needed later** made no difference, although that's 1 in 10 rows of these joins in TPC-DS.

**What's left there:** in TPC-DS, joins by several columns or by a number that's needed later still take 14% of the CPU time, together with reading these columns. Reading the codes of only a few rows takes another 5%.

<a id="groups"></a>
## Step 2: groups

```sql
SELECT l_returnflag, l_linestatus, sum(l_quantity), count(*) FROM lineitem GROUP BY 1, 2     -- 3 and 2 entries
SELECT count(DISTINCT SearchPhrase) FROM hits                                                -- about 11,600 entries
```

**The code is the place of a group.** Each thread has an array with what groups keep, such as a count and a sum, and a row only changes the numbers at the place of its code. Nothing is hashed or compared. When the dictionary ends, each place with rows becomes a single row for the usual groups, with the entry as its key.

**How the places become groups** needed hardly anything new: they're the rows of another table. Its columns are the entries of the dictionaries, and the numbers so far. Rows that were [grouped before a join](../architecture/joins-and-subqueries.md) go to the final groups in the same way. So a key can also be calculated, such as `date_trunc('month', day)`, and that happens once for each place.

| | |
|---|---|
| **Several keys** | Up to four columns share an array, with a place for each combination: `a + b * codes of a`. All of them need codes. With `GROUP BY UserID, SearchPhrase`, there are too many, so it stays as it is |
| **Nulls** | They have the first place, before all entries |
| **Entries without any row** | Each place counts its rows. If that's 0, it never becomes a group |
| **`count(DISTINCT x)`** | The same: groups by `x`, which only count their rows |
| **A dictionary goes away** | Whoever reads the file says that before, with the new function `end_dictionaries`. Entries stay where they are until then |
| **The codes** | `read_as` without any numbers returns them as they are. With a list of all numbers from 0 on, it took 2 to 3% longer in ClickBench, and up to 29% in a grouping of `lineitem` with 10,000 suppliers |

**When it's used** (`runtime/src/groups/by_code.rs`):

- **If at least 1.25 rows come for each combination of entries,** going by how many rows the dictionaries before had. The first time, a thread waits until it has seen as many rows as combinations. It doesn't have to measure anything, because a row by code is always less work than a row by value.
- **If the array has at most 1 MB,** like the table of a thread.
- **It stops asking** until the next dictionaries if there are too many places, or no codes in 8 batches. In a first version, it stopped for 64 batches and more. Then ClickBench Q6 only gained 6% instead of 11%, because 16 of 28 row groups go on without codes in the last pages of `SearchPhrase`, and then parts of the next ones were missed as well.

**Filters don't have to come first anymore,** just because a key is a text. If only its codes are needed, the filter is in the same loop. In TPC-H Q1, that's another 16%, because nearly all rows pass.

**What stays as it is:**

- **Numbers that a filter or an aggregate also needs,** because they can only be read once, as values or as codes. That's why TPC-DS Q28 doesn't gain anything: `ss_list_price` is in the filter, in `avg` and in `count(DISTINCT ...)`. The same goes for `count(DISTINCT x)` if `x` is a number that can be null, because that's a filter as well.
- **`min` and `max` of texts, `string_agg`, the best row of each group,** and medians.
- **Two different `count(DISTINCT ...)`** in one query, and rows of a join.

**What it brings,** in CPU time on one core, compared with the joins by code alone. All results are the same:

| | Before, in ms | By code | |
|---|---|---|---|
| ClickBench Q5, `count(DISTINCT UserID)` | 70 | 40 | **-43%** |
| ClickBench Q16, a count for each `UserID` | 77 | 45 | **-41%** |
| TPC-H Q1 | 86 | 57 | **-34%** |
| ClickBench Q36, a count for each `ClientIP` | 62 | 42 | **-32%** |
| ClickBench Q6, `count(DISTINCT SearchPhrase)` | 112 | 100 | **-11%** |
| ClickBench Q13, a count for each `SearchPhrase` | 80 | 75 | -7% |
| TPC-DS Q28 | 111 | 111 | |

- **Everything else stays the same:** TPC-DS and the Join Order Benchmark change by 0.1%, and the queries that looked slower weren't when they ran again.
- **With all 8 cores,** Q5 takes 22 ms on the clock instead of 31, and 155 MB of memory instead of 193. Other programs ran meanwhile.
- **It's more than expected,** which was 13 to 20%. Merging also gets much cheaper: a thread sends one row for each entry of a row group to the partitions, and not each row.

**What's left there:** reading a number once, and using it as a code and as a value. With the codes, the engine could look up the values itself. That would help Q28, and also joins whose key something else needs later.

## Step 3: conditions, if at all

- **Only three cases are worth it:** up to 64 entries, a single entry that passes, or all of them next to each other. Otherwise, looking up a byte for each row takes as long as comparing the values.
- **It's the largest change for the smallest gain.** All conditions about numbers are a single loop today, and it would have to know which columns have codes in this batch.
- **At most, it's 3 to 8% of a benchmark** if both conditions and turning codes into numbers took no time at all. But most of these numbers are needed for joins and sums, not for conditions. TPC-H Q6 and ClickBench Q2 could gain 10 to 15%.
- **What leaves out more is there already:** pages and row groups where no entry can pass aren't read.

So we'd only look at it again after the first two steps, with the time that's left then. Looking up 16 codes at once would also help sums over columns with few values, such as ClickBench Q3. That's the same mechanism.

## What else could use codes

| | Estimate |
|---|---|
| **Joins with a text as the key** | Come with step 1 without any extra work. Hardly any query in our benchmarks joins by a text, but joins by a country or a product code are common |
| **`ORDER BY` a text with a `LIMIT`** | Compare each entry with the last row of the best ones, and not each row. Two queries in ClickBench, up to 10% each |
| **`ORDER BY` a text without one** | Little. Each row group has other codes, so the texts have to be compared at the end anyway |
| **Writing Parquet with the same dictionary** | At most 10 to 14% of the CPU time of `COPY (SELECT * ...)`, which is what finding the different values takes for `lineitem`, `store_sales` and ClickBench. It only works if a file is copied without a filter that leaves out most of it, because entries without a row would stay in the new file |
| **Leaving out the rest of a row group once all entries had a row,** for `SELECT DISTINCT x` | Saves decompressing. But only if there are few entries, and these queries are fast already |

**A different thing that the timers showed:** picking the codes of few rows takes 4 to 8 ns for each of them on average, and over 20 in some queries. That's 3.7% of TPC-DS. It's probably because a page can have many short runs, and all of them have to be walked through.

## Tests

- Random files with dictionaries, without, and with pages of both kinds in one column. With nulls, few rows left, one entry, and entries that no row has. All of them in Parquet and Vortex, compared with the same values in memory.
- The limits are options, so that tests with small tables get there.
- Files that nobody trusts: codes outside of their dictionary are an error before any of this sees them, as today.

## Open questions

None. The interface has three new functions for all of this: `dictionary`, `read_as` and `end_dictionaries`.
