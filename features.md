# Features

What the engine can do today, and what it can't. For what comes next, see [current_status.md](current_status.md).

**As of 2026-12-24,** commit `d7cea12c850bb3574f5b60f6896ad3948b10c383`.

> **For agents:** only update this file when you're explicitly asked to. Then go through the commits since the one above, try out what changed, and set the new date and commit.

## In short

A command line tool that runs SQL queries over Parquet files. Each query is compiled to ARM64 machine code, and runs on all cores. It works on macOS with Apple Silicon, and on Linux on ARM64.

```sh
sqlasm "SELECT s, count(*) AS n FROM 'data/*.parquet' WHERE x > 5 GROUP BY s ORDER BY n DESC LIMIT 10"
```

- **A query reads one table,** which can have many files. There are no joins or subqueries yet.
- **31 of ClickBench's 43 queries run,** and 2 of TPC-H's 22.

## What works

### Data

| | |
|---|---|
| **Files** | Parquet, uncompressed or with Snappy |
| **Where they are** | On disk or on S3, one file or a pattern such as `hits_*.parquet` |
| **Types** | Whole numbers, floats, decimals with up to 18 digits, dates, text |
| **As a Rust library** | Also tables in memory, and cancelling a query |

### SQL

| | |
|---|---|
| **Clauses** | `SELECT`, `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT`, `OFFSET` |
| **Aggregates** | `count`, `sum`, `min`, `max`, `avg` |
| **Calculations** | `+` `-` `*` `/` `%`, and `//` for whole numbers |
| **Conditions** | Comparisons, `AND`, `OR`, `NOT`, `IN`, `BETWEEN`, `IS NULL` |
| **Text** | `LIKE`, `ILIKE`, comparing and sorting, `length`, `strlen` |
| **Dates** | Comparing, adding days, and the days between two dates |
| **Casts** | Between numbers, and from numbers to dates |

Expressions work everywhere: in results, filters, aggregates, and as keys for grouping and sorting.

### Good to know

- **Whole numbers and decimals that get too large are an error,** and never silently wrong. Floats become infinity.
- **Without `ORDER BY`,** rows come in the order of the file.
- **Only what's needed is read:** the columns that a query uses, and the parts of a file that can have matching rows. A `LIMIT` stops reading early.
- **Groups, sorted rows and results have to fit in memory,** but files don't. By default, a query may use half of the machine's memory for them, and `--query-memory` changes that.
- **Where SQL engines disagree,** we mostly do what DuckDB does. ([Details](research/20261223-sql-semantics.md))

## What doesn't work yet

**Being built right now:**

- JSON and CSV files
- Timestamps, `extract` and `date_trunc`
- `CASE`, `coalesce`, `substring` and regular expressions

**Planned:**

- Joins
- Subqueries
- `count(DISTINCT ...)`
- Parquet files with zstd
- Queries that need more memory than there is, by using the disk
- A type for JSON values

**Missing, without a plan so far:**

- **SQL:** `SELECT DISTINCT`, window functions, `UNION`, `WITH`, aliases for tables, and `FILTER` for aggregates
- **Functions:** joining strings with `||`, `upper` and `lower`, `round` and `abs`, `median` and `stddev`
- **Casts** to and from text
- **Parquet:** columns with true or false, nested columns, large unsigned numbers, decimals with more than 18 digits, and other compressions such as gzip
- **Anything but queries:** creating tables, writing files, and `EXPLAIN`
- **x86 processors**

## Performance

**Not measured for this commit yet.** The numbers need our two main machines, a MacBook Air with an M4 and an AWS Graviton5 with 8 cores.

Times are in ms. "Best other" is the faster one of DuckDB and DataFusion.

| Query | M4: best other | M4: ours | M4: lead | Graviton5: best other | Graviton5: ours | Graviton5: lead |
|---|---|---|---|---|---|---|
| Filter and sum, 20M rows | – | – | – | – | – | – |
| Group 20M rows into 2M groups | – | – | – | – | – | – |
| Sort 20M rows by a number | – | – | – | – | – | – |
| The best 10 of 20M rows | – | – | – | – | – | – |
| Calculations with floats | – | – | – | – | – | – |
| Search text, `URL LIKE '%google%'` | – | – | – | – | – | – |
| Group by text, the 10 most common URLs | – | – | – | – | – | – |
| Sort 5M rows by text | – | – | – | – | – | – |
| TPC-H Q1 | – | – | – | – | – | – |
| TPC-H Q6 | – | – | – | – | – | – |
| ClickBench, all queries that run | – | – | – | – | – | – |
| 10,000 small files on S3 | | | | – | – | – |

Older measurements are in [current_status.md](current_status.md#where-we-are).
