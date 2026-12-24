# Strings and floats: detailed plan

The plan for [step 2](../current_status.md#2-strings-and-floats), and how far it is. It builds on the [design for strings](20261223-operators-architecture.md#strings), which Kuba agreed to on 2026-12-23.

**Status on 2026-12-24:** the base is built and tested. The five tracks haven't started.

**Everything here is a plan.** Kuba gave the go-ahead for the base and the parallel tracks on 2026-12-24, before the details were written down. So the details are from Claude, and Kuba hasn't commented on them yet.

## The base

**Done.** It has what several tracks need, so that they change the same files less often than [last time](../current_status.md#working-in-parallel).

### What works now

- **Columns with `VARCHAR`, `FLOAT` and `DOUBLE`,** in memory and in Parquet files. All common encodings can be read, but only in a simple way so far: plain, dictionary, delta-length and `BYTE_STREAM_SPLIT`.
- **Text** in results, `= 'x'`, `<> 'x'`, `IS NULL` and `count`.
- **Floats** in results, in comparisons with constants, as keys in `GROUP BY` and `ORDER BY`, and in `min`, `max` and `count`.
- **Everything else fails with an error,** such as `LIKE`, grouping or sorting by text, and calculating with floats.

### How it works

- **Text is two 64-bit numbers to generated code.** A column with text stands for the first one, and `ExprKind::Rest` for the second one. So the steps that move numbers around can move strings as well.
- **A function of text is read like a column.** `ExprKind::OfText` becomes a `PipelineColumn` with a `TextFunction`, and the pipeline only gets its results. If a page has a dictionary, it's calculated once per entry, unless the dictionary has more entries than were needed so far. There are four functions: `Equals`, `Length`, `Hash` and `Prefix`, which is the first 8 bytes as a number to sort by. Only the first one can be used from SQL yet.
- **Floats are compared by their order,** an integer that sorts like the float. `ExprKind::FloatOrder` gets it, and `FromFloatOrder` goes back. The bounds of a float column are also about its order, so filters skip row groups without further changes.
- **Tables only hand out the columns that are asked for** (`Columns` in `batch.rs`). A thread can first run the filters on their own (`Pipelines::filters`), and then read the other columns only for the rows that are left. For this, each pipeline over the table has a second version without the filter (`OverTable::left`).
- **When it filters first:** always if the query reads text. Otherwise, after a batch in which no rows were left, and until more than one in 8 are left again. For numbers, reading only some values isn't faster yet, but reading none is, because whole pages aren't even decompressed.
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

**One goal isn't met: no query should be slower.** On Graviton5, most of the 32 queries take 1 to 3% longer, and very short ones up to 9%. On the M4, it's between 5% faster and 8% slower where nothing should have changed, which is partly noise. We haven't looked for the reason. Two candidates are the extra work for each batch in `batch.rs`, and one more kernel to compile when a thread starts to filter first (about 0.04 ms).

Speed with text and floats hasn't been measured at all.

Source: `scripts/compare/compare.py`, compared with revision `pkmumuop`

### Open before the tracks start

- **The slowdown above.** The goal was that nothing gets slower.
- **A test failed once on Linux:** `s3::failures_are_tried_again`, when all tests ran at the same time on Graviton5. We didn't keep the error, and don't know the reason. The base didn't change the code for S3. On the M4, the test passed 89 times in a row, also with 16 of them at once, and it passed in the next full run on a Graviton5 with 4 cores. All other tests passed everywhere.

## The tracks

Each one gets an agent and a workspace of its own. The [rules](../current_status.md#working-in-parallel) are the same as last time.

### 1. Reading strings

- **Generated kernels** for plain and delta-length pages, which are simple Rust loops now (`read_plain` and `lengths` in `parquet/text.rs`), and for looking up entries of a dictionary.
- **`DELTA_BYTE_ARRAY`,** also for decimals.
- **Only the rows that are left.** Today, all codes or strings of a batch are found first, and only the functions and copies are limited to some rows. The same for dictionary-encoded numbers, which would make filtering first worthwhile more often.
- **Use long literals of Snappy in place,** if it helps. Pages with strings are always decompressed as a whole now.
- **Strings in the random Parquet files** of the tests, which don't have any yet.

### 2. String functions

- **`LIKE`, `ILIKE`, `<`, `IN`, `BETWEEN`, comparing two columns, `length` and `strlen`,** as generated code with SIMD.
- **Functions of a string after grouping,** such as `HAVING k LIKE 'a%'`. There, no column is read, so the code has to go into the loop over groups. `TextFunction::emit` is made for that.
- **The order of filters** changes between morsels, by how long each takes and how many rows it removes. Filters that can fail have to stay last. Each filter now relies on what the ones before it have ruled out, which has to change for this.
- **Skipping row groups** by the smallest and largest string. These can be shortened in the footer.

### 3. Grouping by strings

- **The hash is stored next to the key,** and compared first. Longer keys are copied once per new group. Generated code can't allocate, so one way is to write down which groups are new, and to copy their strings after each batch.
- **`min` and `max` of text,** with and without groups.
- **A good and fast hash function.** The one from the base is simple.

### 4. Sorting by strings

- **The first 8 bytes go into the row,** as the number that `Prefix` returns. Only rows where these are the same are compared further.
- **Strings in rows that are sorted by something else.** Their copies are the difficult part, because a `LIMIT` throws most rows away again.
- **The best row groups first,** also for text.

### 5. Floats

- **Calculations:** `+`, `-`, `*`, `/`, `%`, the negative, casts, and literals such as `1e3`. Mixing them with whole numbers, decimals, and the other size of float.
- **`//` and `%` for whole numbers.** They fail if the divisor is 0.
- **`sum` and `avg`,** also in groups. The state is a float, so merging needs its own kind of addition.
- **Faster comparisons.** With a constant that isn't `NaN`, a single float instruction gives the right result, without calculating the order first.
- **A kernel for `BYTE_STREAM_SPLIT`,** which is a slow loop in Rust now (`join` in `parquet/column.rs`).
- **Using the largest value of a float column for more than filters,** if a writer is known to leave it out when there's a `NaN`. So far, [only filters](20261223-sql-semantics.md#floats-and-text) use it, and `ORDER BY x DESC` with a `LIMIT` can't skip row groups.

What floats should do in detail, and why, is in the [note on semantics](20261223-sql-semantics.md#floats-and-text).

### Where they overlap

- **Grouping (3) and floats (5)** both add a kind of state and a way to merge it (`build/states.rs`, `Merge`, `runtime/src/groups.rs`).
- **Functions (2) and reading (1)** meet in `parquet/text.rs`. Reading finds the strings, and functions only see `Text`.
- **Functions (2) and sorting (4)** both need `<` for whole strings.
- **All of them** add cases to `front_end/expression.rs` and `Step`.

## Afterwards

- Merge the tracks one after the other. After each merge, look for what one side assumes and the other one changed, and test both together.
- Add queries over strings and floats to the benchmark that aren't from ClickBench: different lengths, numbers of different values, shares of rows that pass, and nulls.
- A full benchmark on both machines, and then the notes.

**Goals:** 30 ClickBench queries run, the prototype's two string queries are within 10% of it, and everything is faster than DuckDB and DataFusion.
