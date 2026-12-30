# Gaps around queries

The second round of step 10. On 2026-12-30, we tried 105 statements that people might write, many of them rare, and 54 didn't work. These are the ones worth adding. Kuba agreed to the list.

## What to build

Each group is merged on its own, in this order:

1. **Exploring data** (done)
   - `SUMMARIZE t` and `SUMMARIZE SELECT ...`, with the columns of DuckDB. It should read the table only once, and take the bounds from the footers where they are exact.
   - `USING SAMPLE 10`, `USING SAMPLE 10%`. `TABLESAMPLE` works already.
   - `max(x, 3)`, `min(x, 3)`, `arg_max(x, y, 3)` and `arg_min(x, y, 3)`: lists of the best ones for each group.
2. **Small syntax** (done)
   - `LIKE ANY ('a%', 'b%')`, `LIKE ALL`, the same with `ILIKE` and with a list. It should become one search for all patterns if they're constants.
   - `string_agg(x, ',') WITHIN GROUP (ORDER BY y)`, and `listagg`.
   - `FETCH FIRST 3 ROWS WITH TIES`.
   - `GLOB`, `try(...)`, `POSITIONAL JOIN`.
   - `HUGEINT` as another name for `DECIMAL(38, 0)`, if nothing speaks against it. Then `UHUGEINT` stays an error.
3. **Rare aggregates:** `histogram`, `skewness`, `kurtosis`, `entropy`, `approx_top_k`.
4. **`median`, other quantiles and `count(DISTINCT x)` over sliding frames.** This needs an algorithm of its own to be fast, so first look at what others do, such as [merge sort trees](https://dl.acm.org/doi/10.1145/3514221.3526184), and write a design in here.
5. **`CREATE TEMP TABLE x AS SELECT ...`,** which is stored in memory until the call of `sqlasm` ends, and counts towards the memory limit. It's for results that several statements use, such as three files that are written from one expensive query. Views run their query again each time.

Not in here: macros and `SHOW TABLES`, because nothing stays between two calls of `sqlasm`.

## Smaller ones, found on 2026-12-30

They came up while over 400 statements were tried for the [page about features](../features.md). They can go into any of the commits above.

- **A named pipe is read as an empty file, without an error.** With `mkfifo p.csv` and 5 rows in it, `count(*)` is 0. The same goes for a link to `/dev/stdin`. The agent for files does this one.
- **A Parquet column with UUIDs can't be read,** so `SELECT *` and `DESCRIBE` fail for the whole file. It could be text, as `uuid()` returns. Also for the agent for files.
- `asmsql --help` and `--version` print nothing.
- A file that doesn't exist gives "there is no table `missing.csv`".
- `a && b` and `a @> b` for lists, which `sql-semantics.md` lists, but which don't work. `list_has_any` and `list_has_all` do.
- Functions: `format`, `printf`, `isnan`, `make_interval`, `list_where`, `array_union`, `array_except`, `strip_accents`, `jaro_winkler_similarity`, `sha1`. Only those that at least two of the others have, or that are easy.
- `hex(255)` is `ff`, and `FF` in DuckDB. Check what the others do.
- Parquet with LZ4 or Brotli is rare, and has no plan.

## Rules

- Where the others disagree, PostgreSQL, DuckDB and DataFusion are checked, and the choice goes to [choices to review](choices-to-review.md). If all three agree, we do the same.
- Everything that works goes to `scripts/semantics/differences.py` and the tests with typical queries, too.
- Whatever SQLStorm has shown in step 7 can be added to this list.
