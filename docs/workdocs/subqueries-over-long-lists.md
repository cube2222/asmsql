# Subqueries over long lists

**Goal:** a subquery that goes over a list from the row around it should take memory and time for the length of the list, and not for its square.

```sql
SELECT (SELECT count(DISTINCT v) FROM unnest(g.l) AS u(v)) FROM (SELECT array_agg(o_orderkey) AS l FROM orders WHERE o_orderkey <= 40000) AS g
```

That's a list with 10,000 values. **Before the change,** with DuckDB in brackets, measured on 2026-12-28 while other builds were running:

| Values in the list | `count(DISTINCT v)` | | `max(v)` | |
|---|---|---|---|---|
| 5,000 | 36 ms (5) | 225 MB (128) | 15 ms (5) | 32 MB (126) |
| 10,000 | 129 ms (6) | 803 MB (128) | 53 ms (5) | 30 MB (126) |
| 20,000 | 313 ms | 3,495 MB | | |
| 40,000 | not tried (7) | (134) | 764 ms (5) | 33 MB (129) |
| 80,000 | not tried (10) | (138) | 3,100 ms (6) | 37 MB (133) |

## The cause

Confirmed with `--record` and these numbers: time grows with the square, and so does memory with `DISTINCT`. The plan is

```
part 0: g                                               → 1 row
part 1: unnest(part 0) semi part 0 on l, grouped by l   → 1 row
part 2: part 0 left part 1 on l
```

For each value of the list, the whole list is hashed and compared twice: for the semi join, and as the key of the groups. `count(DISTINCT v)` first groups by the list and `v`, and each of these groups has its own copy of the list. The semi join is a mistake of its own. It should be left out if the subquery only has values of the outer rows anyway, but `is_made_from` doesn't look into `unnest`.

## What others do

- **[Neumann and Kemper](https://dl.gi.de/items/137d6917-d8fe-43aa-940b-e27da7c01625)** collect the different outer values, calculate the subquery for all of them, and join by the values. That's what we do, and it has this problem.
- **DuckDB** does the same, but not if one of the values is a list. Then it numbers the outer rows, and that's the key (`PerformDuplicateElimination` in `plan_subquery.cpp`). So the same list in many rows is calculated many times. Text is still a key, so `unnest(string_to_array(text, ' '))` should have the same problem as ours.

## Design

**We number the different values, and not the outer rows:**

```
outer rows  →  different values with a number  →  the subquery, grouped by the number
outer rows left join values on the list  left join subquery on the number
```

- **Each list is hashed twice per outer row,** however long the subquery takes, and equal ones are still only calculated once.
- **Nothing has to be read twice in the same way.** The numbers are stored with the values, and the outer rows find theirs by value.
- **The number is the place of a row in a stored result,** so it costs nearly nothing, and looking one up is a subtraction.
- **For which subqueries:** those with an `unnest` somewhere in them, if they use a list, JSON or text from outside. Only then there are more rows for longer values. All others stay as they are.
- **Several subqueries over the same values** share the numbers.
- **Nested subqueries** use the number that's already there in place of the list. If they only need some of the values, these get numbers of their own, which are found by the first ones.
- **After grouping,** the list is fetched by the number if something still needs it.

## Steps

1. Look into `unnest` when checking whether a filter is in vain.
2. Results with a number for each row.
3. Numbers for values in the front end.
4. Tests, and measuring both long and many short lists.
