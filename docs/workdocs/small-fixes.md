# Small fixes

**Goal:** fix what was found while the documents were cleaned up on 2026-12-28. Each one is small, and gets a test that fails without it.

**Decided by Kuba on 2026-12-28, and open:**

- Rows with the same key don't have to stay in the order of the file anymore, for `row_number()` and all other window functions, `DISTINCT ON`, `arg_max` and `arg_min`. For `arg_max`, that took 8 to 12% of the time with 100 to 1,000 groups and few equal keys. Measure each without it, and keep whatever is faster. `ties_are_always_the_same` in `tests/queries/windows.rs` tests the old promise.

**Confirmed, and open:**

- **Grouping before a join is given up too early if there are many groups.** TPC-DS Q22 takes 12 times the CPU time for 5 times the data (`scripts/growth.py "tpcds q22"`). At scale factor 1, it groups `inventory` by item first, with 40 ns for each row. At 5, that was only tried with 32,426 rows for 54,000 items, so nearly every row was a new group, and it looked slow: 1,585 ns, against 174 for looking up each row. With 10M rows, it would have paid off. So a trial has to be long enough for the number of different keys, which is known here from the stored table, or it has to be tried again later. (`GroupsFirst` in `joins/`) Measured while the machine was busy, so the numbers are rough. Since every grouping has hashes of its own, on 2026-12-30, it takes 0.07 s of CPU time at scale factor 1 and 0.55 at 5. Before, it was 0.11 and 0.56. Whether the trial is still too short wasn't checked.


- **`json_strip_nulls` and `json_merge_patch` take very long for values that are nested extremely deeply,** over 40 s for 300,000 levels, because each level is copied again for the one around it. Nobody has such values by chance.

- **`coalesce((SELECT max(n) FROM t WHERE ...), '2') + 1` fails if `n` is an `INTEGER`, and it's known while planning that there are no rows.** The null looks like a plain `NULL` then, so `'2'` stays a text. With all other types, it works.

**Larger ones, found with SQLStorm on 2026-12-30.** All queries are our own, over TPC-H at scale factor 1, and were measured next to other jobs:

- **A. A join whose condition is a subquery about the other table.** This one is for the agent that works on subqueries:

  ```sql
  SELECT s_name, count(*) FROM supplier JOIN orders ON o_orderkey IN (SELECT l_orderkey FROM lineitem WHERE l_suppkey = s_suppkey) WHERE s_suppkey <= 100 GROUP BY s_name
  ```

  We make all pairs of the 100 suppliers and all orders first, and only then look for matches. That takes over 6 GB and fails, and DuckDB needs 0.5 s. The same goes for `EXISTS`, for `FROM supplier, orders WHERE ...`, and for a `LEFT JOIN`, which works, but takes 4 s and 5.7 GB. With all 10,000 suppliers, DuckDB takes about 50 s. The different pairs of `l_suppkey` and `l_orderkey` could be one more table in the join, and then nothing makes all pairs. In a random sample of 1,000 queries, 10 needed too much memory only in ours, and 6 of these have this shape.
- **B. Few rows with large tables to the right of `LEFT JOIN`s.** For an inner join, the few rows filter the other tables before they are stored. For a `LEFT JOIN`, they could do the same, but `part` is stored with all of its 200,000 rows here:

  ```sql
  SELECT k, count(l_partkey), max(p_name) FROM (SELECT o_orderkey AS k FROM orders ORDER BY o_totalprice DESC LIMIT 100) LEFT JOIN lineitem ON l_orderkey = k LEFT JOIN part ON p_partkey = l_partkey GROUP BY k
  ```

  At this size, we're still about as fast as DuckDB. In `tpcds/8075`, where such a table has 1.9 million rows, we took 117 ms and DuckDB 41.
- **C. Grouping before a join that multiplies rows.** Each supplier has about 6,000 customers in the same nation, so 10,300 lines become 62 million rows. DuckDB adds the lines of each nation up first, and joins these totals with the number of customers. It takes 33 ms, and we take 270. With all lines, there are too many rows for us:

  ```sql
  SELECT n_name, sum(l_extendedprice), count(*) FROM lineitem JOIN supplier ON l_suppkey = s_suppkey JOIN customer ON c_nationkey = s_nationkey JOIN nation ON n_nationkey = s_nationkey
  WHERE l_shipdate >= DATE '1998-11-01' GROUP BY n_name
  ```
- **D. `x IN (SELECT ...) OR x IS NULL` after a `LEFT JOIN`.** The condition is only about `lineitem`, but it's checked for the joined rows, and all of these are stored before that. That takes 2.3 GB for this one:

  ```sql
  SELECT count(*), max(o_comment), max(c_comment) FROM customer JOIN orders ON c_custkey = o_custkey LEFT JOIN lineitem ON l_orderkey = o_orderkey
  WHERE l_shipdate IN (SELECT o_orderdate FROM orders WHERE o_orderkey < 100) OR l_shipdate IS NULL
  ```
- **E. Rounding a quotient of decimals that's exactly in the middle.** `round(3250.05 / 6, 2)` is 541.67 here, and 541.68 in PostgreSQL and DuckDB, because 541.675 as a float is a bit less. For `round(2495.85 / 6, 2)`, we return 415.98 like PostgreSQL, and DuckDB 415.97. `/` returns a float by Kuba's decision. So an exact result is only possible where the planner sees `round(a / b, n)` over decimals and whole numbers.

**To measure when nothing else runs:**

- The slowest open queries of SQLStorm on their own: `tpch/27776`, `tpcds/8075`, `tpcds/26325`, `tpcds/12579`, `job/3865`, `tpcds/10855`, `tpcds/26643` and `job/27379`.
- Which of the seven queries with another result have ties, with the new check of `scripts/sqlstorm.py`. It has only been tried with `tpch/4532`.
- The open part of the Join Order Benchmark, with more than 7 GB for the job. It was stopped there, and nobody knows yet which query needed so much.

**Seen in the code or in old notes, but not checked:**

- Finding the order of very many joins takes too long: 60 joined subqueries take 330 ms with 10 rows each, and a chain of 100 joins 1.7 s. After each table that's stored, `smallest_first` in `optimizer/joins/rule.rs` decides about all that are left again. It could keep the order from before if the next table is the one that was expected.
- Slower than in DuckDB, from SQLStorm: `tpcds/34955` (164 against 98 ms), `tpch/30216`, `tpch/34176` and `job/34468`.
- With a value from a subquery on each of 100 levels, planning takes 3.7 s. Each value that's known makes a new program, and the front end goes through all levels again. Other subqueries within each other are fine: 300 levels take 0.1 to 1.6 s.
- `x <> 1 AND x <> 2 AND ...` compares each row with all of the numbers, and with more than 10,000 to 15,000, it's a clear error. `x = 1 OR x = 2` is already the same as `x IN (1, 2)`, so this could become `x NOT IN (1, 2)`. But then, row groups that only have one of these values wouldn't be skipped anymore.
- `coalesce` with 4,000 texts that are put together takes 27 s and 2.4 GB, before it's a clear error. With numbers and columns, it's fine.
- An endless recursion isn't noticed if its second part is a `UNION`, has a window function, or has a part that runs on its own, such as a subquery with a `LIMIT`. Then it still runs until the memory limit.
- `LATERAL` with a `LIMIT` needs about 1 GB where DuckDB needs 80 MB.
- Groups that go to partitions take much more memory than they need. Each thread has 256 of them, and each starts with room for 4,096 groups, because a whole batch could go to a single one. For 40,000 rows in a file of 1 MB, `SELECT max(few), count(DISTINCT short), min(short) FROM t GROUP BY sorted, many` (the table is in `groups_of_texts` in `tests/queries/parquet.rs`) takes 780 MB with 8 threads, and DuckDB 170. It's still faster (0.02 s against 0.05), but it counts towards the limit of a query.
- Names from the same `SELECT` that use the one before twice, as in `a - b AS x, x * x AS y, y * y AS z`, double the time for planning with each name: 10 take 10 ms, 12 take 130 and 14 take 760. Each use is a copy of the whole expression. Instead, an item that's used several times, and that's more than a column, could be a column that's calculated below: `SELECT x, x * x AS y FROM (SELECT *, a - b AS x FROM t)`. `Level` in `front_end/level.rs` already puts a query below the others for window functions. An item that can fail has to stay a copy if it's only used within a `CASE`, because otherwise, it fails for rows that don't need it. It's rare that so many build on each other, so this can wait.
- A subquery in `SELECT` is also calculated for rows that a subquery in `WHERE` or `HAVING` leaves out, if both need the values of the outer rows from a query of their own. `Level::store` then returns the rows from before the filter, which are stored already. It's allowed that such a row makes the query fail, but it may be faster to store the rows that are left: `SELECT (SELECT b.id + a.x FROM b LIMIT 1) FROM a WHERE (SELECT a.s FROM c LIMIT 1) IS DISTINCT FROM a.s`.
- Rows that a `LIMIT` removes can still fail a query if they come from a side of a `UNION ALL` that runs on its own, such as one with groups. The sides that are read in place are fine.

**Not supported yet, although DuckDB can run them.** Our random queries come across these, but rarely. The tests print what isn't supported, and don't fail:

- An `ASOF JOIN` where the right side of the inequality is a constant: `SELECT a.id, b.id FROM a ASOF JOIN (SELECT id, k, 5 AS n FROM b) AS b ON a.k = b.k AND a.x >= b.n`. All matches are equally good then.
- A subquery in `FROM` on the left of a `RIGHT` or `FULL JOIN` that uses the table before it, and also the query around it: `SELECT id, (SELECT count(*) FROM d JOIN LATERAL (SELECT x FROM b WHERE b.k = d.k AND b.x < a.x) AS t ON true FULL JOIN c ON d.k = c.k) FROM a`.
- A `FULL JOIN` in a subquery that depends on others, if one side is a join whose condition is always false: `SELECT id, (SELECT 3 FROM (SELECT d.m FROM b JOIN d ON b.x = 5 AND false) AS t FULL JOIN (SELECT 6 AS n) AS u ON t.m = 1 WHERE u.n = c.k) FROM c`.

- **Rare functions:** `jaro_winkler_similarity`, `sem`, aggregates such as `skewness` with `DISTINCT`, `histogram` of lists and structs, and in frames that slide over the rows `mode`, `sum(DISTINCT x)`, `median(DISTINCT x)` and quantiles of texts. `skewness` and `kurtosis` lose digits if values are far from 0 and close to each other, because they're differences of averages of powers.
- **`CREATE TABLE` with types, and `INSERT INTO`.** There are only temporary tables that are made from a query.
- **Parquet files with LZ4 or Brotli.**
- **In JSON:** `json_tree`, `json_structure`, `@>` and `?` with something that isn't a constant, `JSON_TABLE` with `ERROR ON ERROR`, defaults or nested columns, and in the conditions of paths, methods such as `@.size()` and calculations. `json_structure` is only useful with `from_json`, which needs `STRUCT`.
- An aggregate in the `FROM` of a subquery that's about the query around it: `SELECT k, (SELECT count(*) FROM unnest(array_agg(x)) AS u (v)) FROM t GROUP BY k`. It works in the `SELECT` of another subquery in there: `FROM (SELECT unnest(array_agg(x)) AS v)`.
- **Intervals with several parts in a few rare places,** such as `1 month` or `1 day 26:00:00`: `mode`, `sum(DISTINCT ...)` and `array_agg(DISTINCT ...)` of them, comparing or grouping lists of them, and `UNION` without `ALL` in a recursion. These compare all bytes, and 24 hours and 1 day have different ones. They'd have to compare the first 8 bytes, which are the length, as groups already do (`grouped` in `front_end/intervals.rs`), and return one of the values that are the same. A list would need a key with only the lengths, as `with_lengths` in `front_end/lists.rs` makes for constants. A recursion compares whole rows, so it would have to know for which columns only the start counts.
- Decimals that need more than 64 bits, in a few places: in lists, also with `array_agg`, in `median` and other quantiles, `mode`, `sum(DISTINCT x)`, `avg(DISTINCT x)`, `hash`, recursions, and as the key of a `RANGE` frame with an offset. All of them are clear errors, and so are columns of Parquet files with more than 38 digits. In JSON files, such numbers become floats.

**Gaps in the tests:**

- Random subqueries never have `USING`, `QUALIFY`, frames of windows, `WITH RECURSIVE`, JSON, times, intervals, or newer functions such as `strptime`, `to_char` and `generate_series`.
- Their tables have at most 200 rows. Options treat them as large ones, but that doesn't reach everything.
- In random joins without a subquery, no value ever fails. In subqueries, casts do, but never sums that are too large, or a division by zero.
- If a query fails in DuckDB and in ours, nobody compares why. If a value fails for a row that may not be needed, or in the condition of a join, both results are fine. That's counted, and may only be rare.
- Six queries in 4,600 aren't compared with anything, because only we can run them. PostgreSQL checks the others that DuckDB can't run, if it's installed in `local/tools/postgres`.
- Broken files were never read on macOS.

**State:** the twelve confirmed ones are done. The others have to be checked first.
