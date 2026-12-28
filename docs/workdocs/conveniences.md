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

**Step 2 is done** (2026-12-28), apart from what's left out below. Tests are in `series.rs`, `lists.rs` of the compiler, and `by_hand/series.sql`, and what others do is in [sql-semantics.md](../sql-semantics.md#series).

- **A series between two constants is a table without memory** (`Origin::Progression`): how many rows there are, and a first value and a step for each column. Any part of it can be calculated from the row number, so conditions, and the keys of a finished join table, turn into ranges of rows. Values of subqueries are known before that's needed.
- **If the ends depend on a row, it's an `unnest` without lists** (`Added` in `program.rs`). The first value, the step and the count are normal expressions, and a kernel makes the values. That also works in `SELECT unnest(range(n))`.
- **With months, each value depends on the one before.** From the first one whose day every month has, up to the 28th, only the number of the month changes. So a kernel then makes four at once, without a loop over the months before.
- **With a time zone,** hours are a series in UTC, and days and months are one of local times, which become moments afterwards. So all of the above works the same way.
- **Few rows can become many values.** So tables in memory have smaller morsels below an `unnest`, going by how many values there probably are (`Scan::per_row`). Before, 100,000 rows with 68 months each only had one thread.
- **Measured** against DuckDB 2.0.1 on 8 cores of Graviton5, in turns, the best of five, while others used the machine as well. The tables are those of TPC-H at scale factor 1:

  | | Ours | DuckDB |
  |---|---|---|
  | `sum(i)` of a billion values | 85 ms | 996 ms |
  | `WHERE i % 7 = 3`, a billion values | 177 ms | 4,585 ms |
  | `GROUP BY i % 1000`, a billion values | 399 ms | 9,139 ms |
  | `WHERE i BETWEEN 5000 AND 5010`, or joined with `nation`, out of a billion | 1.0 and 1.5 ms | 1,267 and 1,777 ms |
  | Which of 6 million numbers aren't in `orders` | 11.5 ms | 115 ms |
  | `orders` for each day in 40 years | 18 ms | 34 ms |
  | How many lines are on the way on each day: 99 million values | 90 ms | 510 ms |
  | All months between the first and last order of each customer: 6.8 million | 51 ms | 114 ms |
  | `generate_series(1, l_linenumber)` for 6 million rows | 24 ms | 76 ms |
  | The same as lists | 12.5 ms | 92 ms |
- **Fixed on the way:** `LEFT JOIN LATERAL unnest(a) WITH ORDINALITY ... ON true` returned 1 in place of null for rows without values, and `-9223372036854775808` wasn't a number.
- **Left out, with clear errors:** lists of months that depend on the row (in `FROM` and `unnest`, they work), a number of months that isn't a constant, an outer join with a condition other than `true` (as for `unnest`), more than 4 billion values for one table, and with a time zone, a step that has both days and hours.

**State:** steps 1 and 2 are done, and step 3 is open.
