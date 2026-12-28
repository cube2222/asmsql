# Small fixes

**Goal:** fix what was found while the documents were cleaned up on 2026-12-28. Each one is small, and gets a test that fails without it.

**Confirmed:**

1. **A broken Parquet file ends the process with a panic,** instead of an error, if its footer says that a column has 0 bytes. It's `range.end - 1` in `is_resident` in `runtime/src/storage.rs`.
2. **A `WHERE` with thousands of `OR`s ends the process** with a stack overflow. 3,500 work, and 5,500 don't. DuckDB can run them. `stacker` is only used for nested queries and `UNION` so far.
3. **An endless recursion is only noticed if no column is stored.** With `WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT 2 FROM r)`, `SELECT count(*) FROM r` is an error right away, as [decided](../clarifications.md#subqueries-and-recursion). But `SELECT n FROM r` runs until the memory limit, with 15 GB. `has_no_columns` in `runtime/src/recursion.rs` should ask whether the second part uses a column, and not whether one is stored.
4. **Filtering a subquery by a single table can read a slow file in vain.** `small_table` in `optimizer/narrow.rs` doesn't look at `is_slow`. A query over a CSV file takes 140 instead of 122 ms because of that.
5. **`max` and `min` of text read every row group.** Over ClickBench's 10 files, `SELECT max("URL")` takes 135 to 197 ms, and `ORDER BY "URL" DESC LIMIT 1` 37 to 52, because it starts with the best row groups. The same would help for all columns whose footers aren't exact, such as in ClickBench's Q7.
6. **A filter on text of several tables waits for all pairs,** if these tables come from a `WITH` or a subquery. `optimizer/pairs.rs` only notices it if they're joined directly. SQLStorm's `tpch/26230` doesn't finish within 15 s because of that, and takes DuckDB 113 ms.
7. **`TRY_CAST` from `BIGINT` to `INTEGER`** isn't supported.
8. **With `LIMIT`, text that can fail is calculated for all rows,** and not only for those that are returned. So `SELECT 'a' || (x + 1) ... ORDER BY y LIMIT 10` fails if `x + 1` overflows in any row, which is the only exception to our rule that an error in `SELECT` only counts for rows of the result. In a test with `CAST(s AS INTEGER) || 'x'`, calculating it late was also 39% faster.

**Seen in the code or in old notes, but not checked:**

- `shared` in `runtime/src/kernels.rs` holds a lock while it generates a kernel, so threads that need another one wait.
- The buffers for JSON and CSV don't count towards the memory limit.
- The error for endless recursions has some false positives, which Kuba didn't want. Examples are `x IN (SELECT 6 FROM r)`, and `HAVING` over an outer join with the recursion.
- Planning takes too long with many joined subqueries: 0.6 ms for 10, and 5.8 for 60.
- Slower than in DuckDB, from SQLStorm: `tpcds/34955` (164 against 98 ms), `tpch/30216`, `tpch/34176` and `job/34468`.
- `job/34828` takes 1.6 GB the first time, and 4.1 GB after eight times in the same process, although it stays below its limit of 2 GB.
- `LATERAL` with a `LIMIT` needs about 1 GB where DuckDB needs 80 MB.
- Errors about broken JSON and CSV lines say which byte, but not which line. A few errors about broken Parquet files are technical, such as "range end index 9 out of range".

**Gaps in the tests:**

- 26 mistakes on purpose never ran in the code for stored tables of joins: nulls and texts in stored columns, places of rows, the Bloom filter while it's built, copies of matches, and skipping by whole tables.
- Two joins whose keys are the same text, put together from numbers, where that fails for some rows.
- Broken files were never read on macOS.

**State:** nothing is started.
