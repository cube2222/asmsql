# Loose ideas

Things that we might try, without any commitment. One line each.

## Ideas that Kuba had, or likes

- Use what worked in the [FNV project](research/20261228-generating-code.md#lessons-from-the-fnv-project) for more kernels than Snappy: breaking dependency chains, interleaving stages, automatic tuning.
- Race compiled variants on real morsels.
- Let agents search for the best kernels offline.
- A pass that improves the finished instructions.
- Specialize code for a file's statistics, beyond what `GROUP BY` does with them.
- One table for `GROUP BY` that all threads share, with ["tickets"](research/20261228-planning.md#operators-in-general).
- Print a line whenever a query adapts while it runs, and a summary at the end. `asmsql --record` does most of it.
- Build all tables of a join at the same time, and read the one last that's still running then.
- Take a sample to decide which of several subqueries runs first.
- [Long columns as a second format for lists](research/20261228-grouping-and-sorting.md#long-columns-as-a-second-format).
- An option that turns off the [checks for broken lines in JSON](research/20261228-reading-files.md#broken-lines-in-json).
- An automaton for [regular expressions](research/20261228-generating-code.md#regular-expressions) without groups.
- Find every `NaN` in Parquet files, and still skip row groups.
- If a value in JSON or CSV doesn't fit, make the column wider and start the query over.
- Read a table only once for [several similar subqueries](workdocs/similar-subqueries.md). Two queries of TPC-DS get 3 to 5 times as fast, and all of it 2.4%.
- The type `UNION(num INTEGER, str VARCHAR)` from DuckDB, where each value is one of several types and knows which one.
- jemalloc with large pages on Linux, [if we ever need to give memory back](research/20261228-graviton.md#what-each-setting-does).

## Ideas from Claude

Kuba hasn't decided on any of these.

**Joins and subqueries:**

- Filter in the other direction: if the last table needs only a few rows of a large one, collect its keys first.
- Turn around: if a table gets much larger than expected while it's stored, make it the last one.
- If the group is the key of the join, keep the sums right in its table.
- Keep small values inside the hash table, which took 6.9 instead of 8.1 ns per lookup.
- Use the outer rows for the subquery as well, if both read the same table.
- `EXISTS` with a single `<` or `<>` only needs the smallest and largest value for each key.
- Filters that go on through several tables, as in TPC-DS's Q72.

**Planning:**

- Start with groups before a join if statistics already show that it's worth it.
- One budget for all decisions of a query, and choosing the next part for what we'd learn from it.
- `HAVING max(x) > 50` without another aggregate: leave out rows with a smaller `x` before grouping.
- Several join orders for parts of a table, for values that come very often.
- Split the `compiler` crate for [faster builds](research/20261228-generating-code.md#faster-builds).

**Grouping, sorting and windows:**

- Group by dictionary codes, or by numbers in a small range without hashing.
- Larger tables only for groups with several values, which gained the most in [the experiment](research/20261228-grouping-and-sorting.md#larger-tables-if-all-groups-fit).
- `GROUP BY k LIMIT n`: once all threads agree on n groups, drop the rows of all others.
- Several windows: share one sort, choose the order of the sorts, or only sort the key and the place of each row.
- `median` by grouping first, if there are few different pairs of key and value.
- `string_agg(DISTINCT x, ', ')` in any order, which is probably faster.
- For `array_agg(x ORDER BY y)`, sort numbers right next to their keys.

**Reading files:**

- Skip row groups for `5 = ANY(a)` with the statistics of the values, and sorted delta-packed blocks by their smallest difference.
- A long run of the same dictionary code passes or fails a filter as a whole.
- Without statistics, as in JSON and CSV, calculate with 32 bits first, and fall back if that fails.
- Decompress pages in pieces, to save memory.
- Snappy for columns with many long copies from close by, and faster tables for zstd.
- Vortex: search compressed texts for patterns with several parts as well, such as `'%special%requests%'` and `'fur%'`. Today, that's only for [`'%x%'`](research/20261230-vortex.md#patterns).
- Vortex: search texts with FSST for patterns, as those with OnPair.

**The interactive mode:**

- Keep decompressed pages in memory between statements, as [iceblood's server](research/20270102-iceblood.md#hot-a-cache-of-decompressed-pages) does. For iceblood, that halves the time of all ClickBench queries.
- A pager for long results, such as `less`. So far, only the first and last 20 rows are shown.
- Colors for SQL while somebody types, and a progress bar for slow queries.
- Macros, as in `CREATE MACRO area(r) AS pi() * r * r`, which last until the end of the session.
- The tab key could also know the tables of attached databases, which needs a request to the server, and the columns of subqueries and of names from `WITH`.
- Cmd with an arrow goes to the next word and not to the end of the line in terminals that send `ESC [1;9C` for it, because rustyline takes that for option. It needs a change there.

**Recursion:**

- Trees with large rounds, `UNION` and series on several threads, and keeping tables between rounds.
