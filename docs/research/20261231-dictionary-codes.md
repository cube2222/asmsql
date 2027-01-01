# Working with codes instead of values

If a column has codes for the entries of a dictionary, expensive things only have to be done once for each entry, and not for each row. This is what we measured for that on 2026-12-31, on a Graviton5 with 8 cores, mostly with a single one. How it works now is in the pages about [joins](../architecture/joins-and-subqueries.md) and [groups](../architecture/grouping-and-sorting.md).

**In short:**

- **Joins gain the most:** TPC-DS takes 3 to 3.5% less CPU time, and 31 of its 99 queries at least 5% less. Before we measured where the time goes, that wasn't on our list. DuckDB does it as well.
- **Groups hardly matter for a whole benchmark,** but six of 277 queries take 7 to 43% less time, such as `count(DISTINCT UserID)` and TPC-H Q1.
- **Conditions would be five times as fast,** but hardly any query spends much time there.
- **Counting codes for a sum isn't faster.**

## How much time it was before

All queries on one core, before codes were used for any of this, with timers around each batch. The fastest of 3 runs, as a share of the CPU time:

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

| | By value | By code |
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

- **Counting is slower,** because the CPU has to load and store a counter for each row. By value, it only loads one, and adds two at once.
- **Large dictionaries gain less in joins,** since their entries don't fit into the fastest cache. With 65,536 entries for each 131,072 rows, it was slower than by value.
- **For the groups,** both columns are from different programs, and "by code" doesn't have the step at the end of each dictionary, see [below](#groups-by-code).

## What others do

| | |
|---|---|
| DuckDB 2.0.1 | [Joins](https://raw.githubusercontent.com/duckdb/duckdb/v2.0.1/src/execution/join_hashtable.cpp) look up each entry once, and keep where its match is. [Groups](https://raw.githubusercontent.com/duckdb/duckdb/v2.0.1/src/execution/aggregate_hashtable.cpp) do the same with a single key and fewer than 20,000 entries. [Hashes](https://raw.githubusercontent.com/duckdb/duckdb/v2.0.1/src/common/vector_operations/vector_hash.cpp) of entries are kept as well. [Conditions](https://raw.githubusercontent.com/duckdb/duckdb/v2.0.1/extension/parquet/decoder/dictionary_decoder.cpp) run once for each entry, and each row looks up a byte |
| [ClickHouse](https://raw.githubusercontent.com/ClickHouse/ClickHouse/master/src/Common/ColumnsHashing.h) | Keeps the group and the hash of each entry, for groups by its own type `LowCardinality` |
| [DataFusion](https://github.com/apache/datafusion/pull/21765) | Groups by columns with a dictionary have a path of their own since 2026 |
| [Velox](https://raw.githubusercontent.com/facebookincubator/velox/main/velox/docs/develop/aggregations.rst) | Doesn't use the codes of a file, but gives each different value of a key a small number. Several keys become a single number, and groups an array with up to 2M places |
| [Parquet-Select](https://www.microsoft.com/en-us/research/uploads/prod/2023/06/parquet-select-sigmod23.pdf) | Picks the codes of rows that are left while they're still packed. TPC-H Q6 gets 3.1 times as fast, and 1.7 times if the file has Snappy |

**Where we go further:**

- **Groups don't need a hash table at all** while a dictionary lasts, and several keys can share one array. DuckDB still goes to a slot of its table for each row, and only does that for a single key.
- **Joins never make the key,** unless something else needs it.
- **Rows and entries decide,** as they come, and not a fixed limit such as 20,000.

## Joins by code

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

## Groups by code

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

## Conditions by code aren't worth it for now

- **Only three cases are worth it:** up to 64 entries, a single entry that passes, or all of them next to each other. Otherwise, looking up a byte for each row takes as long as comparing the values.
- **It's the largest change for the smallest gain.** All conditions about numbers are a single loop today, and it would have to know which columns have codes in this batch.
- **At most, it's 3 to 8% of a benchmark** if both conditions and turning codes into numbers took no time at all. But most of these numbers are needed for joins and sums, not for conditions. TPC-H Q6 and ClickBench Q2 could gain 10 to 15%.
- **What leaves out more is there already:** pages and row groups where no entry can pass aren't read.

Looking up 16 codes at once would also help sums over columns with few values, such as ClickBench Q3. That's the same mechanism.

## What else could use codes

| | Estimate |
|---|---|
| **Joins with a text as the key** | Came with the joins above, without any extra work. Hardly any query in our benchmarks joins by a text, but joins by a country or a product code are common |
| **`ORDER BY` a text with a `LIMIT`** | Compare each entry with the last row of the best ones, and not each row. Two queries in ClickBench, up to 10% each |
| **`ORDER BY` a text without one** | Little. Each row group has other codes, so the texts have to be compared at the end anyway |
| **Writing Parquet with the same dictionary** | At most 10 to 14% of the CPU time of `COPY (SELECT * ...)`, which is what finding the different values takes for `lineitem`, `store_sales` and ClickBench. It only works if a file is copied without a filter that leaves out most of it, because entries without a row would stay in the new file |
| **Leaving out the rest of a row group once all entries had a row,** for `SELECT DISTINCT x` | Saves decompressing. But only if there are few entries, and these queries are fast already |

**A different thing that the timers showed:** picking the codes of few rows takes 4 to 8 ns for each of them on average, and over 20 in some queries. That's 3.7% of TPC-DS. It's probably because a page can have many short runs, and all of them have to be walked through.
