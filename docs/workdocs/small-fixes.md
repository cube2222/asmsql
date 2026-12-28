# Small fixes

**Goal:** fix what was found while the documents were cleaned up on 2026-12-28. Each one is small, and gets a test that fails without it.

**Confirmed:**

4. **Filtering a subquery by a single table can read a slow file in vain.** `small_table` in `optimizer/narrow.rs` doesn't look at `is_slow`. A query over a CSV file takes 140 instead of 122 ms because of that.
5. **`max` and `min` of text read every row group.** Over ClickBench's 10 files, `SELECT max("URL")` takes 135 to 197 ms, and `ORDER BY "URL" DESC LIMIT 1` 37 to 52, because it starts with the best row groups. The same would help for all columns whose footers aren't exact, such as in ClickBench's Q7.
6. **A filter on text of several tables waits for all pairs,** if these tables come from a `WITH` or a subquery. `optimizer/pairs.rs` only notices it if they're joined directly. SQLStorm's `tpch/26230` doesn't finish within 15 s because of that, and takes DuckDB 113 ms.
8. **With `LIMIT`, text that can fail is calculated for all rows,** and not only for those that are returned. So `SELECT 'a' || (x + 1) ... ORDER BY y LIMIT 10` fails if `x + 1` overflows in any row, which is the only exception to our rule that an error in `SELECT` only counts for rows of the result. In a test with `CAST(s AS INTEGER) || 'x'`, calculating it late was also 39% faster.

**Seen in the code or in old notes, but not checked:**

- `shared` in `runtime/src/kernels.rs` holds a lock while it generates a kernel, so threads that need another one wait.
- The buffers for JSON and CSV don't count towards the memory limit.
- Planning takes too long with many joined subqueries: 0.6 ms for 10, and 5.8 for 60.
- Slower than in DuckDB, from SQLStorm: `tpcds/34955` (164 against 98 ms), `tpch/30216`, `tpch/34176` and `job/34468`.
- `job/34828` takes 1.6 GB the first time, and 4.1 GB after eight times in the same process, although it stays below its limit of 2 GB.
- Planning takes the cube of the time for subqueries within each other: 0.5 s for 100 levels, and 13 s for 300.
- `x IN (...)` can only have 5,000 numbers, and an `AND` or `OR` about 10,000 to 15,000 comparisons with numbers, because the generated code gets too large. Both are clear errors. DuckDB runs `x IN` with 10,000 numbers in 0.1 s, and our code compares each row with all of them. A join with the constants would be faster, and has no limit.
- `coalesce` with 1,000 arguments needs 0.7 GB for planning, and then has too much code. With 4,000, it's 11 GB.
- An endless recursion isn't noticed if its second part is a `UNION`, has a window function, or has a part that runs on its own, such as a subquery with a `LIMIT`. Then it still runs until the memory limit.
- `LATERAL` with a `LIMIT` needs about 1 GB where DuckDB needs 80 MB.
- Errors about broken JSON and CSV lines say which byte, but not which line. A few errors about broken Parquet files are technical, such as "range end index 9 out of range".

**Gaps in the tests:**

- 26 mistakes on purpose never ran in the code for stored tables of joins: nulls and texts in stored columns, places of rows, the Bloom filter while it's built, copies of matches, and skipping by whole tables.
- Two joins whose keys are the same text, put together from numbers, where that fails for some rows.
- Broken files were never read on macOS.
- `expressions::` fails with some other seeds, also before these fixes, such as `EXPRESSION_SEED=1001`, `3003`, `4004` and `5005`. In those that we looked at, the test was wrong: `x * 8 IS DISTINCT FROM 10` can't fail with us, because the constant moves to the other side, and we check some moments for overflow where DuckDB has more bits.
- `sets::` alone needs more than the 7 GB that `heavy.sh` allows, because `grouping_sets::many_groups` takes 3 GB and runs next to others.

**State:** numbers 1, 2, 3 and 7 are done, and the others aren't started.
