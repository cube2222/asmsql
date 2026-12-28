# `LEFT JOIN` with a condition about one side

**Goal:** a condition in `ON` that's only about one of the tables shouldn't lead to comparing all pairs of rows.

**The solution:** such a condition becomes a part of the join's key, for outer, semi and anti joins. Two queries of SQLStorm took over 60 s: `tpch/32149` takes 0.14 s now, and `tpcds/24335` 0.67, with the same rows as DuckDB.

**State:** the code is written, in the commit with the bookmark `open-left-join`. It only touches `split.rs`. All 34 tests of `joins` passed, but on an older base.

**What's left:**

1. Move only this commit to the newest `main`. The one below it, `b2c203cf`, was another way for text in a `CASE`, which we dropped.
2. Run its 13 queries in `by_hand/joins_about_one_side.sql`, which have never run.
3. Check whether the random joins get to these cases, because a mistake would silently give wrong rows: keys that can be null, such as `a.k IS NOT DISTINCT FROM b.k AND a.flag`, several keys, `NOT IN`, conditions about the right side, and conditions that can fail. `local/experiments/one_side/count.py` counts that.

**Stays slow:** a condition about both tables that can overflow, such as `a.k + b.k < 4` with 64-bit columns, in a join without an equality.
