# Small fixes

**Goal:** fix what was found while the documents were cleaned up on 2026-12-28. Each one is small, and gets a test that fails without it.

**Decided by Kuba on 2026-12-28, and open:**

- Rows with the same key don't have to stay in the order of the file anymore, for `row_number()` and all other window functions, `DISTINCT ON`, `arg_max` and `arg_min`. For `arg_max`, that took 8 to 12% of the time with 100 to 1,000 groups and few equal keys. Measure each without it, and keep whatever is faster. `ties_are_always_the_same` in `tests/queries/windows.rs` tests the old promise.

**Confirmed, and open:**

- A text in a condition that's put together can fail for a row where the condition before it is null, although that decides it already. `SELECT count(*) FROM (VALUES (NULL::INT, 9223372036854775807), (3, 1)) t(a, b) WHERE a = 3 OR (a = 1 AND (b + 1)::TEXT LIKE '5%')` says "out of range", and should return 1. With `b + 1 > 5` instead of the text, it does. DuckDB and DataFusion return 1, and PostgreSQL fails as well. Found with `RANDOM_SEED=13` in `expressions::sorted_and_limited`.

- **Grouping before a join is given up too early if there are many groups.** TPC-DS Q22 takes 12 times the CPU time for 5 times the data (`scripts/growth.py "tpcds q22"`). At scale factor 1, it groups `inventory` by item first, with 40 ns for each row. At 5, that was only tried with 32,426 rows for 54,000 items, so nearly every row was a new group, and it looked slow: 1,585 ns, against 174 for looking up each row. With 10M rows, it would have paid off. So a trial has to be long enough for the number of different keys, which is known here from the stored table, or it has to be tried again later. (`GroupsFirst` in `joins/`) Measured while the machine was busy, so the numbers are rough.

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
- Groups that go to partitions take much more memory than they need. Each thread has 256 of them, and each starts with room for 4,096 groups, because a whole batch could go to a single one. For 40,000 rows in a file of 1 MB, `SELECT max(few), count(DISTINCT short), min(short) FROM t GROUP BY sorted, many` (the table is in `groups_of_texts` in `tests/queries/parquet.rs`) takes 780 MB with 8 threads, and DuckDB 170. It's still faster (0.02 s against 0.05), but it counts towards the limit of a query.
- Names from the same `SELECT` that use the one before twice, as in `a - b AS x, x * x AS y, y * y AS z`, double the time for planning with each name: 10 take 10 ms, 12 take 130 and 14 take 760. Each use is a copy of the whole expression. Instead, an item that's used several times, and that's more than a column, could be a column that's calculated below: `SELECT x, x * x AS y FROM (SELECT *, a - b AS x FROM t)`. `Level` in `front_end/level.rs` already puts a query below the others for window functions. An item that can fail has to stay a copy if it's only used within a `CASE`, because otherwise, it fails for rows that don't need it. It's rare that so many build on each other, so this can wait.
- Rows that a `LIMIT` removes can still fail a query if they come from a side of a `UNION ALL` that runs on its own, such as one with groups. The sides that are read in place are fine.

**Gaps in the tests:**

- Broken files were never read on macOS.

**State:** the twelve confirmed ones are done. The others have to be checked first.
