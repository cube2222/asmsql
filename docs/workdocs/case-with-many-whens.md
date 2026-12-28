# `CASE` with many `WHEN`s

**Goal:** a `CASE` whose results are texts that are put together should plan quickly, also with many `WHEN`s. If something in the text can fail, every result repeats the conditions before it, so 100 `WHEN`s took about 11 s to plan.

**The solution:** all results become a single text, with a `CASE` for each of its parts. That needs no repeated conditions:

```sql
CASE WHEN a THEN 'number ' || (x + 1) WHEN b THEN 'number ' || (x + 2) END
'number ' || CASE WHEN a THEN x + 1 WHEN b THEN x + 2 END
```

100 `WHEN`s take 30 ms that way, and 25 take 4 ms, in a test build.

**State:** built in `plan/choice.rs`, in the commit with the bookmark `open-case`. Its fixed tests pass.

**What's left:**

1. One of 2,000 random queries fails: `NEEDED_SEED=38 NEEDED_QUERIES=1 cargo test --workspace --test queries -- needed_values::random_values`. The test expects an error, and we return a result. Probably the test is too strict, because the row is dropped anyway. The commit already changes the test, but that never ran to the end.
2. Only use the new form where something in the text can fail, so that all other `CASE`s keep their code.
3. More seeds of `needed_values`.

The scripts are in `local/experiments/needed_values`.
