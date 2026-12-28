# Small fixes

**Goal:** fix what was found while the documents were cleaned up on 2026-12-28. Each one is small, and gets a test that fails without it.

**Confirmed:**

9. **Names from `WITH` that are used twice double the time for planning on each level.** With `t1 AS (... FROM t0 AS p JOIN t0 AS q ...)`, `t2` the same over `t1` and so on, 18 levels take 2.9 s, and 20 take 12.6. `Source::new` in `front_end/tables.rs` makes the `Body` of a name again for each use, also for all names within. The planner had the same problem, and `results_that_are_read_twice_on_many_levels` tests that.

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
- One random subquery over lists doesn't finish within 60 s in two of eight ways to run it: with "only outer values", and with tables that can only be read once. It comes with seed 4 if `random_subqueries_over_lists` runs 100 queries for each seed, and not 50. It was like that before lists got numbers.
- `LATERAL` with a `LIMIT` needs about 1 GB where DuckDB needs 80 MB.
- `SELECT count(*), max("URL")` still reads all of the column (42 instead of 18 ms), although the footers have the count. If they have all counts that a query needs, only the smallest and largest values have to be looked for.
- Two kinds of rows that a `LIMIT` removes can still fail a query: those from a side of a `UNION ALL`, and those that `OFFSET` skips without an `ORDER BY`. That also goes for numbers.
- Errors about broken JSON and CSV lines say which byte, but not which line. A few errors about broken Parquet files are technical, such as "range end index 9 out of range".

**Gaps in the tests:**

- 26 mistakes on purpose never ran in the code for stored tables of joins: nulls and texts in stored columns, places of rows, the Bloom filter while it's built, copies of matches, and skipping by whole tables.
- Two joins whose keys are the same text, put together from numbers, where that fails for some rows.
- Broken files were never read on macOS.
- `expressions::` fails with some other seeds, also before these fixes, such as `EXPRESSION_SEED=1001`, `3003`, `4004` and `5005`. In those that we looked at, the test was wrong: `x * 8 IS DISTINCT FROM 10` can't fail with us, because the constant moves to the other side, and we check some moments for overflow where DuckDB has more bits.
- `sets::` alone needs more than the 7 GB that `heavy.sh` allows, because `grouping_sets::many_groups` takes 3 GB and runs next to others.

**State:** all eight confirmed ones are done, and what's left has to be checked first.
