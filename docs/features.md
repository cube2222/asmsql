# Features

asmsql runs SQL queries over files, and tables in PostgreSQL, from the command line. There's no server, and nothing to import first. It compiles each query to ARM64 machine code.

```
$ asmsql "SELECT customer, sum(amount) AS total FROM 'orders.csv' GROUP BY customer ORDER BY total DESC"
customer  total
Bo        80.0
Ada       47.5
Cy        8.99
```

This page is about what works, and [what doesn't](#what-doesnt-work), as of 2027-01-02.

<!-- For agents: only update this page when you're asked to. Then go through the commits since 0a8f8d37, try what changed, and set the new date and commit. -->

## Running it

`brew install cube2222/asmsql/asmsql` installs it. That takes a few minutes, because it's built for exactly your processor. The [readme](../README.md#installation) also says how to build it without Homebrew.

- **`asmsql "SELECT ..."`** runs a statement, or several with semicolons in between. If one fails, those after it don't run.
- **`asmsql -f report.sql`** runs the statements in a file, and so does `asmsql < report.sql`.
- **In a terminal, results are tables,** and long ones only show their first and last 20 rows. Files and other programs get all rows, with tabs in between. (On this page, they're aligned.)
- **What should always be there** can be in `~/.config/asmsql/init.sql`, such as views and databases. It runs first each time, unless there's `--no-init`. `asmsql --help` lists all options.

### The interactive mode

```
$ asmsql
> CREATE TABLE totals AS SELECT customer, sum(amount) AS total FROM 'orders.csv' GROUP BY customer;
> SELECT * FROM totals WHERE total > 40 ORDER BY total;
 customer │  total
 VARCHAR  │ DOUBLE
──────────┼────────
 Ada      │   47.5
 Bo       │   80.0
```

- **A statement can have several lines,** and ends with a semicolon. Tables and views stay until the end of the session. Ctrl-C stops a statement, Ctrl-D ends the session, and `.help` shows what else there is.
- **The tab key** completes names of columns, tables, functions and files. The arrow keys and Ctrl-R find earlier statements, also from other sessions. These are kept in `~/.local/state/asmsql/history`, but not those with a password.

## Files

The name of a file is the name of a table: `SELECT * FROM 'orders.csv'`. `FROM orders.csv` works as well.

| | |
|---|---|
| **Parquet** | Uncompressed, or with Snappy, zstd or gzip. Also lists, structs and maps |
| **CSV** | `.csv` and `.tsv`, also compressed as `.csv.gz` or `.csv.zst`. Whether there's a header, and whether values are separated by commas, semicolons, bars or tabs, is found out |
| **JSON** | `.json`, `.jsonl` and `.ndjson`, also compressed. The file can have an object in each line, objects over several lines, or one large array |
| **Vortex** | `.vortex`, only for reading. Columns that are packed with `pco` or `zstd` can't be read |
| **Many files** | `'logs/*.csv'`, `'logs/2024-0?.csv'`, or `'logs/**/*.parquet'` with all folders below. The column `filename` says where a row is from |
| **Folders as columns** | In `'events/year=2024/month=5/a.parquet'`, `year` and `month` are columns. A filter about them leaves out whole files |
| **S3** | `'s3://bucket/logs/*.parquet'`, with the same settings and credentials as AWS's own tools |
| **Web** | `'https://example.com/orders.parquet'`, but without `*` |
| **Pipes** | `cat orders.csv \| asmsql "SELECT * FROM '/dev/stdin'"`. All of it is kept in memory |

- **CSV and JSON files don't say which types they have,** so asmsql looks at the first 1,000 rows. If a later value doesn't fit, that's an error with the line. `--sample 100000` looks at more rows.
- **For other files, there are options:** `read_csv('x.txt', delim = ';', header = false, nullstr = 'NA', columns = {'id': 'BIGINT', 'day': 'DATE'})`. There's also `read_json` and `read_parquet`. They take lists of files as well.
- **With several files, the first ones say what the columns are.** If a later one doesn't have a column that the query needs, that's an error. With the option `union_by_name = true`, or `--union-by-name` for all files, columns are matched by their names, and missing ones are null.
- **`DESCRIBE 'orders.csv'`** shows the columns and their types, and `SUMMARIZE 'orders.csv'` also the smallest and largest values, averages, and how many are null.

### Writing files

```sql
COPY (SELECT * FROM 'orders.csv' WHERE amount > 10) TO 'large.parquet'
```

- **Formats:** Parquet, CSV and JSON with an object in each line. The ending decides, or an option such as `(FORMAT csv)`. `COPY ... TO '/dev/stdout' (FORMAT csv)` prints CSV for other programs, and JSON works as well.
- **Options:** `HEADER`, `DELIMITER`, `QUOTE` and `NULL` for CSV, `ROW_GROUP_SIZE` and `PARQUET_VERSION` for Parquet, and `COMPRESSION`. A name such as `x.csv.gz` or `x.json.zst` is enough to compress a file.
- **A folder for each value:** `COPY ... TO 'sales' (FORMAT parquet, PARTITION_BY (year, month))`
- **If a query fails, the old file stays as it was.** A new one only appears once it's complete.
- **Writing to S3** has only been tested with a simulated server so far, and not with the real one.

## PostgreSQL

```sql
ATTACH 'postgres://anna@db.example.com/shop' AS shop;
SELECT c.name, sum(o.amount) FROM 'orders.csv' AS o JOIN shop.public.customers AS c ON o.customer = c.id GROUP BY c.name
```

- **It can only read.** Only the needed columns are sent, and the server filters and groups rows where that's possible.
- **The settings are the same as for `psql`,** such as `?sslmode=require` in the URL, and the password can be in `~/.pgpass`.
- **`FROM postgres_query('shop', 'SELECT ...')`** runs a whole `SELECT` there, in PostgreSQL's own SQL.
- **Types that asmsql doesn't have are text,** such as enums and `inet`. A `numeric` without a fixed number of digits can have too many after the point, which is an error. A cast in `postgres_query` helps.

## SQL

| | |
|---|---|
| **Joins** | Inner, `LEFT`, `RIGHT`, `FULL`, `CROSS`, `NATURAL`, `SEMI`, `ANTI`, `LATERAL` and `POSITIONAL`, with any condition, such as `a.x < b.y` |
| **Joins by time** | `ASOF JOIN` finds the last row at or before a point in time. Periods that overlap are normal joins with `<` and `>`, and there's `OVERLAPS` |
| **Subqueries** | Everywhere, also if they use columns of the query around them: `IN`, `EXISTS`, `ANY`, `ALL`, or as a value. There's also `WITH`, and `WITH RECURSIVE` |
| **Grouping** | `GROUP BY ALL`, `ROLLUP`, `CUBE`, `GROUPING SETS`, `HAVING`, `DISTINCT ON`, and `FILTER (WHERE ...)` for a single aggregate |
| **Windows** | All ranking functions, `lag` and `lead`, aggregates, frames with `ROWS`, `RANGE` and `GROUPS`, `EXCLUDE`, `IGNORE NULLS`, `QUALIFY`, and named windows |
| **Putting results together** | `UNION`, `INTERSECT` and `EXCEPT`, also with `ALL`, and `UNION ALL BY NAME` |
| **Columns** | `* EXCLUDE (a)`, `* REPLACE (... AS a)`, `* RENAME (a AS b)`, `COLUMNS('id\|amount')`, and new names right away: `SELECT a + 1 AS b, b * 2` |
| **Tables from nothing** | `VALUES`, `range`, `generate_series`, also for dates, and `unnest` |
| **Others** | `PIVOT`, `UNPIVOT`, `FETCH FIRST 3 ROWS WITH TIES`, `TABLESAMPLE`, and `USING SAMPLE 10` |
| **Statements** | Besides queries and `COPY`, there's `CREATE VIEW`, `CREATE TEMP TABLE ... AS`, `DROP`, `ATTACH`, `DETACH`, `SHOW TABLES`, `DESCRIBE`, `SUMMARIZE`, `EXPLAIN` and `EXPLAIN ANALYZE` |

**A column for each category:**

```
$ asmsql "PIVOT 'orders.csv' ON category USING sum(amount) GROUP BY customer ORDER BY customer"
customer  books  games
Ada       12.5   35.0
Bo        20.0   60.0
Cy        8.99   NULL
```

**The price at the time of each trade:**

```
$ asmsql "SELECT t.time, t.amount, p.price FROM 'trades.csv' AS t ASOF JOIN 'prices.csv' AS p ON t.time >= p.time"
time      amount  price
10:00:05  3       1.1
10:00:20  5       1.2
```

**A row for each item in a JSON file:**

```
$ asmsql "SELECT id, item->>'name' AS name, (item->'price')::DOUBLE AS price FROM 'carts.json', unnest(items) AS i(item)"
id  name  price
1   pen   1.5
1   ink   7.0
2   pen   1.5
```

## Types

| | |
|---|---|
| **Numbers** | Whole numbers with 8 to 64 bits, with and without a sign, `FLOAT`, `DOUBLE`, and `DECIMAL` with up to 38 digits. `HUGEINT` is a `DECIMAL(38, 0)` |
| **Dates and times** | `DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ`, `INTERVAL`, and with nanoseconds `TIMESTAMP_NS` and `TIME_NS`. Dates and timestamps can be `'infinity'` |
| **Nested** | Lists such as `INTEGER[]`, `STRUCT`, `MAP`, and `JSON` |
| **Vectors** | `FLOAT[768]` or `vector(768)`, which is a list with exactly that many numbers, and `DOUBLE[768]`. They can't have nulls |
| **Bytes** | `BLOB`, also as `BYTEA`, and written as `'\x00ff'` |
| **`UUID`** | In small or capital letters, with or without hyphens. For functions of text and `LIKE`, it has to be cast, as in `id::VARCHAR` |
| **Others** | `BOOLEAN` and `VARCHAR`. A length, as in `VARCHAR(10)`, is ignored |

## Functions

These are the most useful ones, and there are more.

| | |
|---|---|
| **Conditions** | `CASE`, `coalesce`, `nullif`, `if`, `greatest`, `least`, `IS DISTINCT FROM`, `TRY_CAST`, `try(...)` |
| **Text** | `lower`, `upper`, `trim`, `lpad`, `substring`, `left`, `right`, `replace`, `split_part`, `concat_ws`, `contains`, `starts_with`, `strpos`, `length`, `levenshtein`, `strip_accents`, `format`, `printf` |
| **Patterns** | `LIKE`, `ILIKE`, `LIKE ANY ('a%', 'b%')`, `GLOB`, `SIMILAR TO`, `~`, `regexp_matches`, `regexp_extract`, `regexp_extract_all`, `regexp_replace`, `regexp_split_to_array` |
| **Hashes and encodings** | `md5`, `sha1`, `sha256`, `hash`, `encode` and `decode` with `base64` and `hex`, `uuid`, `uuidv7` |
| **Numbers** | `round`, `floor`, `ceil`, `trunc`, `abs`, `sqrt`, `power`, `exp`, `ln`, `log`, `sin` and the like, `gcd`, `width_bucket`, `&`, `\|`, `<<` and `>>` for bits, `random` |
| **Dates and times** | `now`, `extract`, `date_trunc`, `date_diff`, `time_bucket`, `last_day`, `age`, `make_date`, `make_interval`, `AT TIME ZONE`. `strftime` and `strptime` take formats such as `'%Y-%m-%d'`, and `to_char` and `to_date` also `'YYYY-MM-DD'` |
| **Aggregates** | `count`, `sum`, `avg`, `min`, `max`, `median`, `mode`, `quantile_cont`, `percentile_cont`, `stddev`, `variance`, `corr`, `regr_slope`, `arg_max`, `first`, `last`, `bool_and`, `count_if`, `string_agg`, `array_agg`, `histogram`, `skewness`, `approx_count_distinct`, `approx_top_k`, and the best few with `max(x, 3)` |
| **Lists** | `a[1]`, `a[2:3]`, `len`, `list_contains`, `list_sort`, `list_distinct`, `list_sum`, `flatten`, `&&`, `@>`, `list_transform(a, x -> x * 2)` or `lambda x: x * 2`, `list_filter`, `list_reduce`, `[x * 2 FOR x IN a IF x > 1]` |
| **Vectors** | `<->` for the distance, `<=>` for the cosine distance, `<#>` for the negative product, and `<+>` for the sum of all differences. `ORDER BY embedding <=> [0.1, 0.8] LIMIT 10` finds the closest rows. There's no index, so it reads all of them |
| **Structs and maps** | `{'a': 1}`, `s.a`, `struct_insert`, `map {'a': 1}`, `m['a']`, `map_keys`, `map_entries` |
| **JSON, reading** | `->`, `->>`, paths such as `'$.items[*].name'`, `json_extract`, `json_each`, `json_keys`, `json_array_length`, `json_path_query`, `json_to_recordset`, `JSON_TABLE` |
| **JSON, making and changing** | `to_json`, `json_object`, `json_agg`, `json_set`, `json_remove`, `json_merge_patch` |

Many names from other databases work as well, such as `nvl`, `iif`, `dateadd`, `datediff`, `charindex`, `listagg`, `group_concat` and `SELECT TOP 10`. Where databases disagree about one, [this table](sql-semantics.md#names-from-other-databases) says what it means here.

## Good to know

Most things are as in PostgreSQL or DuckDB. These could surprise you:

- **`/` always returns a float.** So `5 / 2` is 2.5, and `1 / 0` is infinity. For whole numbers, there's `//`.
- **Whole numbers and decimals that get too large are an error.** They never wrap around.
- **Nulls come last,** also with `DESC`.
- **Without `ORDER BY`, rows come in the order of the file.** With joins, many files or PostgreSQL, they can have any order.
- **Text is sorted by its bytes,** so `B` comes before `a`, and `ä` after `z`.
- **An empty field in a CSV file is null,** also `""`.
- **Two `JSON` values are compared by how they're written,** so 10 comes before 9. A cast helps, as in `(item->'price')::DOUBLE`.
- **Some columns are read as text:** UUIDs in CSV and JSON files, and bytes in Parquet files, even if `COPY` wrote them from a `BLOB`. Only bytes with a fixed length are a `BLOB`.
- **A value that can't be calculated or converted is an error,** but only if the result needs it. So a query can work with `LIMIT 10`, and fail without it. `TRY_CAST` returns null instead.
- **A `TIMESTAMPTZ` is shown in the time zone of your machine.** `--time-zone Europe/Warsaw` changes that.

The [notes on semantics](sql-semantics.md) say in detail where we differ from PostgreSQL, DuckDB and DataFusion.

## What doesn't work

**The limits:**

- **Only ARM64 processors:** Macs with Apple Silicon, and Linux from ARMv8.2 on, such as AWS Graviton2. It doesn't run on x86.
- **Nothing is stored between two calls.** Views and temporary tables are gone at the end of a call or session. `CREATE TABLE` only works in the interactive mode, and makes a temporary one.
- **Groups, sorts, joins and the result have to fit into memory,** or the query fails. Files can be larger. A query may use half of the machine's memory, and `--query-memory 8000` sets another limit, in MB.
- **With `--spill /tmp`, most of what doesn't fit goes to that folder,** and `--spill-limit 50000` says how many MB that can be. Some things still have to fit: all rows of a recursion, all values of a `median` or `string_agg` without `GROUP BY`, a single very large group, and the rows of some window functions without `PARTITION BY`, such as `nth_value`.

**Planned:** Parquet files with LZ4 or Brotli, and their columns with `FLOAT16`, `VARIANT` or only nulls. Reading a pipe without keeping all of it in memory.

**Not planned:**

- `INSERT`, `UPDATE`, `DELETE` and `MERGE`
- Sorting and comparing text by the rules of a language (`COLLATE`)
- The types `BIT`, `UNION`, `TIME` with a time zone, and `JSONB` with its functions, such as `jsonb_agg`. There's `JSON` and `json_agg`
- `MATCH_RECOGNIZE`, full-text search, geographic functions, XML, Excel files, and `SEARCH`, `CYCLE` and `USING KEY` for recursions

**Also missing,** without a plan so far:

- Other formats and databases, such as Avro, ORC, Arrow, Delta Lake, Iceberg, SQLite and MySQL
- The type `ENUM`, which is read as text, and arrays with a fixed length of anything but floats, such as `INTEGER[3]`
- Casting text to a list, as in `'[1, 2]'::INTEGER[]`. `'[1, 2]'::JSON::INTEGER[]` works
- Formats and time zones that come from a column, as in `strftime(day, format)`, and `to_char` for intervals
- `json_structure`, `json_transform` and `json_tree`
- Macros, `SET`, and parameters such as `$1`

If a query needs something that isn't supported, you get an error that says what it is.

The [current status](current_status.md) says what we're working on right now. How fast asmsql is, is in the [benchmarks](benchmarks.md).
