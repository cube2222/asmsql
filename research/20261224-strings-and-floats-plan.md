# Strings and floats: detailed plan

The plan for [step 2](../current_status.md#2-strings-and-floats), and how far it is. It builds on the [design for strings](20261223-operators-architecture.md#strings), which Kuba agreed to on 2026-12-23.

**Status on 2026-12-24:** everything is built and merged. The [results](20261224-strings-to-csv-results.md) have careful measurements of everything, but not from the M4 yet.

**Everything here is a plan.** Kuba gave the go-ahead for the base and the parallel tracks on 2026-12-24, before the details were written down. So the details are from Claude, and Kuba hasn't commented on them yet.

## The base

**Done.** It has what several tracks need, so that they change the same files less often than [last time](../current_status.md#working-in-parallel).

### What worked right after it

The [tracks](#the-tracks) have added a lot since then.

- **Columns with `VARCHAR`, `FLOAT` and `DOUBLE`,** in memory and in Parquet files. All common encodings can be read, but only in a simple way so far: plain, dictionary, delta-length and `BYTE_STREAM_SPLIT`.
- **Text** in results, `= 'x'`, `<> 'x'`, `IS NULL` and `count`.
- **Floats** in results, in comparisons with constants, as keys in `GROUP BY` and `ORDER BY`, and in `min`, `max` and `count`.
- **Everything else failed with an error,** such as `LIKE`, grouping or sorting by text, and calculating with floats.

### How it works

- **Text is two 64-bit numbers to generated code.** A column with text stands for the first one, and `ExprKind::Rest` for the second one. So the steps that move numbers around can move strings as well.
- **A function of text is read like a column.** `ExprKind::OfText` becomes a `PipelineColumn` with a `TextFunction`, and the pipeline only gets its results. If a page has a dictionary, it's calculated once per entry, unless the dictionary has more entries than were needed so far. Some come from SQL, such as `LIKE` and the length. Two are only used by the engine: `Hash`, and `Prefix`, which is the first 8 bytes as a number to sort by.
- **Floats are compared by their order,** an integer that sorts like the float. `ExprKind::FloatOrder` gets it, and `FromFloatOrder` goes back. The bounds of a float column are also about its order, so filters skip row groups without further changes.
- **Tables only hand out the columns that are asked for** (`Columns` in `batch.rs`). A thread can first run the filters on their own (`Pipelines::filters`), and then read the other columns only for the rows that are left. For this, each pipeline over the table has a second version without the filter (`OverTable::left`).
- **When it filters first:** always if the query reads text. Otherwise, once 32 batches had fewer than one in 8 rows left, and until more are left again, or until none of the columns gains from it. Columns with a dictionary do, and so do plain numbers if less than one in 32 rows is left. Delta-packed ones don't, because their differences have to be added up.
- **Results have copies of their strings,** which count towards the memory limit.

### How fast it is

Queries that existed before, compared with the version before the base. The two took turns, best runs in ms:

| Query | M4, before | M4, after | Graviton5, before | Graviton5, after |
|---|---|---|---|---|
| Narrow filter on a sorted column, PyArrow's file | 5.25 | 3.50 | 8.82 | 6.38 |
| `LIMIT 10` with a rare filter | 1.57 | 1.02 | 1.43 | 1.03 |
| The best 10 rows, 8 columns | 5.18 | 4.24 | 4.86 | 3.93 |
| Filter and sum, delta-packed, half of the rows | 4.10 | 4.18 | 3.97 | 4.06 |
| One user in ClickBench | 1.83 | 1.88 | 1.80 | 1.96 |

**At first, most other queries got 1 to 3% slower on Graviton5,** and very short ones up to 9%. On the M4, it was between 5% faster and 8% slower where nothing should have changed, which is partly noise. Most of that is [fixed](#what-made-the-base-slower).

Speed with text and floats wasn't measured then. The first, rough numbers are with the [tracks](#the-tracks).

Source: `scripts/compare/compare.py`, compared with revision `pkmumuop`

### What made the base slower

Measured on 2026-12-24 on a Graviton5 with 4 cores (`m9g.xlarge`), not on the M4 yet. Times in ms with a single thread, because small differences are easier to see that way. Each is the median over 9 to 10 processes, of the best run in each:

| Query | Before the base | With the base | Now |
|---|---|---|---|
| Filter and five aggregates, delta-packed | 51.3 | 52.3 | 50.9 |
| Filter and sum, delta-packed | 28.6 | 29.3 | 28.9 |
| `GROUP BY`, 1% pass a filter | 41.8 | 43.5 | 41.3 |
| The best 10 rows, few different keys | 20.8 | 21.5 | 18.6 |
| ClickBench, sums | 11.4 | 11.9 | 10.7 |
| Narrow filter on a sorted column | 0.62 | 0.66 | 0.62 |

The versions didn't all run in the same session, so the middle column is calculated from its ratio to the first one.

- **Functions weren't inlined anymore,** because they are used in more places now. Finding the kernel for an encoding happens several times per batch and column, so that one is always inlined again.
- **Making room in partitions** looked at all 256 of them for every batch, even for 20 rows. It took twice as long as before, for no reason that we know. Now it remembers how much certainly fits, and most batches skip it.
- **Footers took longer to read,** because of floats. The smallest and largest value are in there twice, and now only one of them is converted.
- **Filtering first needs more kernels,** which takes longer than a very short query can gain. So it only starts after 32 batches without any rows left, counted over all threads.

Two changes made queries faster than before the base:

- **Columns that could have nulls but don't** no longer get a bitmap for each batch, if a single run of levels covers it. That's where the 7 to 10% for ClickBench's sums and the best 10 rows come from.
- **Decoded values start at a cache line.** That made queries on delta-packed data 0.5 to 2.5% faster.

**What's left:** with all 4 cores, the 32 queries are 4% faster than before the base on average, and some are still 1 to 4% slower, by at most about 0.2 ms. Planning takes 0.013 to 0.023 ms longer, because every pipeline over a table is built twice. For TPC-H's Q6, that leaves about 0.1 ms that we can't explain. Its threads don't work longer, so they must be waiting for something.

Source: `scripts/compare/compare.py`, and scripts for single threads and for sampling functions that weren't kept

### A test that failed once

`s3::failures_are_tried_again` had failed once on Graviton5. The fake S3 server calculated a checksum of the whole file for each request. On a busy machine, that took longer than the 200 ms that this test waits for an answer, so all 10 attempts could time out. With 24 copies of the test on a single core, all 42 that finished failed. Without the checksum, all 48 passed. The engine itself was fine.

## The tracks

Each one gets an agent and a workspace of its own. The [rules](../current_status.md#working-in-parallel) are the same as last time.

### 1. Reading strings

**Done.** Measured by the agent for this track, on a busy Graviton5 with a single thread, so these are only rough. Best runs in ms, over 2M synthetic strings unless noted otherwise:

| Query | Before | After |
|---|---|---|
| `= 'x'`, up to 12 bytes, lengths first | 25.2 | 6.1 |
| The same, if a filter leaves 0.1% of the rows | 24.1 | 3.1 |
| `= 'x'`, plain, not compressed, 10% nulls | 9.2 | 6.9 |
| `= 'x'` on URLs, plain, Snappy | 50.3 | 48.0 |
| ClickBench, `SearchPhrase <> ''` | 46.1 | 41.6 |
| TPC-H, two sums and a count, 1% of the rows left | 8.3 | 5.7 |

- **Plain strings gain nothing if few rows are left,** because finding one means walking the lengths of all before it. Longer ones are limited by Snappy anyway.
- **Snappy's long literals are only used in place for pages with the lengths first** that hardly compressed. For strings of hexadecimal digits, it made queries 5 to 18% slower, because Snappy still finds a few copies in them, and each of those needs up to 64 KB of earlier output.

What was planned:

- **Generated kernels** for plain and delta-length pages, which are simple Rust loops now (`read_plain` and `lengths` in `parquet/text.rs`), and for looking up entries of a dictionary.
- **`DELTA_BYTE_ARRAY`,** also for decimals.
- **Only the rows that are left.** Today, all codes or strings of a batch are found first, and only the functions and copies are limited to some rows. The same for dictionary-encoded numbers, which would make filtering first worthwhile more often.
- **Use long literals of Snappy in place,** if it helps. Pages with strings are always decompressed as a whole now.
- **Strings in the random Parquet files** of the tests, which don't have any yet.

### 2. String functions

**Done,** also for keys that are text after grouping. Careful measurements only exist for [ClickBench's queries](20261224-strings-to-csv-results.md#clickbench-and-tpc-h), and not for synthetic strings. A rough one on a busy machine had 24 of 25 queries 1.5 to 3.7x faster than the better of DuckDB and DataFusion. The exception compares two columns of short strings in the same table, where DuckDB takes 1 ms and we take 15. (Measured by the agent for this track)

- **`LIKE`, `ILIKE`, `<`, `IN`, `BETWEEN`, comparing two columns, `length` and `strlen`,** as generated code with SIMD.
- **Functions of a string after grouping,** such as `HAVING k LIKE 'a%'`. There, no column is read, so the code has to go into the loop over groups. `TextFunction::emit` is made for that.
- **The order of filters** changes between morsels, by how long each takes and how many rows it removes. Filters that can fail have to stay last. Each filter now relies on what the ones before it have ruled out, which has to change for this.
- **Skipping row groups** by the smallest and largest string. These can be shortened in the footer.

### 3. Grouping by strings

**Done.** Careful measurements only exist for [ClickBench's queries](20261224-strings-to-csv-results.md#clickbench-and-tpc-h), and not for synthetic strings. The agent for this track measured 11 kinds of keys on a busy Graviton5, from memory and from files. All were 1.3 to 4.6x faster than the better of DuckDB and DataFusion, except for 1,000 long keys in a file, where DuckDB took 24 ms and we took 34.

- **The hash is made of rounds of AES,** which the CPU has instructions for. It takes 2.4 ns for a string with 13 to 64 bytes, instead of 3.8 for the one from the base. Its first bits decide about partitions and slots, so a test checks how evenly it spreads difficult strings, such as numbers, dates, and long shared beginnings.
- **Each partition of a thread has its own memory for strings.** Before, waiting for strings that were all over the memory took over 40% of the time when merging repeated keys.
- **`min` and `max` keep three numbers per group:** the string, and a place for its copy that the group uses again. So sorted input doesn't need a new copy for every row.
- **`max(URL)` is slower than in DataFusion** (354 instead of 210 ms). It skips row groups using the statistics, and we don't.

What was planned:

- **The hash is stored next to the key,** and compared first. Longer keys are copied once per new group. Generated code can't allocate, so one way is to write down which groups are new, and to copy their strings after each batch.
- **`min` and `max` of text,** with and without groups.
- **A good and fast hash function.** The one from the base is simple.

### 4. Sorting by strings

**Done,** and [measured carefully](20261224-strings-to-csv-results.md#strings) later. [How it works](20261223-sorting-results.md#strings) is in the note on sorting. The agent for this track measured this on a busy Graviton5 with 4 cores, best of 9 runs in ms, over 5M rows in a file. Each query returns the key and an integer:

| Key | DuckDB | DataFusion | Ours |
|---|---|---|---|
| Random, 32 bytes | 373 | 346 | 62.2 |
| Random, 4 to 12 bytes | 190 | 238 | 55.1 |
| 100 different ones | 250 | 140 | 25.8 |
| URLs with a long common start | 1,101 | 623 | 120.7 |
| Sorted already | 96 | 250 | 26.1 |
| Sentences, 30% nulls | 369 | 289 | 93.9 |
| Two keys, 100 different strings and an integer | 623 | 573 | 79.2 |
| An integer, with URLs in the result | 251 | 198 | 41.8 |

Other queries, best of 5, with 10M rows from ClickBench or 6M from TPC-H:

| Query | DuckDB | DataFusion | Ours |
|---|---|---|---|
| `URL` and `UserID`, by `URL` | 4,027 | 1,122 | 417 |
| The 10 URLs with the most rows | 241 | 307 | 121 |
| TPC-H's Q1 | 45 | 74 | 21.2 |

- **The best groups by a string** looked slower than in DataFusion in one noisy run. They [aren't](20261224-strings-to-csv-results.md#strings).
- **Queries without strings didn't get slower,** by 0.6% on average over 32 of them, which is less than the noise.
- **Sharing the copies of equal strings** wasn't faster, and took 23% more CPU time for ClickBench's `Title`. But it halved the memory there, from 458 to 230 MB for 1M rows, so it's an option if memory matters.
- **ClickBench: 31 of the 43 queries ran after this.** 8 need `COUNT(DISTINCT)`, and 4 needed the [functions](20261224-functions-plan.md), which were built right after.

Source: `cargo bench -p cli -- "sort, text"` for the first table, and a script that wasn't kept for the second

What was planned:

- **The first 8 bytes go into the row,** as the number that `Prefix` returns. Only rows where these are the same are compared further.
- **Strings in rows that are sorted by something else.** Their copies are the difficult part, because a `LIMIT` throws most rows away again.
- **The best row groups first,** also for text.

### 5. Floats

**Done,** and [measured carefully](20261224-strings-to-csv-results.md#floats) later. In those of the agent for this track, on a busy Graviton5, all queries were 2.0 to 8.6x faster than the better of DuckDB and DataFusion over 10M rows in memory, and 1.6 to 4.2x from files.

What was planned:

- **Calculations:** `+`, `-`, `*`, `/`, `%`, the negative, casts, and literals such as `1e3`. Mixing them with whole numbers, decimals, and the other size of float.
- **`//` and `%` for whole numbers.** They fail if the divisor is 0.
- **`sum` and `avg`,** also in groups. The state is a float, so merging needs its own kind of addition.
- **Faster comparisons.** With a constant that isn't `NaN`, a single float instruction gives the right result, without calculating the order first.
- **A kernel for `BYTE_STREAM_SPLIT`,** which is a slow loop in Rust now (`join` in `parquet/column.rs`).

What floats should do in detail, and why, is in the [note on semantics](20261223-sql-semantics.md#floats-and-text).

### Where they overlap

- **Grouping (3) and floats (5)** both add a kind of state and a way to merge it (`build/states.rs`, `Merge`, `runtime/src/totals.rs`). To prepare for that, a state can now take several fields, which are merged together. Sums with two halves already use it.
- **Functions (2) and reading (1)** meet in `parquet/text.rs`. Reading finds the strings, and functions only see `Text`.
- **Functions (2), grouping (3) and sorting (4)** need the order of whole strings. `compare_texts` in `compiler/src/text.rs` has the code for that.
- **All of them** add cases to `front_end/expression.rs` and `Step`.

## Afterwards

- Merge the tracks one after the other. After each merge, look for what one side assumes and the other one changed, and test both together.
- Add queries over strings and floats to the benchmark that aren't from ClickBench: different lengths, numbers of different values, shares of rows that pass, and nulls.
- A full benchmark on both machines, and then the notes.

**Goals:** 30 ClickBench queries run (31 did), the prototype's two string queries are within 10% of it, and everything is faster than DuckDB and DataFusion.
