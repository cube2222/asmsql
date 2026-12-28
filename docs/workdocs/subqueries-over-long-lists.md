# Subqueries over long lists

**Goal:** a subquery that goes over a list from the row around it should take memory and time for the length of the list, and not for its square.

```sql
SELECT (SELECT count(DISTINCT v) FROM unnest(g.l) AS u(v)) FROM (SELECT array_agg(o_orderkey) AS l FROM orders WHERE o_orderkey <= 40000) AS g
```

| Values in the list | Ours | DuckDB |
|---|---|---|
| 5,000 | 228 MB | 88 MB |
| 10,000 | 821 MB | 89 MB |
| 40,000 | not tried | 90 MB |

Measured on 2026-12-28 on the remote machine. The results are right, and short lists aren't affected. `max(v)` takes little memory, but also 3.2 s for 80,000 values.

**The cause, from reading the code and not from a profile:** the subquery is joined with its row by the list itself. So the whole list is hashed and compared once for each of its values, and with `DISTINCT` or `ORDER BY`, it's also copied for each.

**The idea:** number the outer rows, and use that number as the key if a subquery refers to a list. Other long texts as keys would gain as well. It's in the front end's part for subqueries.

**State:** Kuba agreed to fix it. Nothing is built.
