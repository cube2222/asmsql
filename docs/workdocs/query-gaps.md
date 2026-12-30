# Gaps around queries

The second round of step 10. On 2026-12-30, we tried 105 statements that people might write, many of them rare, and 54 didn't work. These are the ones worth adding. Kuba agreed to the list.

## What to build

Each group is merged on its own, in this order:

1. **Exploring data** (done)
   - `SUMMARIZE t` and `SUMMARIZE SELECT ...`, with the columns of DuckDB. It should read the table only once, and take the bounds from the footers where they are exact.
   - `USING SAMPLE 10`, `USING SAMPLE 10%`. `TABLESAMPLE` works already.
   - `max(x, 3)`, `min(x, 3)`, `arg_max(x, y, 3)` and `arg_min(x, y, 3)`: lists of the best ones for each group.
2. **Small syntax** (done)
   - `LIKE ANY ('a%', 'b%')`, `LIKE ALL`, the same with `ILIKE` and with a list. It should become one search for all patterns if they're constants.
   - `string_agg(x, ',') WITHIN GROUP (ORDER BY y)`, and `listagg`. (These worked already.)
   - `FETCH FIRST 3 ROWS WITH TIES`.
   - `GLOB`, `try(...)`, `POSITIONAL JOIN`.
   - `HUGEINT` as another name for `DECIMAL(38, 0)`, if nothing speaks against it. Then `UHUGEINT` stays an error.
3. **Rare aggregates** are done: `histogram`, `skewness`, `kurtosis`, `entropy`, `approx_top_k`, and `geomean`.
4. **`median`, other quantiles and `count(DISTINCT x)` over sliding frames** are done. The design is [below](#quantiles-and-different-values-in-sliding-frames).
5. **`CREATE TEMP TABLE x AS SELECT ...`,** which is stored in memory until the call of `sqlasm` ends, and counts towards the memory limit. It's for results that several statements use, such as three files that are written from one expensive query. Views run their query again each time.

Not in here: macros and `SHOW TABLES`, because nothing stays between two calls of `sqlasm`.

## Quantiles and different values in sliding frames

For `median(x) OVER (ORDER BY t ROWS 99 PRECEDING)` and `count(DISTINCT x) OVER (...)`, nothing can be added up, because each frame needs its own order, or has to know what else is in there.

**What others do:**

- **DuckDB** has two ways for quantiles ([source of 2.0.1](https://github.com/duckdb/duckdb/blob/v2.0.1/extension/core_functions/include/core_functions/aggregate/quantile_state.hpp)). If the first two frames have more than three quarters of their rows in common, it's a skip list with the values of the frame. Otherwise, it's a merge sort tree over the partition, where each frame looks up its value. For different values, it has a merge sort tree as well.
- **The merge sort tree** is from [Vogelsgesang et al. 2022](https://dl.acm.org/doi/10.1145/3514221.3526184), of which we could only read a summary. It works for frames that jump around.
- **DataFusion** keeps the values of a frame in a list, and looks for the middle of it again for each row. ([source](https://github.com/apache/datafusion/blob/main/datafusion/functions-aggregate/src/percentile_cont.rs)) PostgreSQL has neither of them in frames.

**Ours can be simpler, because in SQL, frames never move backwards.** From one row to the next, some rows leave at the front and some come in at the end. And all rows of a partition are known before the first frame. So:

1. **Sort the values of the partition once,** which gives each row a rank from 0 on.
2. **A frame is a bitmap with a bit for each rank.** A row that comes in sets its bit, and one that leaves clears it. Above that, there are smaller bitmaps that say which words have any bits, so the next bit in either direction is at most a few steps away.
3. **A pointer for each quantile** stays at its bit. Each row moves the place where it should be by at most one, so it goes to the next bit or the one before.

```text
values   7 3 9 1 5      ranks  3 1 4 0 2
frame of rows 1 to 3    bits   0 1 0 1 1      the median is the second one, rank 3, which is 7
```

That takes the same time for each row, whatever the size of the frame is. A skip list needs more for larger frames, and so does a tree. A bitmap has one bit for each row of the partition, instead of the values of a tree on each level.

**Different values** are easier: a counter for each value, and how many of these aren't 0.

**Large partitions** are shared by threads, as for all other functions. Each one starts with the first frame of its rows, for which it sets all bits at once. Finding the ranks is split between them as well.

**What's possible:** all quantiles of numbers, dates and times, `count(DISTINCT x)` for all types, and frames with `ROWS`, `RANGE`, `GROUPS` and `EXCLUDE`. Not `mode`, quantiles of texts, `median(DISTINCT x)` or `sum(DISTINCT x)`.

**This is done,** in plain Rust. Different values became even simpler: each row knows the last and the next one with the same value, so nothing has to be counted. How fast it is, is in the [notes](../research/20261228-grouping-and-sorting.md#quantiles-and-different-values-in-frames).

## Smaller ones, found on 2026-12-30

They came up while over 400 statements were tried for the [page about features](../features.md). They can go into any of the commits above. All but the first two and the last one are done. `jaro_winkler_similarity` is left out, because only DuckDB has it and it needs a kernel of its own.

- **A named pipe is read as an empty file, without an error.** With `mkfifo p.csv` and 5 rows in it, `count(*)` is 0. The same goes for a link to `/dev/stdin`. The agent for files does this one.
- **A Parquet column with UUIDs can't be read,** so `SELECT *` and `DESCRIBE` fail for the whole file. It could be text, as `uuid()` returns. Also for the agent for files.
- `asmsql --help` and `--version` print nothing.
- A file that doesn't exist gives "there is no table `missing.csv`".
- `a && b` and `a @> b` for lists, which `sql-semantics.md` lists, but which don't work. `list_has_any` and `list_has_all` do.
- Functions: `format`, `printf`, `isnan`, `make_interval`, `list_where`, `array_union`, `array_except`, `strip_accents`, `jaro_winkler_similarity`, `sha1`. Only those that at least two of the others have, or that are easy.
- `hex(255)` is `ff`, and `FF` in DuckDB. Check what the others do.
- Parquet with LZ4 or Brotli is rare, and has no plan.

## Rules

- Where the others disagree, PostgreSQL, DuckDB and DataFusion are checked, and the choice goes to [choices to review](choices-to-review.md). If all three agree, we do the same.
- Everything that works goes to `scripts/semantics/differences.py` and the tests with typical queries, too.
- Whatever SQLStorm has shown in step 7 can be added to this list.
