# Calculated patterns

**Goal:** `LIKE` and `ILIKE` with a pattern that isn't a constant, such as `path NOT LIKE '%,' || id || ',%'`, which recursions often use to avoid cycles. And `~`, `~*`, `!~` and `!~*` for regular expressions, as in PostgreSQL.

**The direction,** which Kuba agreed to on 2026-12-28: most matches run generated code. If only a part of the pattern is calculated, there's one kernel for the shape. Patterns that repeat get their own cached kernels, and a general matcher takes the rest.

## What people write

- **Of the 4,717 SQLStorm queries that we may read, 17 have a calculated `LIKE`.** All of them look for a value of *another table* anywhere in a text, such as `s_name LIKE '%' || n_name || '%'`. So the same pattern comes once for each row of the first table.
- **None uses `~`.** It's there because PostgreSQL's users know it.

## What others do

| | A calculated `LIKE` | A calculated regular expression |
|---|---|---|
| [DuckDB](https://github.com/duckdb/duckdb/blob/main/src/function/scalar/string/like.cpp) | A general matcher for each row | [Compiled again for each row](https://github.com/duckdb/duckdb/blob/main/src/function/scalar/string/regexp.cpp) |
| [PostgreSQL](https://github.com/postgres/postgres/blob/master/src/backend/utils/adt/like_match.c) | A general matcher for each row | [The last 32](https://github.com/postgres/postgres/blob/master/src/backend/utils/adt/regexp.c) are kept |
| DataFusion, with [arrow-rs](https://github.com/apache/arrow-rs/blob/main/arrow-string/src/like.rs) | Looks at the shape again when the pattern changes, and keeps one | [All of a batch](https://github.com/apache/arrow-rs/blob/main/arrow-string/src/regexp.rs) are kept |
| [ClickHouse](https://github.com/ClickHouse/ClickHouse/blob/master/src/Functions/MatchImpl.h) | `%text%` is a search, others are regular expressions | [1,000 are kept](https://github.com/ClickHouse/ClickHouse/blob/master/src/Functions/Regexps.h) while a function runs |

**In DuckDB, on one core,** in ns per text of about 15 bytes, without reading the columns (Graviton5, 2026-12-28, while other builds ran):

| Constant `LIKE` | Calculated `LIKE` | Calculated, only the start | Constant `~` | Calculated `~` |
|---|---|---|---|---|
| 43 | 34 | 26 | 43 | about 2,000 |

## Where we go further

- **The shape is known while planning,** also if parts are calculated. Nobody else uses that. `'%,' || id || ',%'` is just a search for `',' || id || ','`, which `strpos` can already do.
- **Often, it's certain that a value has no `%`, `_` or backslash:** numbers, dates and booleans never do. Then nothing has to be checked.
- **With another table, the pattern stays the same for many rows.** So a kernel for that one pattern pays off, as if it were a constant. Generating one takes about 50 µs, which is worth it from a few thousand texts on.

## Design

1. **`~` and its relatives with a constant** become `regexp_matches`, with the option `i` for `~*`.
2. **The shape of a `LIKE`:** the pattern is taken apart at each `%` in its constants. Each piece is put together as a text of its own, and has to come after the one before it. The first and the last one may be bound to the start and the end.
   - A single piece in the middle is `strpos(...) > 0`, and one at the start or end is a comparison. Everything else gets a new `RowFunction` with the shape.
   - `contains`, `starts_with` and `ends_with` with calculated texts come for free.
3. **Values that could have a wildcard** are checked in the kernel. If one has `%`, `_` or a backslash, the row goes to the general matcher. So does any shape with `_` in a constant, or with a backslash right before a value.
4. **The general matcher** is `Pattern::matches`, which is plain Rust and exists already. It only becomes generated code if measurements show that it matters. `ILIKE` starts here as well, because two characters can match although their lengths differ.
5. **Patterns that repeat:** each thread counts the rows for its latest patterns. Once a pattern had enough text to pay for a kernel, it gets one, which all threads share. The rows of a batch are split by pattern for that. The limit is an option, so that tests with small tables get there.
6. **Calculated regular expressions** use the same table of patterns. Until one repeats, `Regex::apply` runs its program, which is plain Rust, too. A broken pattern is an error, but only for rows that we get to.

**Null** in the text or the pattern gives null. A backslash at the end of the pattern stands for itself, as with constants and in DuckDB.

## Steps

Each one is useful by itself, and gets measured against DuckDB before the next one starts.

1. `~` with constants, and shapes without wildcards in their values. That's all of the example with `path`.
2. The check for wildcards, and the general matcher. From here on, every `LIKE` works.
3. Calculated regular expressions, and the table of patterns.
4. Kernels for patterns that repeat. Measured with joins like those of SQLStorm, with 25 to 10,000 patterns, and only kept if it's clearly faster than step 2.

**Tests:** random patterns and texts, with many `%`, `_`, backslashes, empty pieces and characters of several bytes. The same pattern once as a constant and once calculated has to give the same result, and `LIKE` is also compared with DuckDB.

## Results of steps 1 and 2 (2026-12-28)

**Choices**

- **All shapes are one kernel,** also a single piece in the middle, instead of `strpos(...) > 0`: that would count the characters before it for nothing.
- **`ILIKE` compares both sides in lowercase.** Every character has exactly one lowercase, so it's the same as comparing without the case, and all of the rest works as for `LIKE`.
- **A value with a `%` in it** is taken apart in the kernel as well, while it runs. In plain Rust, it took 125 ns per text, and DuckDB 10.
- **Only `_` and backslashes** in values, and patterns with a `_` in a constant, go to plain Rust.

**Per text and pattern, on one core,** without reading the columns. In brackets: all of the query in ms, on one core and on all 8. Best of several runs, on the Graviton5 while nothing else ran.

| Texts of 15 bytes, unless it says more | Ours | DuckDB |
|---|---|---|
## Open

- Does it pay off to put each piece together first? Comparing its parts directly saves a copy, but needs a kernel of its own.
- With a join, should all patterns be searched at the same time, such as with Aho-Corasick? That's one pass over each text instead of one for each pattern. It only makes sense after step 4 shows how long these joins take.

**State:** designed, not started. (2026-12-28)
