# Functions: detailed plan

For a part of [step 4](../current_status.md#4-distinct-counts-functions-and-subqueries): the functions that ClickBench and TPC-H use. Distinct counts and subqueries come later.

**Status:** Kuba agreed to it on 2026-12-24, apart from which regular expressions to reject, which is still open. An agent is building it.

## What the benchmarks need

| | ClickBench | TPC-H |
|---|---|---|
| Timestamps, `extract`, `date_trunc` | Queries 19 and 43 | `extract(year FROM ...)` in Q7, Q8 and Q9, only for dates |
| `CASE` | Query 40, with text | Q8, Q12 and Q14 |
| Regular expressions | Query 29 | - |
| `substring` | - | Q22 |

Queries 19, 29 and 40 also sort rows that have strings, which the last track of [strings and floats](20261224-strings-and-floats-plan.md#4-sorting-by-strings) adds. The 8 with `COUNT(DISTINCT)` are the only others that are missing.

Sources: [ClickBench's queries](https://github.com/ClickHouse/ClickBench/blob/main/duckdb-parquet/queries.sql), and `tpch_queries()` in DuckDB

## The parts

**Timestamps.** A 64-bit number of microseconds since 1970, without a time zone. They can be read from Parquet, compared, sorted and grouped, like dates. `epoch_ms(x)` makes one from a number, which ClickBench needs.

**`extract` and `date_trunc`.** For parts of a day, that's a division by a constant, which already avoids the slow instruction. Months and years need more steps, but no branches, so SIMD works for them as well.

**`CASE`, `coalesce` and `nullif`.** All branches are calculated, and the right one is picked. A branch that can fail only does so in the rows that take it. For text, both of its numbers are picked, so nothing is copied.

**`substring`.** The result points into the original string, so nothing is copied either. It counts characters, but if a string only has ASCII, that's the same as bytes.

**Regular expressions,** for `regexp_replace` and `regexp_matches`:

- **Only patterns that are constants,** which are compiled into the kernel for a column. If the page has a dictionary, it runs once per entry.
- **The generated code tries one way after the other,** in the order that the pattern gives, and goes back if one fails. This finds the same groups as DuckDB.
- **Patterns where that could take very long,** such as `(a+)+$`, are rejected with an error at first.
- **SIMD finds the next `/`** for parts like `[^/]+`.
- **Results are new strings.** They go into a buffer for the batch, whose size is known before, because a result can't be longer than the string and what replaces it.

## Testing

Random dates, timestamps, patterns and texts against DuckDB, and the usual random pipelines. Where it can fail, also that the right rows fail.

## Goals

- The four ClickBench queries run, and are faster than in DuckDB and DataFusion.
- `regexp_replace` is also measured on strings and patterns that aren't from ClickBench.

## Choices

1. **Rejecting some regular expressions at first.** The alternative always takes a time that's proportional to the string, but it's slower for simple patterns and more work. Claude suggests adding it once somebody needs it. **Still open.**
2. **`substring('abc', -2, 2)`** is `bc` in DuckDB, which counts from the end, and empty in DataFusion. We do the same as DuckDB. (Kuba agreed)
