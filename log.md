# Log

What happened while Kuba was away on 2026-12-25, from 02:15 to about 10:15 (UTC). Newest first. The [action plan](current_status.md#right-now-the-action-plan) says what comes next.

## 02:25: everything on the list has a plan

- **[JSON type](research/20261225-json-type-plan.md):** `n->'x'`, `n.x`, `n->>'x'`, casts and comparisons, always as `JSON`. It should also work where DuckDB fails, for example `m = 5` if some rows have text in `m`.
- **[`UNION`](research/20261225-union-plan.md), `INTERSECT` and `EXCEPT`,** together with `SELECT 42`. `UNION ALL` won't store any rows. The others are groupings.
- **Found on the way:** DataFusion gets `INTERSECT ALL` and `EXCEPT ALL` wrong. ([Bugs](research/other_engine_bugs.md#datafusion))

You haven't seen the details of either, nor those for the functions and zstd below. If something looks wrong, it's easiest to change before it's built.

## 02:24: the order of joins is merged

- **The Join Order Benchmark takes 16.9 seconds** for all 113 queries, against 22.8 in DuckDB. We're faster on 97 of them.
- **Not perfect yet:** for 13 of 146 test queries, our order takes more than 1.5 times as long as the best one. Some of that should change with the faster lookups, so it's measured again after that merge.
- **All 327 tests pass,** and `main` is pushed.

[How it works, and all numbers](research/20261224-joins-plan.md#the-order-as-built)

## 02:18: two new agents

- **Functions:** `||`, `upper`, `lower`, `round`, `abs`, `median`, `stddev`, and casts to and from text. ([Plan](research/20261225-more-functions-plan.md))
- **zstd:** first with the C library, then a try at our own. ([Plan](research/20261225-zstd-plan.md))

Neither touches the joins, so they don't have to wait. The agent for the join tables and lookups is still running as well.
