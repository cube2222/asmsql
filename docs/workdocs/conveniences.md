# Conveniences

**Goal:** what makes writing queries by hand comfortable, and what people coming from DuckDB expect. Most of it only concerns the front end.

## What others do

Tried on 2026-12-28 with PostgreSQL 18, DuckDB 2.0.1 and DataFusion 56:

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `generate_series(1, 10, 3)` in `FROM`, both ends included | Yes | Yes | Yes | Yes |
| `range(1, 4)` in `FROM`, without the end | - | Yes | Yes | Yes |
| A series of dates or timestamps by an interval | With a time zone for dates | Timestamps | Timestamps | Timestamps |
| Adding `1 month` to 2024-01-31 again and again | 02-29, 03-29, 04-29 | The same | The same | The same |
| `SELECT generate_series(1, 3)` | A row for each | A list | Error | A list, so that `unnest` works |
| A series whose end comes from another table | Works | Works | Error | Works |
| `SELECT * EXCLUDE (b)`, or `EXCEPT (b)` | - | Yes | Yes | Yes |
| `SELECT * REPLACE (b + 1 AS b)` | - | Yes | Yes | Yes |
| `SELECT * RENAME (b AS z)`, `* LIKE 'a%'`, `COLUMNS('a.*')` | - | Yes | - | Yes |
| `GROUP BY ALL` | - | Yes | Yes | Yes |
| `ORDER BY ALL` | - | Yes | - | Works already |
| `FROM t` without `SELECT`, or before it | - | Yes | Only with `SELECT` | Yes |
| `SELECT a + 1 AS b, b * 2`, a name from the same `SELECT` | - | Yes | - | Yes. A column of the table with that name comes first, as in DuckDB |
| `LIMIT 50 PERCENT` | - | Yes | - | Not yet |
| `PIVOT` | - | Yes | - | Not yet |

## Design

1. **The result columns:** `EXCLUDE`, `EXCEPT`, `REPLACE`, `RENAME`, `COLUMNS(...)`, names from the same `SELECT`, and `FROM` first. If a name in `EXCLUDE` doesn't exist, that's an error, as in the others.
2. **`GROUP BY ALL`:** all columns of the result without an aggregate.
3. **`generate_series` and `range`** are a table without any memory. **Here we go further:** the rows are calculated in the pipeline from their number, like a column that is `start + place * step`. Its smallest and largest value are known, so joins and filters can use them: `FROM generate_series(1, 1000000000) t(x) WHERE x < 10` only makes nine rows. With a series that depends on another table, it's an `unnest` whose values aren't stored.
4. **`filename`,** a hidden column of every table from files, as in DuckDB. It's the same for a whole row group, so a filter on it skips files before anything is read. It's only there if a query uses it, and never part of `*`.
5. **Several statements in one call,** separated by `;`, as [Kuba decided](../clarifications.md#planning-and-running-queries): `CREATE VIEW`, `CREATE OR REPLACE VIEW` and `DROP VIEW`, and then any number of queries. Each query prints its result. A view is like a name from `WITH`, and nothing is stored. After an error, nothing else runs.
6. **`DESCRIBE`** returns the names and types of a table, a file or a query: `DESCRIBE 'data/*.parquet'`. Types have the names that DuckDB uses. `typeof(x)` returns the same as text.
7. **`EXPLAIN`** prints the plan of a query, as it is before anything runs. Because our plans change while they run, `EXPLAIN ANALYZE` runs the query, and prints what `--record` does, with the time and rows of each part.
8. **Small functions:** `if(c, a, b)`, `md5`, `hash`, `0x1F`, `1_000`, and trailing commas.

**Left out:** `PIVOT` and `UNPIVOT` need a design of their own, because their columns can depend on the data. `TABLESAMPLE` and `LIMIT 50 PERCENT` are rare.

## Steps

1. Everything about the result columns, `GROUP BY ALL`, and the small functions.
2. `generate_series` and `range`, measured against DuckDB for a billion rows, and in joins that fill the gaps of a time series.
3. `filename`, several statements, views, `DESCRIBE` and `EXPLAIN`.

## Results

**Step 1 is done** (2026-12-28). Tests are in `conveniences.rs` and `by_hand/conveniences.sql`, and what others do is in [sql-semantics.md](../sql-semantics.md#order-and-names).

- **Names from the same `SELECT`** are looked up in the scope (`Results` in `front_end/expression.rs`), and not replaced in the text. So subqueries, aggregates and window functions can use them, and a name in there can't suddenly mean the column of another table. The order is: a column of the tables, a column of the queries around it, an item of the same `SELECT`, and then one of those further out.
- **`COLUMNS`** has to become several expressions before anybody looks for aggregates. So it's replaced in the syntax tree once the tables are known, and the statement is resolved again, as for aggregates that belong further out (`front_end/star.rs`). That's kept for when the rest is planned again.
- **`* LIKE`** and `FROM` first are changed before parsing, because the parser only knows a part of that.
- **`hash`** is calculated with SIMD in the pipeline, with the hash that groups use. **`md5`** has a kernel of its own. For all lines of TPC-H at scale factor 1, in turns with DuckDB, while others used the machine as well:

  | `max(...)` of | Ours | DuckDB |
  |---|---|---|
  | `md5(l_comment)` | 158 ms | 250 ms |
  | `hash(l_orderkey)` | 9.5 ms | 21 ms |
  | `hash(l_orderkey, l_partkey, l_suppkey)` | 19 ms | 42 ms |
  | `hash(l_comment)` | 24 ms | 71 ms |
- **Not done:** `COLUMNS` with a lambda function, `*COLUMNS(*)` as several arguments, `COLUMNS(t.* EXCLUDE (a))`, `* GLOB` and `* SIMILAR TO`. Clear errors, and rare.

**State:** step 1 is done, and steps 2 and 3 are open.
