# Functions: detailed plan

For a part of [step 4](../current_status.md#4-distinct-counts-functions-and-subqueries): the functions that ClickBench and TPC-H use. Distinct counts and subqueries come later.

**Status:** Kuba agreed to it on 2026-12-24. An agent is building it.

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
- **Patterns where that could take very long,** such as `(a+)+$`, also get a bitmap. It remembers which part of the pattern was already tried at which position, and nothing is tried twice. All other patterns don't pay for it.
- **SIMD finds the next `/`** for parts like `[^/]+`.
- **Results are new strings.** They go into a buffer for the batch, whose size is known before, because a result can't be longer than the string and what replaces it.

## Testing

Random dates, timestamps, patterns and texts against DuckDB, and the usual random pipelines. Where it can fail, also that the right rows fail.

## Goals

- The four ClickBench queries run, and are faster than in DuckDB and DataFusion.
- `regexp_replace` is also measured on strings and patterns that aren't from ClickBench.
- **The kernels are compared with RE2 itself** from the start, on one core, without a query around them. (Kuba)

## Choices

Kuba agreed to both on 2026-12-24:

1. **No regular expression is rejected because it could take long.** Claude first suggested that, but other engines don't do it either, see below.
2. **`substring('abc', -2, 2)`** is `bc`, as in DuckDB, which counts from the end. In DataFusion, it's empty.

## How other engines match regular expressions

- **DuckDB and ClickHouse use RE2,** Google's library. ClickHouse replaces simple patterns with a plain search for text.
- **DataFusion uses Rust's `regex` crate.** Like RE2, it never takes exponential time, and has no references to earlier groups, such as `(ab)\1`.
- **PostgreSQL has its own engine,** with an automaton whose states are only made when they're needed. Its manual still warns that some patterns can take "arbitrary amounts of time and memory".
- **RE2 has several ways to match.** An automaton finds out whether and where a pattern matches. It can't tell what a group matched, because it follows all ways at once. For that, RE2 walks through the pattern once if there's only one way, tries one way after the other with a bitmap if the pattern and the text are small, and otherwise follows all ways with their groups.

We tried `(a+)+$` and `^(\w+\s?)*$` on strings with 60 characters where they don't match. DuckDB 2.0.1 and DataFusion 56.0.0 both answered right away.

Sources: [RE2's README](https://github.com/google/re2), [`bitstate.cc`](https://github.com/google/re2/blob/main/re2/bitstate.cc) and [`re2.cc`](https://github.com/google/re2/blob/main/re2/re2.cc) (excerpts), [`OptimizedRegularExpression.h`](https://github.com/ClickHouse/ClickHouse/blob/master/src/Common/OptimizedRegularExpression.h) in ClickHouse, the [README of Rust's crate](https://github.com/rust-lang/regex), and PostgreSQL's [manual](https://www.postgresql.org/docs/current/functions-matching.html) and [notes on its engine](https://github.com/postgres/postgres/blob/master/src/backend/regex/README)

## Loose idea

**An automaton for `regexp_matches`,** which doesn't need groups. (Kuba wants to try it later) It takes the same time for all patterns, but goes through a string character by character, while generated code can skip 16 at once in parts like `[^/]+`. The benchmarks against RE2 should show whether it's worth it.
