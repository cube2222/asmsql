# Functions: detailed plan

For a part of [step 4](../current_status.md#4-distinct-counts-functions-and-subqueries): the functions that ClickBench and TPC-H use. Distinct counts and subqueries come later.

**Status:** Kuba agreed to it on 2026-12-24, and all of it was built on the same day. The [results](#results) are from the agent that built it, and there are [careful ones](20261224-strings-to-csv-results.md#functions) as well.

A type for [nanoseconds](20261223-sql-semantics.md#nanoseconds) and [Unicode in regular expressions](20261223-sql-semantics.md#letters-in-regular-expressions) were added after that.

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

## Results

Measured by the agent that built it, on a Graviton5 with 4 cores, while other agents were working. The [careful ones](20261224-strings-to-csv-results.md#functions) are nearly the same.

**All four ClickBench queries run.** So do the parts of TPC-H's Q7, 8, 9, 12, 14 and 22 that are about a single table. Best of 9 runs in ms:

| Query | DuckDB | DataFusion | Ours |
|---|---|---|---|
| ClickBench 19, minutes of a timestamp as a key | 218 | 245 | 75 |
| ClickBench 29, `regexp_replace` | 1,682 | 720 | 143 |
| ClickBench 40, `CASE` with text | 100 | 105 | 38 |
| ClickBench 43, `date_trunc` | 11 | 9 | 3.8 |
| The year of a date | 26 | 42 | 16.7 |
| `CASE` with numbers | 27 | 54 | 9.0 |
| `substring` as a key | 28 | 24 | 8.5 |
| Rows that match `error\|timeout\|retry` | 190 | 96 | 41 |
| All `[0-9]+` replaced by `N` | 523 | 281 | 66 |

All 20 queries of this kind were 1.6 to 5.1x faster than the better of the two. Queries without functions didn't get slower.

Source: `cargo bench -p cli -- functions,`

### Regular expressions

- **A pattern becomes blocks of code** with a stack for what else could be tried. If the next byte already decides, nothing goes on the stack. SIMD finds the places where a match could start.
- **The bitmap** is there for patterns like `(a+)+$`, `a.*b` or `(.*) (\w+)$`. ClickBench's pattern doesn't need one, and a test checks that.
- **Not supported:** references to groups within the pattern (`\1`), looking ahead or behind, names for groups with `(?<name>`, more than 1,000 repeats, very large patterns, and patterns over the keys or aggregates of groups.

**Compared with RE2 itself,** on one core, in ns per string:

| Strings | Pattern | RE2 | Ours |
|---|---|---|---|
| ClickBench's `Referer`, 86 bytes | ClickBench's, replace | 585 | 15 |
| | `google\|yandex` | 179 | 9.6 |
| TPC-H's comments, 27 bytes | `furiously` | 49 | 8.6 |
| | `zebra[0-9]+`, which is rare | 42 | 5.0 |
| Lines of a log, 50 bytes | `[0-9]{4}-[0-9]{2}` | 49 | 3.6 |
| | `(\w+)@\w+\.com`, extract | 167 | 42 |
| Book reviews, 2 KB | `\s+`, replace all | 37,512 | 6,506 |
| | `character.*plot.*ending` | 1,919 | 1,356 |
| **Where RE2 is faster** | | | |
| Book reviews, 2 KB | `^(\w+\W+)+zebra` | 3,654 | 7,893 |
| | `[a-q][^u-z]{13}x` | 4,040 | 24,105 |
| | `^(.*?,){11}P` | 3,869 | 65,871 |
| | `(\w+) (\w+) (\w+)\W*$`, extract | 143 | 8,504 |
| TPC-H's comments, 27 bytes | `(a\|e\|i\|o\|u)+[a-z]*x` | 84 | 122 |

- **We're faster on all 28 patterns of the first list,** by 1.4 to 39x. After that, the agent looked for patterns that are hard for us, and found the ones at the end.
- **What an [automaton](#loose-idea) could help with** are those that only ask whether there's a match, which is all of the slow ones but the one with `extract`. RE2 is so fast there because it can start at the end of the string.

Source: `scripts/regex/build_re2.sh`, and then `scripts/regex/compare.py`

**Long strings** take as long per byte as short ones, also with a bitmap and the option `g`. At first, the whole bitmap was cleared after every match, so replacing all matches of `(a+b)+` took quadratic time, and 1.0 s for 300 KB. Now only one bit has to be cleared for each part of the pattern, because whatever has failed after the end of a match would fail again. In ns per byte, for `ab ab …`:

| | At first, 300 KB | Now, 3 MB | RE2 |
|---|---|---|---|
| `(a+b)+` | 1,621 | 5.8 | 30 |
| `(a\|b)+c?` | 457 | 4.0 | 31 |
| `a.*x\|b` | over 10,000 | 5.2 | 27,545 for 90 KB, and more for longer ones |

#### Unicode

- **There are two versions of the code** for a pattern with `\w`, `\p` and the like. The first one only knows ASCII. If another character could make a difference, it stops, and the second one does that string. It looks characters up in a table with a bit for each.
- **All scripts take the same way.** The first idea was faster for Cyrillic, Chinese and Korean, but not for `é`, Greek, Arabic or Hindi. Kuba asked whether it was made for ClickBench, whose titles are mostly Russian, and it was dropped.
- **The lists of characters** are from Unicode 16, through the `regex-syntax` crate, which only has data and no dependencies.
- **ASCII text got 4% slower on average** in patterns with such classes, mostly by less than 0.5 ns per string.

Strings of about 65 characters in different languages, in ns per string. For RE2, `\w` is written with `\p` classes:

| | `\w+`, all of them, RE2 | Ours | `\d{4}`, RE2 | Ours |
|---|---|---|---|---|
| English | 1,074 | 163 | 157 | 4.8 |
| French | 1,263 | 346 | 168 | 5.1 |
| Greek | 1,374 | 451 | 249 | 6.3 |
| Russian | 1,442 | 473 | 245 | 6.0 |
| Arabic | 1,484 | 492 | 242 | 83 |
| Hindi | 1,682 | 656 | 329 | 162 |
| Chinese | 1,966 | 757 | 303 | 6.8 |

Source: `scripts/regex/compare.py`, with `--growth` for long strings and `--languages` for these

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

**An automaton for `regexp_matches`,** which doesn't need groups. (Kuba wants to try it later) It takes the same time for all patterns, but goes through a string character by character, while generated code can skip 16 at once in parts like `[^/]+`. The [comparison with RE2](#regular-expressions) shows where it could help: with long strings, and patterns that can match in many ways.
