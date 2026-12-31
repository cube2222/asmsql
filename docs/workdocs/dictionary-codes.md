# Working with dictionary codes instead of values

Designed on 2026-12-31. Nothing is built yet.

**Goal:** if a column only has codes for the entries of a dictionary, do expensive things once for each entry, and not for each row. ([Step 13](../current_status.md) of the action plan, which Kuba wants)

**In short:**

- **Joins gain the most:** looking up a key once for each entry could save 4 to 7% of TPC-DS, and up to a quarter in single queries. That wasn't on our list so far, and DuckDB does it already.
- **Groups come second:** about 1% of ClickBench and TPC-H, and hardly anything elsewhere. But it's 6 to 20% in six of 277 queries, such as `count(DISTINCT SearchPhrase)` and TPC-H Q1.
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

`ss_sold_date_sk` has at most 1,792 entries in a row group, and about 120,000 rows. Today, each row turns its code into a number and looks for that in `date_dim`.

1. **When a dictionary is new,** its entries go through the same lookup as rows do today, 2,048 at once. So nothing new is needed for keys that are calculated, such as `x::BIGINT`, or for texts. What comes out is a number for each entry: its match, or none.
2. **For each row,** the code picks that number, which has a kernel already. Another small one leaves out the rows without a match.
3. **The key itself isn't calculated,** unless something else needs it. Then it's only for the rows that are left.

**When it's used:** once as many rows were looked up as there are entries, as for functions of text today. So few rows, or a dictionary with nearly as many entries as rows, stay as they are.

**Memory:** 4 bytes for each entry, thread and join, which count towards the limit of the query. In Vortex, many pieces can share a dictionary, so its entries are looked up even less often.

**What stays as it is:** joins by several columns, by time (`ASOF`), and tables on disk. Outer joins, `EXISTS`, several matches and further conditions work with the number of the match, so nothing changes for them.

**It needs one more function in the interface,** because numbers only come as values so far:

```rust
/// A column with numbers as codes, if all rows of the batch have some. `None` if not, or if the format can't do that.
fn codes(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<Codes>> { Ok(None) }
```

A format that doesn't have it works as before. For texts, codes already come through `read`, from Parquet and from Vortex.

**First, it's only a trial.** The table above promises more than a whole engine can keep. If TPC-DS doesn't take at least 3% less CPU time, or something else gets more than 1% slower, it stays out.

<a id="groups"></a>
## Step 2: groups

```sql
SELECT l_returnflag, l_linestatus, sum(l_quantity), count(*) FROM lineitem GROUP BY 1, 2     -- 3 and 2 entries
SELECT count(DISTINCT SearchPhrase) FROM hits                                                -- about 11,600 entries
```

**The code is the number of a group.** Each thread has an array with a state for each entry, and a row only changes the one at its code. Nothing is hashed or compared. When the dictionary ends, each state becomes a row for the usual groups, with the text and the numbers so far. Two parts of that exist already: groups that go by a number instead of a hash (`Numbered` in `build/states.rs`), and grouping rows before something expensive (`EarlyStage`).

The cases where that isn't enough:

| | |
|---|---|
| **Several keys** | Codes are put together: `a + b * entries of a`. That works if all of them have codes, and there are at most 65,536 combinations. With `GROUP BY UserID, SearchPhrase`, there are too many, so it stays as it is |
| **A new dictionary with each row group** | The states move to the usual groups then. That costs as much for each entry as a row does today. So there have to be at least twice as many rows as entries |
| **More groups than fit into the cache** | The array can take 1 MB, like the tables of threads today. `UserID` in ClickBench has up to 124,000 entries, so a count fits. For wider states, it's the usual way. And today, such rows go to partitions one by one. Then only each entry does, which also makes merging them cheaper |
| **Entries without any row,** because of a filter, or because the file has them for no reason | Each state counts its rows. If that's 0, it never becomes a group |
| **Nulls** | They get a code of their own, after all others |
| **`count(DISTINCT x)`** | Groups without a state. A byte for each entry says whether there was a row |
| **Aggregates that can't be put together from parts,** such as `string_agg` and medians | As today |

**What we expect,** from the time that their groups take today:

| | Today, in ms | Less |
|---|---|---|
| ClickBench Q6, `count(DISTINCT SearchPhrase)` | 112 | 20% |
| ClickBench Q5, `count(DISTINCT UserID)` | 70 | 19% |
| ClickBench Q16 and Q36, a count for each `UserID` or `ClientIP` | 76, 63 | 14%, 13% |
| TPC-H Q1 | 85 | 10 to 20% |
| TPC-DS Q28, six times `count(DISTINCT ss_list_price)` | 114 | 6% |

Merging gets cheaper as well for the first four, which isn't in there. All other queries have several keys with too many combinations, keys from a joined table, or hardly any rows in groups.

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

1. **Joins first, or groups?** I'd take joins, because they could help 30 to 61 of 99 queries in TPC-DS by at least 5%, and groups only one of them. But groups by text need nothing from the interface.
2. **Is one more function in the interface fine?** Without it, joins by code only work for texts, and that isn't worth it.
