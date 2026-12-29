# Random numbers

A part of step 11 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29.

**Goal:** `random()`, `uuid()` and samples of a table, which PostgreSQL, DuckDB and DataFusion all have:

```sql
SELECT * FROM events ORDER BY random() LIMIT 10;
SELECT * FROM events WHERE random() < 0.01;
SELECT gen_random_uuid() AS id, * FROM customers;
SELECT * FROM events TABLESAMPLE 1%;
```

## What others do

They have a generator with a state, and mark such functions as volatile, so that the optimizer leaves them alone. Tried on 2026-12-29:

| | PostgreSQL | DuckDB | DataFusion |
|---|---|---|---|
| Two calls in a row of the result | Differ | Differ | Differ |
| `SELECT r, r FROM (SELECT random() AS r)` | The same | The same | The same |
| `SELECT (SELECT random()) FROM t` | One value for all rows | The same | The same |
| A subquery that depends on the row, `(SELECT random() + x * 0)` | One for each row | One for each row | One for all |
| A name from `WITH` that's used twice | The same rows | The same rows, unless it's `NOT MATERIALIZED` | Others each time |
| `setseed(0.5)` | Works | Works | None |
| `gen_random_uuid()`, `uuid()` | The first one | Both | The second one |

## How it works

**There's no generator. A random number is a function of the row,** the call, and a seed for the whole statement. So all copies of a call return the same, wherever the optimizer moves them, and also if some rows are read twice. Counter-based generators such as those of [Random123](https://doi.org/10.1145/2063384.2063405) work like that.

1. **Each call gets a number** before anything else looks at the statement: `random()` becomes `numbered random(1)`. So two calls are different expressions, and copies of the same one stay equal.
2. **Each table has a hidden column with the number of the row,** like `filename`: the file together with the row in a Parquet file, the place in a JSON or CSV file where the line starts, or the row in memory.
3. **The number is seven rounds of AES** over that number, together with the seed and the call. The CPU has instructions for them. The low 53 bits become a float from 0 to 1.
4. **For other rows, it needs something else that tells them apart:**

   | Rows of | |
   |---|---|
   | A join | The numbers of the rows on both sides |
   | A subquery that only chooses, calculates and filters | Those of its table |
   | Groups | Their keys |
   | `DISTINCT` and `UNION` | All of their columns, because no two rows are the same |
   | `generate_series` and `unnest` | The places of the values |
   | A recursion | The numbers of the round before |
   | `UNION ALL` | Those of each side, together with its number |
   | `EXCEPT ALL` and `VALUES` | They're stored, and get numbers |

5. **A subquery that depends on a row** also needs the number of that one, so that each row gets its own value, as in PostgreSQL and DuckDB. In a subquery that only has a random number, that doesn't count as depending on it, because then it runs once.

Because it's an ordinary expression with ordinary columns, no rule of the optimizer has to know about any of this.

## Where we go further

- **The same seed gives the same result with any number of threads.** In DuckDB, `setseed` only helps with a single one, and in PostgreSQL, only the main process can call `random()`.
- **A filter such as `random() < 0.01` runs with SIMD,** and moves to the table like any other.
- **Nothing is stored for joins and groups.**

## Steps

1. The hidden column, and `random()` with everything around it: `setseed`, and `EXPLAIN`.
2. `uuid()`, `uuidv4()` and `gen_random_uuid()`, as text.
3. Samples, where at least two of the three have the same syntax.
