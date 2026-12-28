# Calculated patterns

**Goal:** `LIKE` and regular expressions with a pattern that isn't a constant. Kuba agreed to the direction on 2026-12-28: most matches run generated code, patterns that repeat may get their own cached kernels, and a general matcher takes the rest.

**State:** steps 1 and 2 are done. What's left is calculated regular expressions (step 3), and a decision about patterns that repeat (step 4).

## What works

- **Every `LIKE` and `ILIKE`,** also with `NOT`, `ESCAPE` with a constant, and a pattern from a column. `contains`, `starts_with`, `ends_with`, `prefix` and `suffix` with any texts.
- **`~`, `~*`, `!~` and `!~*`** with constant patterns.

**How it works:** `crates/compiler/src/text/calculated_like.rs` says it at the top, and `plan/like.rs` takes patterns apart. In short:

- **One kernel for the shape.** Each piece between two `%` is put together as a text first, and then compared or searched.
- **`ILIKE`** compares both sides in lowercase, so the rest is the same as for `LIKE`.
- **Values with a `%`** are split by the same kernel, while it runs. Only a `_` or a backslash in a value, or a `_` in a constant, needs plain Rust.
- **When values become known,** such as from a subquery, the pattern is taken apart again, and can become a constant.

**What was easy to get wrong:** a value can end with a backslash, and then the constant after it means something else, as in `x || '\a'` or `x || '%%'`. The random tests found both.

## How fast it is

Graviton5 while nothing else ran, 2026-12-28. The time per comparison is on one core, without reading the columns. The queries only count what matches.

| Texts of 15 bytes, unless it says more | Per comparison, ours and DuckDB | Whole query on one core, in ms | On 8 cores |
|---|---|---|---|
| `'%,' \|\| id \|\| ',%'` | 14.3 and 35.6 ns | 126 and 330 | 21 and 60 |
| `a \|\| '%'` | 1.2 and 4.4 | 93 and 285 | 16 and 55 |
| `a \|\| '%,%' \|\| w \|\| '%' \|\| id` | 9.1 and 40.0 | 137 and 471 | 23 and 85 |
| `'%' \|\| w \|\| '%'`, every tenth value has a `%` | 6.4 and 10.0 | 92 and 215 | 16 and 43 |
| The same with `_` | 6.6 and 10.2 | 93 and 218 | 16 and 43 |
| `'%_' \|\| w \|\| '%'`, so all are done by plain Rust | 21.8 and 21.2 | 169 and 271 | 27 and 52 |
| The whole pattern is in a column, as `%abc%` | **12.6 and 10.0** | 122 and 213 | 20 and 43 |
| `ILIKE '%' \|\| w \|\| '%'` | 11.1 and 58.0 | 115 and 454 | 24 and 71 |
| Join of 1M texts with 25 names | 5.2 and 9.2 | 143 and 263 | 23 and 40 |
| Join of 1.5M texts of 48 bytes with 25 names | 7.4 and 36.5 | 309 and 1,465 | 60 and 249 |
| Join of 100,000 texts with 1,000 names | 7.0 and 14.4 | 701 and 1,449 | 108 and 209 |
| The same, every tenth name has a `%` | 8.0 and 14.5 | 800 and 1,459 | 119 and 214 |
| The same, only the start | 4.4 and 5.8 | 442 and 586 | 69 and 88 |

- **Constant patterns** take the same time as before.
- **Putting `',' || id || ','` together** takes about 8 of the 14.3 ns. Comparing its parts directly could save some of that, but it's 2.5 times as fast as DuckDB already, so we don't.
- **After a cheap filter,** a `LIKE` only runs for the rows that are left, as for other functions of text.

**SQLStorm:** of the 17 open queries with a calculated `LIKE`, 15 finish within 10 s. DuckDB returns the same for 12, and is too slow for one. Two differ because rows are equal in what they're sorted by: without its `LIMIT`, `tpch/27899` returns the same, and so does `job/21694` without its rank. The other two are `tpch/31689`, which isn't supported because of its recursion, and `tpch/1713`, see below.

## Step 3: calculated regular expressions

As designed: a table of patterns, each compiled once. Until one repeats, `Regex::apply` runs its program, which is plain Rust. A broken pattern is an error, but only for rows that we get to.

- **What it can build on:** a kernel for rows can stop at one that it can't do, and `run_rows` in `text/row.rs` then calls plain Rust. The result is the same as for `LIKE`, one number for each row.
- **DuckDB takes about 2,000 ns** for each calculated regular expression of a text of 15 bytes, because it compiles it again.

## Step 4: patterns that repeat

**Recommendation: don't build a kernel for each pattern.** At best, they'd be about twice as fast. That's how long the same patterns take as constants in one query, in ms on one core without reading the texts:

| | The join now | All patterns as constants |
|---|---|---|
| 25 names, 1.5M texts of 48 bytes | 276 | 141 |
| 25 names, 1M texts of 15 bytes | 130 | 56 |
| 100 names, 1M texts of 15 bytes | 690 | 356 |

Generating the kernels comes on top, about 50 µs for each. With 1,000 names and 100,000 texts, that's 50 of 700 ms.

**Searching for all patterns at once** would gain far more, such as with Aho-Corasick: one pass over each text, instead of one for each name. With 1,000 names, a text takes 7 µs now. If one pass took 50 to 100 ns, which is a guess, that would be about 100 times as fast. It needs a join of its own, which finds the names for each text. All 17 queries of SQLStorm have the shape for it. But they take at most 0.8 s, apart from `tpch/1713`, so it isn't urgent.

## Found on the way

**A `LEFT JOIN` with a condition on calculated text can take forever** if a larger table is joined after it. It's the same with `strpos`, also before this work:

```sql
SELECT count(*) FROM nation LEFT JOIN customer ON strpos(c_name, n_name) > 0 LEFT JOIN orders ON o_orderkey < 1200000
```

DuckDB takes 63 ms, and we take more than 10 s. Such conditions are only checked in the last stage of a query (`is_checked` in `build/across.rs`), so every order goes through all pairs of the other two tables. For inner joins, `optimizer/pairs.rs` runs them first as a query of their own. Left joins would need the same. That's why `tpch/1713` doesn't finish.
