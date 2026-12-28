# Loose ideas

Things that we might try, without any commitment. One line each. Some more are still in the research notes.

**Ideas that Kuba had, or likes:**

- Use what worked in the [FNV project](research/20261223-fast-fnv-lessons.md) for more kernels than Snappy: breaking dependency chains, interleaving stages, automatic tuning.
- Race compiled variants on real morsels.
- Let agents search for the best kernels offline.
- Specialize code for a file's statistics, beyond what `GROUP BY` does with them.
- One table for `GROUP BY` that all threads share, with "tickets".
- Print a line whenever a query adapts while it runs, and a summary at the end. `sqlasm --record` does most of it.
- [Merge all filters into a single kernel](research/20261223-operators-architecture.md#strings), and compile it again for a new order.
- [Build all tables of a join at the same time](research/20261224-joins-plan.md#loose-ideas), and read the one last that's still running then.
- Take a sample to decide which of several subqueries runs first.
- Plan a query over many remote files with only a few of them.
- [Long columns as a second format for lists](research/20261225-lists-plan.md#how-a-list-is-stored).
- An option that turns off the [checks for broken lines in JSON](research/20261224-json-and-csv-plan.md#broken-lines).
- An automaton for [regular expressions](research/20261224-functions-plan.md#loose-idea) without groups.
- Find every `NaN` in Parquet files, [and still skip row groups](research/20261223-sql-semantics.md#floats-and-text).
- If a value in JSON or CSV doesn't fit, make the column wider and start the query over.
- jemalloc with large pages on Linux, [if we ever need to give memory back](research/20261223-graviton-results.md#what-each-setting-does).

**Ideas from Claude, which Kuba hasn't decided on:**

- An as-of join, for "the latest one before".
- With `LIMIT`, calculate text that can fail only for the rows that are returned. That was 39% faster in a test. It would also remove an exception: `SELECT 'a' || (x + 1) ... ORDER BY y LIMIT 10` fails today if `x + 1` overflows in any row.
- Start with groups before a join if statistics already show that it's worth it.
- Compare the sides of `INTERSECT` and `EXCEPT` without storing them.
- Skip row groups for `5 = ANY(a)` with the statistics of the values.
- For `array_agg(x ORDER BY y)`, sort numbers right next to their keys.
- `string_agg(DISTINCT x, ', ')` in any order, which is probably faster.
- Faster recursions: trees with large rounds, `UNION` and series on several threads, and keeping tables between rounds.
- Split the `compiler` crate for [faster builds](research/20261225-codebase-review.md#splitting-the-compiler-crate).
