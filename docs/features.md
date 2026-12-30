# Features

asmsql runs SQL queries over files, from the command line. There's no server, and nothing to import first. It compiles each query to ARM64 machine code.

```
$ asmsql "SELECT customer, sum(amount) AS total FROM 'orders.csv' GROUP BY customer ORDER BY total DESC"
customer  total
Bo        80.0
Ada       47.5
Cy        8.99
```

This page is about what works, and [what doesn't](#what-doesnt-work), as of 2026-12-30.

<!-- For agents: only update this page when you're asked to. Then go through the commits since 8eebc66b, try what changed, and set the new date and commit. -->

## Files

The name of a file is the name of a table: `SELECT * FROM 'orders.csv'`.

| | |
|---|---|
| **Parquet** | Uncompressed, or with Snappy, zstd or gzip. Also lists, structs and maps |
| **CSV** | `.csv` and `.tsv`, also compressed as `.csv.gz` or `.csv.zst`. Whether there's a header, and whether values are separated by commas, semicolons, bars or tabs, is found out |
| **JSON** | `.json`, `.jsonl` and `.ndjson`, also compressed. The file can have an object in each line, objects over several lines, or one large array |
| **Many files** | `'logs/*.csv'`, `'logs/2024-0?.csv'`, or `'logs/**/*.parquet'` with all folders below. The column `filename` says where a row is from |
| **Folders as columns** | In `'events/year=2024/month=5/a.parquet'`, `year` and `month` are columns. A filter about them leaves out whole files |
| **S3** | `'s3://bucket/logs/*.parquet'`, with the same settings and credentials as AWS's own tools |

- **CSV and JSON files don't say which types they have,** so asmsql looks at the first 1,000 rows. If a later value doesn't fit, that's an error with the line. `--sample 100000` looks at more rows.
- **With several files, the first ones say what the columns are.** If a later one doesn't have a column that the query needs, that's an error.
- **`DESCRIBE 'orders.csv'`** shows the columns and their types.

### Writing files

```sql
COPY (SELECT * FROM 'orders.csv' WHERE amount > 10) TO 'large.parquet'
```

- **Formats:** Parquet, CSV and JSON with an object in each line. The ending decides, or an option such as `(FORMAT csv)`.
- **Options:** `HEADER`, `DELIMITER`, `QUOTE` and `NULL` for CSV, `ROW_GROUP_SIZE` and `PARQUET_VERSION` for Parquet, and `COMPRESSION`. A name such as `x.csv.gz` or `x.json.zst` is enough to compress a file.
- **A folder for each value:** `COPY ... TO 'sales' (FORMAT parquet, PARTITION_BY (year, month))`
- **If a query fails, the old file stays as it was.** A new one only appears once it's complete.
- **For other programs:** results are printed with tabs in between. (On this page, they're aligned.) `COPY ... TO '/dev/stdout' (FORMAT csv)` prints CSV instead, and JSON works as well.
- **Writing to S3** has only been tested with a simulated server so far, and not with the real one.

## SQL

| | |
|---|---|
| **Joins** | Inner, `LEFT`, `RIGHT`, `FULL`, `CROSS`, `NATURAL`, `SEMI`, `ANTI` and `LATERAL`, with any condition, such as `a.x < b.y` |
| **Joins by time** | `ASOF JOIN` finds the last row at or before a point in time. Periods that overlap are normal joins with `<` and `>`, and there's `OVERLAPS` |
| **Subqueries** | Everywhere, also if they use columns of the query around them: `IN`, `EXISTS`, `ANY`, `ALL`, or as a value |
| **`WITH`** | Also `WITH RECURSIVE` |
| **Grouping** | `GROUP BY ALL`, `ROLLUP`, `CUBE`, `GROUPING SETS`, `HAVING`, `DISTINCT ON`, and `FILTER (WHERE ...)` for a single aggregate |
| **Windows** | All ranking functions, `lag` and `lead`, aggregates, frames with `ROWS`, `RANGE` and `GROUPS`, `EXCLUDE`, `IGNORE NULLS`, `QUALIFY`, and named windows |
| **Putting results together** | `UNION`, `INTERSECT` and `EXCEPT`, also with `ALL`, and `UNION ALL BY NAME` |
| **Columns** | `* EXCLUDE (a)`, `* REPLACE (... AS a)`, `* RENAME (a AS b)`, `COLUMNS('id\|amount')`, and new names right away: `SELECT a + 1 AS b, b * 2` |
| **Tables from nothing** | `VALUES`, `range`, `generate_series`, also for dates, and `unnest` |
| **Other shapes** | `PIVOT`, `UNPIVOT`, and `TABLESAMPLE` |
| **Statements** | Several in one call, with semicolons in between. Besides queries and `COPY`, there's `CREATE VIEW`, `DROP VIEW`, `DESCRIBE`, `EXPLAIN` and `EXPLAIN ANALYZE` |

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
| **Numbers** | Whole numbers with 8 to 64 bits, with and without a sign, `FLOAT`, `DOUBLE`, and `DECIMAL` with up to 38 digits |
| **Dates and times** | `DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ`, `INTERVAL`, and with nanoseconds `TIMESTAMP_NS` and `TIME_NS` |
| **Nested** | Lists such as `INTEGER[]`, `STRUCT`, `MAP`, and `JSON` |
| **Others** | `BOOLEAN` and `VARCHAR`. A length, as in `VARCHAR(10)`, is ignored |

## Functions

These are the most useful ones, and there are more.

| | |
|---|---|
| **Conditions** | `CASE`, `coalesce`, `nullif`, `if`, `greatest`, `least`, `IS DISTINCT FROM`, `TRY_CAST` |
| **Text** | `lower`, `upper`, `trim`, `lpad`, `substring`, `left`, `right`, `replace`, `split_part`, `concat_ws`, `contains`, `starts_with`, `strpos`, `length`, `levenshtein` |
| **Patterns** | `LIKE`, `ILIKE`, `SIMILAR TO`, `~`, `regexp_matches`, `regexp_extract`, `regexp_extract_all`, `regexp_replace`, `regexp_split_to_array` |
| **Hashes and encodings** | `md5`, `sha256`, `hash`, `encode` and `decode` with `base64` and `hex` |
| **Numbers** | `round`, `floor`, `ceil`, `trunc`, `abs`, `sqrt`, `power`, `exp`, `ln`, `log`, `sin` and the like, `gcd`, `width_bucket`, `&`, `\|`, `<<` and `>>` for bits, `random` |
| **Dates and times** | `now`, `extract`, `date_trunc`, `date_diff`, `time_bucket`, `last_day`, `age`, `make_date`, `AT TIME ZONE`. `strftime` and `strptime` take formats such as `'%Y-%m-%d'`, and `to_char` and `to_date` also `'YYYY-MM-DD'` |
| **Aggregates** | `count`, `sum`, `avg`, `min`, `max`, `median`, `mode`, `quantile_cont`, `percentile_cont`, `stddev`, `variance`, `corr`, `regr_slope`, `arg_max`, `first`, `last`, `bool_and`, `count_if`, `string_agg`, `array_agg`, `approx_count_distinct` |
| **Lists** | `a[1]`, `a[2:3]`, `len`, `list_contains`, `list_sort`, `list_distinct`, `list_sum`, `flatten`, `list_transform(a, x -> x * 2)`, `list_filter`, `list_reduce`, `[x * 2 FOR x IN a IF x > 1]` |
| **Structs and maps** | `{'a': 1}`, `s.a`, `struct_insert`, `map {'a': 1}`, `m['a']`, `map_keys`, `map_entries` |
| **JSON, reading** | `->`, `->>`, paths such as `'$.items[*].name'`, `json_extract`, `json_each`, `json_keys`, `json_array_length`, `jsonb_path_query`, `jsonb_to_recordset`, `JSON_TABLE` |
| **JSON, making and changing** | `to_json`, `json_object`, `json_agg`, `json_set`, `json_remove`, `json_merge_patch` |

Many names from other databases work as well, such as `nvl`, `iif`, `dateadd`, `datediff`, `charindex`, `listagg`, `group_concat` and `SELECT TOP 10`. Where databases disagree about one, [this table](sql-semantics.md#names-from-other-databases) says what it means here.

## Good to know

Most things are as in PostgreSQL or DuckDB. These could surprise you:

- **`/` always returns a float.** So `5 / 2` is 2.5, and `1 / 0` is infinity. For whole numbers, there's `//`.
- **Whole numbers and decimals that get too large are an error.** They never wrap around.
- **Nulls come last,** also with `DESC`.
- **Without `ORDER BY`, rows come in the order of the file.** With joins or many files, they can have any order.
- **Text is sorted by its bytes,** so `B` comes before `a`, and `ä` after `z`.
- **An empty field in a CSV file is null,** also `""`.
- **A value that can't be calculated or converted is an error,** but only if the result needs it. So a query can work with `LIMIT 10`, and fail without it. `TRY_CAST` returns null instead.
- **A `TIMESTAMPTZ` is shown in the time zone of your machine.** `--time-zone Europe/Warsaw` changes that.

The [notes on semantics](sql-semantics.md) say in detail where we differ from PostgreSQL, DuckDB and DataFusion.

## What doesn't work

**The limits:**

- **Only ARM64 processors:** Macs with Apple Silicon, and Linux on ARM64. It doesn't run on x86.
- **Nothing is stored between two calls.** There's no database, so there are no tables to create or change. Views are gone at the end of the call.
- **Groups, sorts, joins and the result have to fit into memory,** or the query fails. Files can be larger. A query may use half of the machine's memory, and `--query-memory 8000` sets another limit, in MB.
- **There's no interactive shell,** and it can't read data from a pipe.

**Being built or planned:**

| | |
|---|---|
| **Files** | `read_csv` and the like with options, such as another delimiter. Matching files with different columns by name (`union_by_name`). Files from `https://` |
| **Larger than memory** | Using the disk for groups, sorts and joins, as an option |
| **Exploring data** | `SUMMARIZE`, `USING SAMPLE`, and the best few for each group with `max(x, 3)` |
| **Syntax** | `LIKE ANY`, `GLOB`, `FETCH FIRST 3 ROWS WITH TIES`, `POSITIONAL JOIN`, `try(...)` |
| **Aggregates** | `histogram`, `skewness`, `kurtosis`, `approx_top_k`, and `median` and `count(DISTINCT x)` over a sliding window |
| **Temporary tables** | `CREATE TEMP TABLE ... AS`, for results that several statements of a call use |
| **Types** | `HUGEINT`, and arrays with a fixed length, such as `FLOAT[768]` for embeddings |
| **Other sources** | Tables in PostgreSQL, and files in the Vortex format |

**Not planned:**

- `INSERT`, `UPDATE`, `DELETE` and `MERGE`
- Sorting and comparing text by the rules of a language (`COLLATE`)
- The types `BLOB`, `BIT` and `UNION`. Bytes in Parquet files are read as text
- `MATCH_RECOGNIZE`, full-text search, geographic functions, XML, and Excel files
- `SEARCH`, `CYCLE` and `USING KEY` for recursions
- `TIME` with a time zone

**Also missing,** without a plan so far:

- Parquet files with LZ4 or Brotli
- The types `ENUM` and `UUID`. `uuid()` returns text. In Parquet files, columns with an `ENUM` are read as text, and those with UUIDs can't be read
- `format` and `printf`, `make_interval`, `json_structure` and `json_tree`
- Macros, `SET`, and parameters such as `$1`

If a query needs something that isn't supported, you get an error that says what it is.

The [current status](current_status.md) says what we're working on right now. How fast asmsql is, is in the [benchmarks](benchmarks.md).
