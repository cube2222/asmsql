# Choices to review

**Goal:** Kuba is mostly hands-off while steps 2 to 13 of the [action plan](../current_status.md) are built. This lists what Claude chose in the meantime, where Kuba would normally have been asked. Each entry says what was chosen, why, and what else was possible.

What Kuba agrees to moves to [clarifications.md](../clarifications.md), and this file is deleted at the end.

## Chosen

- **An error in a condition of a `CASE` can disappear if its results are the same.** For example, in `CASE WHEN x + 1 > 5 THEN 'a' ELSE 'a' END`, nobody needs `x + 1`. That follows from the decision that errors may disappear because of an optimization. The other way would be to always calculate the condition.
- **`concat(s || (n + 1), '!')` fails if `n + 1` is too large, also where `s` is null.** Before, it didn't fail there. DuckDB fails, too.

## Waiting for Kuba

Nothing yet.
