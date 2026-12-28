# Small fixes

**Goal:** fix what was found while the documents were cleaned up on 2026-12-28. Each one is small, and gets a test that fails without it.

**Confirmed:**

11. **A random test expects no error for rows that `OFFSET` skips,** but one is fine there, as Kuba [decided](../clarifications.md#errors). PostgreSQL, DuckDB and DataFusion fail as well if there's an `ORDER BY`. It happens if all rows have the same sort key, and that's known from the statistics: `SELECT f::INTEGER FROM t ORDER BY k LIMIT 3 OFFSET 2`, where `k` is always 1. So the test has to accept it, unless the fix is only a few lines in `with_late_columns` in `optimizer/late.rs`. (`RANDOM_SEED=5000`, `needed_values::random_values`)

12. **Without the optimization `Merging`, a `QUALIFY` about a text that's put together and also in `PARTITION BY` leads to a panic,** "is not a column". Users can't turn it off, so that's only a problem for tests, but `needed_rows::random_functions_of_results` fails with most seeds because of it, such as `RANDOM_SEED=5000`. The condition stays after the window, where no text can be made anymore. To repeat it, run `subqueries::try_queries` with `SUBQUERY_SEED=11000 SUBQUERY_WAY=4`, and this in `SUBQUERY_SQL`:

    ```sql
    SELECT t, row_number() OVER (PARTITION BY concat(t, ' ', length(t)) ORDER BY k) FROM (SELECT k, s AS t FROM a) AS q QUALIFY concat(t, ' ', length(t)) LIKE '%O%'
    ```

**Seen in the code or in old notes, but not checked:**

- Finding the order of very many joins takes too long: 60 joined subqueries take 330 ms with 10 rows each, and a chain of 100 joins 1.7 s. After each table that's stored, `smallest_first` in `optimizer/joins/rule.rs` decides about all that are left again. It could keep the order from before if the next table is the one that was expected.
- Slower than in DuckDB, from SQLStorm: `tpcds/34955` (164 against 98 ms), `tpch/30216`, `tpch/34176` and `job/34468`.
- With a value from a subquery on each of 100 levels, planning takes 3.7 s. Each value that's known makes a new program, and the front end goes through all levels again. Other subqueries within each other are fine: 300 levels take 0.1 to 1.6 s.
- `x <> 1 AND x <> 2 AND ...` compares each row with all of the numbers, and with more than 10,000 to 15,000, it's a clear error. `x = 1 OR x = 2` is already the same as `x IN (1, 2)`, so this could become `x NOT IN (1, 2)`. But then, row groups that only have one of these values wouldn't be skipped anymore.
- `coalesce` with 4,000 texts that are put together takes 27 s and 2.4 GB, before it's a clear error. With numbers and columns, it's fine.
- An endless recursion isn't noticed if its second part is a `UNION`, has a window function, or has a part that runs on its own, such as a subquery with a `LIMIT`. Then it still runs until the memory limit.
- One random subquery over lists doesn't finish within 60 s in two of eight ways to run it: with "only outer values", and with tables that can only be read once. It comes with seed 4 if `random_subqueries_over_lists` runs 100 queries for each seed, and not 50. It was like that before lists got numbers.
- The same two ways take 90 s for this query, and only notice at the end that it was cancelled, because a single thread does everything. The usual plan takes 0.4 s. Users can't choose either of the two, but sources such as PostgreSQL would need the second one. To repeat it, run `subqueries::try_queries` with `RANDOM_SEED=2000 SUBQUERY_SEED=12001 SUBQUERY_WAY=7`, and this in `SUBQUERY_SQL`:

  ```sql
  SELECT (SELECT count(*) FROM c AS t14 JOIN c AS t15 ON t14.k = t15.k WHERE t14.k = t1.k AND NOT EXISTS (SELECT t16.k FROM c AS t16 WHERE t16.m = t14.k AND (t1.x + t16.m > t15.id OR t14.y + t16.y = 3) INTERSECT ALL SELECT t17.k FROM d AS t17 WHERE t17.m = t14.k)) FROM a AS t1
  ```
- `LATERAL` with a `LIMIT` needs about 1 GB where DuckDB needs 80 MB.
- Rows that a `LIMIT` removes can still fail a query if they come from a side of a `UNION ALL` that runs on its own, such as one with groups. The sides that are read in place are fine.

**Gaps in the tests:**

- Broken files were never read on macOS.

**State:** the first ten are done. Numbers 11 and 12 are confirmed and open, and the others have to be checked first.
