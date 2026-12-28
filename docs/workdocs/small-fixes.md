# Small fixes

**Goal:** fix what was found while the documents were cleaned up on 2026-12-28. Each one is small, and gets a test that fails without it.

**Confirmed:**

9. **Names from `WITH` that are used twice double the time for planning on each level.** With `t1 AS (... FROM t0 AS p JOIN t0 AS q ...)`, `t2` the same over `t1` and so on, 18 levels take 2.9 s, and 20 take 12.6. `Source::new` in `front_end/tables.rs` makes the `Body` of a name again for each use, also for all names within. The planner had the same problem, and `results_that_are_read_twice_on_many_levels` tests that.

10. **A join by text that's made from a calculation compares all pairs, if there's another condition before it.** `FROM a JOIN n ON a.k = n.k JOIN o ON 'key ' || (a.x + 1) = o.name` takes 81 ms for 3,000 rows in `a` and 2,590 in `o`, and 1 ms with `a.x` instead of `a.x + 1`. The text can fail, so `AND` repeats the first condition in it (`and_if_needed`), and then it's about two tables, and can't be a key. (`tables.rs`, where the conditions of inner joins are put together) As a key, it may fail for any row that we get to, so `joins/split.rs` could leave out what another condition of the same join says already.

**Seen in the code or in old notes, but not checked:**

- Planning takes too long with many joined subqueries: 0.6 ms for 10, and 5.8 for 60.
- Slower than in DuckDB, from SQLStorm: `tpcds/34955` (164 against 98 ms), `tpch/30216`, `tpch/34176` and `job/34468`.
- Planning takes the cube of the time for subqueries within each other: 0.5 s for 100 levels, and 13 s for 300.
- `x <> 1 AND x <> 2 AND ...` compares each row with all of the numbers, and with more than 10,000 to 15,000, it's a clear error. `x = 1 OR x = 2` is already the same as `x IN (1, 2)`, so this could become `x NOT IN (1, 2)`. But then, row groups that only have one of these values wouldn't be skipped anymore.
- `coalesce` with 4,000 texts that are put together takes 27 s and 2.4 GB, before it's a clear error. With numbers and columns, it's fine.
- An endless recursion isn't noticed if its second part is a `UNION`, has a window function, or has a part that runs on its own, such as a subquery with a `LIMIT`. Then it still runs until the memory limit.
- One random subquery over lists doesn't finish within 60 s in two of eight ways to run it: with "only outer values", and with tables that can only be read once. It comes with seed 4 if `random_subqueries_over_lists` runs 100 queries for each seed, and not 50. It was like that before lists got numbers.
- `LATERAL` with a `LIMIT` needs about 1 GB where DuckDB needs 80 MB.
- Rows that a `LIMIT` removes can still fail a query if they come from a side of a `UNION ALL` that runs on its own, such as one with groups. The sides that are read in place are fine.

**Gaps in the tests:**

- 26 mistakes on purpose never ran in the code for stored tables of joins: nulls and texts in stored columns, places of rows, the Bloom filter while it's built, copies of matches, and skipping by whole tables. A script with 32 such mistakes is in `local/experiments/stored_joins/mutate.py`, but it never ran.
- Broken files were never read on macOS.
- `expressions::` fails with some other seeds, also before these fixes, such as `EXPRESSION_SEED=1001`, `3003`, `4004` and `5005`. In those that we looked at, the test was wrong: `x * 8 IS DISTINCT FROM 10` can't fail with us, because the constant moves to the other side, and we check some moments for overflow where DuckDB has more bits.
- `sets::` alone needs more than the 7 GB that `heavy.sh` allows, because `grouping_sets::many_groups` takes 3 GB and runs next to others.

**State:** all eight confirmed ones are done, and what's left has to be checked first.
