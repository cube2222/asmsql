# Small fixes

**Goal:** fix what was found while the documents were cleaned up on 2026-12-28. Each one is small, and gets a test that fails without it.

**Decided by Kuba on 2026-12-28, and open:**

- Rows with the same key don't have to stay in the order of the file anymore, for `row_number()` and all other window functions, `DISTINCT ON`, `arg_max` and `arg_min`. For `arg_max`, that took 8 to 12% of the time with 100 to 1,000 groups and few equal keys. Measure each without it, and keep whatever is faster. `ties_are_always_the_same` in `tests/queries/windows.rs` tests the old promise.

**Confirmed, and open:**

- **A filter that removes nothing makes common dashboards up to three times as slow.** If several groupings by month are joined, the first one only has 80 months, so the planner filters the tables of the others by these months. (`narrow_by_results` in `optimizer/outer_first.rs`) But every row has one of them. So a simple grouping becomes a join with a lookup for each row. Without that rule, three such groupings at scale factor 5 take 153 ms of CPU time instead of 534. **To fix it,** it could notice while it runs that all rows of the first batches pass, or not even try if the key can't have many more values than the filter. It also happens with two of them:

  ```sql
  WITH o AS (SELECT date_trunc('month', o_orderdate) AS m, sum(o_totalprice) AS total FROM orders GROUP BY m),
       l AS (SELECT date_trunc('month', l_shipdate) AS m, sum(l_quantity) AS shipped FROM lineitem GROUP BY m)
  SELECT o.m, total, shipped FROM o LEFT JOIN l ON o.m = l.m ORDER BY o.m
  ```
- **`json_strip_nulls` and `json_merge_patch` take very long for values that are nested extremely deeply,** over 40 s for 300,000 levels, because each level is copied again for the one around it. Nobody has such values by chance.

**What Parquet files can have, and we can't read** (Kuba agreed to these on 2026-12-30, and to bytes with a fixed length, which are done). They come once Parquet has a crate of its own (step 14), most useful first:

1. **Columns that are only null.** They have the logical type `UNKNOWN`. PyArrow writes them for columns without any value, as far as we know.
2. **LZ4,** in both ways that it's stored: `LZ4_RAW`, and the older one from Hadoop.
3. **`FLOAT16`,** as for embeddings. It becomes a `FLOAT`.
4. **Brotli.**

`VARIANT` can follow later, as our `JSON`. BSON, LZO and geographic types are left out. Whether something new was added to the format recently, such as ALP for floats, has to be checked.

**Limits with hundreds of columns** (2026-12-30). 25 kinds of queries work with 200 columns, also if they have nulls, and most with 300 to 2,000. What doesn't:

- **`DISTINCT`, `UNION` and `GROUP BY` with 300 or more keys that can be null** are an error, because the code for finding a group has all keys and pointers to their columns at the same time. It would have to compare them one after the other, or in several loops.
- **`GROUP BY ALL ORDER BY ALL` with 100 mixed columns** is an error for the same reason. Either of the two alone works.
- **Groups with more than 1,000 numbers** are an error, such as `min` and `max` of 200 texts with `GROUP BY`. A text takes three of them. Splitting them would mean several groupings with the same keys, whose results are joined.

**Found with SQLStorm on 2026-12-30:**

- **Rounding a quotient of decimals that's exactly in the middle.** `round(3250.05 / 6, 2)` is 541.67 here, and 541.68 in PostgreSQL and DuckDB, because 541.675 as a float is a bit less. For `round(2495.85 / 6, 2)`, we return 415.98 like PostgreSQL, and DuckDB 415.97. `/` returns a float by Kuba's decision. So an exact result is only possible where the planner sees `round(a / b, n)` over decimals and whole numbers.

**The first few rows with all columns take three times as much CPU time on 8 cores as on one** (2026-12-31). That's ClickBench Q24, `SELECT * FROM hits WHERE "URL" LIKE '%google%' ORDER BY "EventTime" LIMIT 10`: 129 ms on one core, always within a few ms, and usually 340 to 450 on 8, with anything from 220 to 460. People write such queries often. On 8 cores, 16 to 23 of the 28 row groups are read, but that doesn't explain it: with exactly 19, it's still 220 to 460 ms. First, compare how many row groups, rows and pages are read on one core. Threads probably read many columns of rows that turn out not to be needed, because the bound for the best rows isn't known yet. Another guess is memory: 1.3 GB at its peak on 8 cores, which the system has to hand out first.

**[Tables of PostgreSQL](../architecture/postgresql.md),** most useful first (2027-01-01):

- **The first groups,** such as `GROUP BY day ORDER BY day LIMIT 10` with an index on `day`. Only ten days would have to be read, and we ask for all.
- **The first rows of the left side of a `LEFT JOIN`,** with `ORDER BY ... LIMIT`. Today, that only works for a single table.
- **Conditions for `jsonb`,** such as `@>`, which can have an index. With `postgres_query`, they already work.
- **Joins between two of its tables,** if few rows come out. Keys from a join get close to that if one of them is small.
- **If keys from a join take longer than expected,** the rest could be read in ranges, without the keys that are done.
- **`sum(price * amount)` with many different values in both** sends all rows. The server would have to multiply, which is slow there.
- **Numbers as text over slow networks,** because they have a third fewer bytes than in binary.
- To measure: a real network with TLS, and a table that's larger than the memory of the server. All limits come from a table in memory.

**To measure when nothing else runs:**

- The slowest open queries of SQLStorm on their own: `tpch/27776`, `tpcds/8075`, `tpcds/26325`, `tpcds/12579`, `job/3865`, `tpcds/10855`, `tpcds/26643` and `job/27379`.
- Which of the seven queries with another result have ties, with the new check of `scripts/sqlstorm.py`. It has only been tried with `tpch/4532`.
- The open part of the Join Order Benchmark, with more than 7 GB for the job. It was stopped there, and nobody knows yet which query needed so much.

**Seen in the code or in old notes, but not checked:**

- **Starting the program only takes about 0.06 ms longer than on 2026-12-30,** and not 0.5. With fresh copies of both, `SELECT 1` takes 1.34 ms of CPU time with `235fdd31`, and 1.39 on 2027-01-01. The rest was how the files are in the page cache: the same program takes 1.50 ms as a copy, and 2.29 ms as the linker wrote it.
  - **What's longer is loading a larger program.** It has 1 MB of tables with addresses, such as the names of all functions, and the loader writes all of these addresses at each start. That takes 250 page faults.
  - **With a fixed address, it would take 1.08 ms,** because these are in the file already. That's `-C relocation-model=static` for `cli`, and only works on Linux. But then the code of the program is always at the same place in memory, which makes it easier to attack with a broken file, if there's ever a mistake that lets one write where it shouldn't. So that's for Kuba to decide.
- **Equal texts could share a copy in results.** `copy_texts` copies the text of each row, also if they're all the same. Sharing all equal ones [was tried](../research/20261228-reading-files.md): ClickBench's `Title` took 230 MB instead of 458 for 1M rows, but 23% more CPU time. Stored tables of joins have a cheaper way, `Copied` in `joins/store.rs`. It only compares addresses, so it finds texts from the same dictionary, and it pauses if that hardly ever helps. That isn't measured for results yet.
- **Marking rows of a join** (`joins/marks.rs`) is a loop in Rust, and takes up to 20% more or less time from build to build, although nothing in it has changed. TPC-DS Q95 took 98 ms of CPU time with one build, 109 with the next, and 99 with the one after that (2026-12-30). A kernel would always be the same, and probably faster.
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

- **Rare functions:** `jaro_winkler_similarity`, `sem`, `entropy` and `geomean` with `DISTINCT`, `histogram` of lists and structs, and in frames that slide over the rows `mode`, `sum(DISTINCT x)`, `median(DISTINCT x)` and quantiles of texts.
- **Two tables with the same name from different schemas,** as in `FROM shop.public.orders JOIN shop.archive.orders ON public.orders.id = archive.orders.id`. The error says that `orders` is ambiguous, and `AS` helps. With different names, `public.orders.id` works.
- **`CREATE TABLE` with types, and `INSERT INTO`.** There are only temporary tables that are made from a query.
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
