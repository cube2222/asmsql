# Calculated patterns

**Goal:** `LIKE` with a pattern that isn't a constant, such as `path NOT LIKE '%,' || id || ',%'`, which recursions often use to avoid cycles. And `~` and `!~` for regular expressions, as in PostgreSQL.

**The direction,** which Kuba agreed to on 2026-12-28:

- **Most matches run generated code,** which is cached for each pattern, maybe only once a pattern repeats often enough.
- **If only a part of the pattern is calculated,** as in the example, nearly every row has another pattern, but all have the same shape. So there's one kernel for the shape, which gets the text to look for as a value.
- **A general matcher takes the rest:** patterns that rarely repeat, and rows where the calculated part has a `%` or `_` itself.
- **`~` and `!~`** can use what `regexp_matches` does for constant patterns.

**Facts:** generating a kernel takes about 50 µs on average, measured on the busy remote machine. If it saves 20 to 50 ns for each text, which is a guess, a pattern pays off after 1,000 to 2,500 texts.

**Open:** what other engines do, and whether regular expressions can be calculated as well.

**State:** not started. It needs a design first.
