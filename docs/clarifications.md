## Clarifications

Kuba's decisions, on top of [idea.md](idea.md). Where the two disagree, this file wins. Only what Kuba said or explicitly agreed to belongs here, and all of it does.

Circumstances may change, so it's ok to challenge an old decision from here and bring it up to Kuba again.

The last section is different: it has [choices that Kuba doesn't oppose](#choices-that-kuba-doesnt-oppose).

## Goals

- The engine should be fast on general and diverse workloads. Benchmarks such as ClickBench and TPC-H are only indicators, and we must not overfit to any of them.
- An optimization needs a pattern that's common in the real world. If it has one, it can be worth it even if something else gets slightly slower.
- It's an analytical tool. Transactional workloads aren't a focus, and a query of 1 ms may take 2 if longer ones get noticeably faster.
- That something is a lot of work to build is no argument against it, because the project is agent-first.

## Target

- ARM64 only for the foreseeable future. The Apple M4 with macOS is the primary target, and Linux on AWS Graviton5 is the second one.
- If amd64 comes later, it gets its own lowering. Duplicated work there is fine, and we'll use equivalence tests between the two.

## Code generation

- We emit ARM64 instructions directly, through a thin IR that's just ARM64 with virtual registers. That allows exotic instructions and optimizations that a compiler wouldn't find.
- A pipeline is one loop by default. It's split into several loops over a small batch where that pays off, such as after selective filters, and before looking up in large hash tables.
- Generated code never waits. Rust does the scheduling and the IO around it.
- Functions in queries, including complicated ones, become optimized code of our own, inlined where they're used. We don't call library functions for them, and don't derive code from C.
- Patterns also get generated code, which is cached. For patterns that are calculated, that may only be worth it if one repeats.
- Generated code works right on the raw Parquet buffers, with their types and encodings. We don't want a type-generic Rust reader that hands decoded arrays to it.

## Extensions

- Extensions are Rust crates that are compiled into the binary, as in Caddy. Whoever wants others makes a build of their own, or embeds the engine together with them.
- They can do everything that our own sources can, including generated code. So our own sources use the same interface.
- There are two kinds. A **source** gives tables, and knows what it can do itself, such as filtering or looking up keys. A **file format** only says how to read and write one file. S3, folders, many files and compression come from the engine. Parquet, CSV and JSON are file formats like any other.
- The first two are PostgreSQL and the file format Vortex, with a reader of our own. Both are in the normal binary, and a few more can follow.
- Nothing is promised about the interface for now. An extension may need changes for a new version.
- PostgreSQL is attached with `ATTACH 'postgres://...' AS pg`, and its tables are `pg.public.orders`. A function in `FROM` sends a whole query there. Only reading is needed at first.
- What should always be attached is in `~/.config/asmsql/init.sql`, as SQL that runs before each call. A connection is only opened once a query needs it.
- Functions for single values can come from extensions later.

## Planning and running queries

- The optimizer is rule-based. E-graphs are deferred.
- Queries are planned again while they run, from exact numbers and measured performance. Planning should take a reasonable time compared with the query. It's ok to take more time, if it's a good tradeoff.
- Choices that depend on the data can be made while a query runs, from what's measured. For example, in which order filters run.
- How many rows there can be at most, and how many we expect, are two separate things.
- Only the fields that a query uses are read, in every source. The optimizer has to make sure of that for all queries.
- A `LIMIT` stops the work below it.
- One call of `asmsql` can have several statements, such as `CREATE VIEW ...; SELECT ...`. Views only exist within that call, and nothing is stored between calls, except how a PostgreSQL server lets us in: which address answers, whether it encrypts, and which way of logging in it wants. Never a password or a key, and the URL alone says how safe a connection has to be.
- In the interactive mode, `CREATE TABLE` without `TEMP` makes a temporary table. In a single call, it stays an error.
- Later, there may be sources such as a remote PostgreSQL. So decisions must not assume that reading a table again is cheap, or returns the same. If such a table is too large to read, looking up single rows should be possible.
- Groups, sorts and joins have to fit in memory for now, or the query fails. Spilling to disk is behind a flag that's off by default, and can have a limit for how much of the disk it takes.
- The memory that reading a Parquet file takes counts towards the limit of a query.
- It's fine if the process keeps freed memory for the next query.

## What SQL means

Where SQL leaves room, we check PostgreSQL, DuckDB and DataFusion. PostgreSQL is the gold standard. If all three agree, we do the same. If not, we pick the more reasonable one, or something of our own. More details are in the [note on semantics](sql-semantics.md).

Not planned for now: `INSERT` and `UPDATE`, `COLLATE`, the types `BIT` and `UNION`, `MATCH_RECOGNIZE`, full-text search, geographic functions, XML and Excel files.

### Numbers

- A sum of integers that doesn't fit in 64 bits is an error. Only the final total counts, not the partial sums on the way. A running sum in a window fails at the row where it doesn't fit.
- Other calculations with integers and decimals that overflow are errors, too.
- `/` always returns a float. So `5 / 2` is 2.5, and `1 / 0` is infinity. For whole numbers, there's `//`.
- `avg` returns a float, also for decimals. `1.5` is a decimal.
- Sums of floats may differ in the last digits between two runs.
- `NaN` behaves as in DuckDB and DataFusion for now, also when row groups are skipped.
- Math without a real result, such as the root of -1, is an error.
- `floor` and `ceil` of a whole number are floats, as in the others.
- A quantile goes by the fraction as it's written, so `percentile_disc(0.07)` of 1 to 100 is 7.
- `SMALLINT`, `TINYINT` and the small unsigned types are types of their own, as in the others. If all three others return a `SMALLINT` for a calculation, so do we, and it's an error if the result doesn't fit.
- Constants are keys in `GROUP BY ALL`. So `SELECT 5, sum(x) ... GROUP BY ALL` over an empty table returns no rows.

### Errors

- Errors may disappear because of an optimization, for example in a row, group or column that the result doesn't need. So it can depend on the plan whether a query fails. That leaves the optimizer its freedom.
- An error in a row that `OFFSET` skips is fine: these rows are calculated, and then left out. It's also fine if there's none.
- A cast or calculation that fails in the key of a join is an error, and doesn't just mean that there's no match. But that's only for rows that we get to anyway. For no match, there's `TRY_CAST`.

### Order of rows

- Without `ORDER BY`, rows come in the order of the file or table, also with a filter or a `LIMIT`. Across several files or objects, no order is promised.
- Joins promise no order without `ORDER BY`, also within a recursion, where it can change between runs.
- If a subquery in `FROM` has an `ORDER BY`, its order stays, as long as the query around it only filters and calculates.
- Nulls come last, also with `DESC`.
- If an alias is all there is in `ORDER BY`, it's the alias. In a larger expression, a name is the column.
- `string_agg(DISTINCT x, ', ')` without an order returns the texts in the order in which they first come. `array_agg(DISTINCT x)` returns its values in any order.

### Subqueries and recursion

- Subqueries always become joins or constants, and never run once per row.
- Everything that DuckDB can do with them should work, to any depth, also in expressions, and also if they're only connected by an inequality.
- What happens with an error that no row of the outer query needs is up to whatever is fastest.
- If two columns of a subquery have the same name, using it is an error, as in PostgreSQL and DataFusion. A `*` still returns both.
- `WITH RECURSIVE` follows PostgreSQL: aggregates over the recursion, and having it on the inner side of an outer join, are errors in the second part, and so is another type there. But its name can be used twice. `SEARCH`, `CYCLE` and `USING KEY` are left out.
- A recursion that certainly never ends is an error right away, as long as there are no false positives.

### Windows

- All ranking functions, sliding frames with `ROWS`, `RANGE` and `GROUPS`, `QUALIFY` and named windows are supported.
- If several rows have the same key, we don't promise in which order `row_number()` numbers them, nor which one it is for `mode`, `arg_max`, `arg_min` or an `ASOF JOIN`.
- `ASOF JOIN ... ON` leaves out rows without a match, as in DuckDB, and `ASOF LEFT JOIN` keeps them. With `MATCH_CONDITION`, they always stay, as in Snowflake and DataFusion.

### Text and dates

- The escape character of `LIKE` is a backslash by default.
- `\w`, `\d`, `\s` and `\b` are about Unicode. Everything else follows RE2, including the `\p` classes. No pattern is rejected because it could take long.
- A group of a regular expression that matched nothing is an empty string. Asking for one that the pattern doesn't have is an error.
- `substring` with a negative start counts from the end, as in DuckDB.
- `string_agg` also takes numbers. A missing separator is an error.
- Bytes have a type of their own, `BLOB`: for `bytea` in PostgreSQL, `binary` in Vortex, and bytes with a fixed length in Parquet. It's stored like a text, but only functions that make sense for bytes take it, such as `length` and `hex`.
- Timestamps with nanoseconds have a type of their own, `TIMESTAMP_NS`, and aren't cut. The same goes for the time of a day, as `TIME_NS`.
- UUIDs get a type of their own, so that it doesn't matter whether they're written with capital letters.
- Whole numbers can be cast to dates.
- Dates and timestamps can be infinite, as in PostgreSQL and DuckDB, such as `valid_to = 'infinity'`. That also goes for those in Parquet files.
- Timestamps with a time zone are shown in the time zone of the machine.
- Intervals keep what they were written with, as in PostgreSQL, DuckDB and DataFusion: `INTERVAL '26 hours'` is 26 hours, and not a day and 2 hours. So `extract(hour ...)` of it is 26.
- Intervals can have up to 178 million years, as in PostgreSQL, DuckDB and DataFusion.
- `date_diff('week', a, b)` counts how often seven days are over between the two dates, as in DuckDB.
- Centuries start with 2001, as in PostgreSQL.
- `UTC+2` and `+02:00` are time zones two hours ahead of UTC, as in DuckDB and DataFusion, and not behind it, as in PostgreSQL. Names such as `Europe/Warsaw` work as well.
- A day in `time_bucket` starts at midnight in UTC, as in the others, unless the query says otherwise. In `date_trunc`, it starts at local midnight.
- A series of days with a time zone adds one step to the value before, as in PostgreSQL and DuckDB. So once clocks have skipped midnight, all later days start at 1:00.

### Lists

- `a[-1]` is the last value. `array_length(a, 1)` is the same as `array_length(a)`, which is 0 for an empty list.
- They're printed like in DuckDB, as `[b, NULL, a]`, and stored as one gapless block of memory.
- Lists, `STRUCT` and `MAP` are supported, also in Parquet files.
- Lambdas can be written as `lambda x: x + 1`, as in DuckDB 2.0, and as `x -> x + 1`, as in most other engines. Outside of functions that take one, `->` is about JSON.

### JSON

- Nested JSON always has the type `JSON`, and so do fields with several types. Nested objects don't get types for their fields. Whole numbers together with other numbers are floats.
- Comparing JSON with a number, a boolean, a date or a timestamp means the same as casting it first, so it fails for other values.
- Comparing it with text reads the text as JSON. For comparing with text, there's `->>`.
- Two JSON values are compared by how they're written, so 10 is smaller than 9.
- There's no type called `JSONB`, as in DuckDB, and no functions that start with `jsonb_`. In PostgreSQL, it compares values and not how they're written, so another name for `JSON` would return something else without an error.
- `->` and `->>` come before all other operators, also before `::`.

## Files

### Writing files

- If the file of a `COPY TO` already exists, it's replaced, but only once the new one is complete. So a query that fails doesn't destroy the old one.
- If it replaces a file, it waits until the new one is really on the disk. So a power failure can't destroy both.
- `NaN` and infinity are written as `null` in JSON, which has neither of them.

### Many files

- The first files say what the columns are. If a later one doesn't fit, that's an error that says what's different, as in DuckDB. The query doesn't run again in a slower way, because that would hide the change.
- `union_by_name` is the option for files with different columns: they're matched by name, missing ones are null, and types get larger where they differ.

### Parquet

- Files can come from somebody that nobody trusts. A bad file may return wrong results or crash the query, though a clear error is better. But it must never make us read or write memory that isn't ours, or run foreign code.
- That may cost up to 10% of the speed, but should cost much less. There's no option to turn it off. Files that another program changes while we read them are left out.
- Byte columns that a file doesn't label as text are read as text anyway. Those with a fixed length are a `BLOB`.

### JSON and CSV

- What comes from a pipe is only kept in memory if a query reads it more than once.
- JSON files can have one object in each line, objects over several lines, or one large array of objects.
- Column names and types come from a sample of the first rows while planning. That's 1,000 by default, and can be changed.
- The parser is generated for these types. If a later value doesn't fit, it's fine to fail or even crash with a good message, or to return anything, as long as it's safe. A number with a fraction in a column of whole numbers is rounded.
- Fields that a query doesn't use shouldn't cost anything. So a line that's broken after the last field that's needed isn't noticed. Before that, it's an error.
- Empty fields in CSV are null, also `""`.

### S3

- Many small files matter especially, such as a very large number of CSV files.

## Tests and benchmarks

- End-to-end tests against other engines give the most trust. There's a checked-in suite of queries on realistic data that's compared with DuckDB. Where we differ on purpose, the test says so.
- ClickBench runs on a part of its files. TPC-H, the Join Order Benchmark, TPC-DS and SQLStorm come on top, and so do tables in memory, without any IO.
- Of SQLStorm, only the queries in `local/sqlstorm/open` may be read, always the same tenth. This goes for every session and every agent.
- We compare with the newest DuckDB and DataFusion, both compiled for the CPU that they run on. For regular expressions we compare with RE2.
- The other engines are only measured once, and their times are stored. What DuckDB returns for the end-to-end suite is stored in `/tmp`.
- The order of the functions in the program, which makes it start faster, comes from 10 to 15 queries of our own that are a good average of what people do. It doesn't come from any benchmark.

## Choices that Kuba doesn't oppose

Claude made these, and Kuba has seen them and found that they make sense. They aren't decisions, so change them if there's a good reason, and list the new choice in the [choices to review](workdocs/choices-to-review.md).

**Errors**

- A condition that isn't needed can't fail, as in `CASE WHEN x + 1 > 5 THEN 'a' ELSE 'a' END`.
- Text that can fail is only made for the rows that are left after a `LIMIT`.
- A condition of an outer join only fails for rows that have a match.
- If several conditions of a filter can fail, they run in the order in which they're written.
- A key of a join that can't be calculated is an error, also for texts, and even if another table rules that row out.
- `concat(s || (n + 1), '!')` fails if `n + 1` is too large, also where `s` is null.
- A constant regular expression that's broken is always an error. So is a `LIKE` pattern that ends with its `ESCAPE` character.
- Expressions can be 1,000 levels deep. `AND` and `OR` don't count.
- A recursion without a condition counts as endless, and so does a series with more than 280 trillion values.

**Vectors**

- Arrays such as `FLOAT[768]` can't have nulls in them. `INTEGER[3]` and `TEXT[2]` are an error.
- Next to a `FLOAT[]`, the numbers of a constant list are `FLOAT`s, also if they're written as `1.2e-05`.

**Names and operators**

- `~` comes after `||`, and `LIKE` before `=`.
- In `SELECT a + 1 AS b, b * 2`, a column called `b` comes first, also one of the query around it. If two items have the same name from `AS`, it's the last one.
- `DISTINCT ON (a) ... ORDER BY b` works.
- Window functions without an order, such as `row_number() OVER ()`, go by the one of a subquery, also within a `PARTITION BY`.
- `0x1F` is 31.
- If any statement in one call of `asmsql` has a mistake in its syntax, none of them runs.
- `DESCRIBE` only returns the names and types of columns. `EXPLAIN` describes the plan in words and SQL.

**Aggregates**

- `count_if` of no rows is 0.
- `approx_count_distinct` is exact with groups, or below 8M rows. `approx_quantile` is exact with groups, and below 134M rows. `SUMMARIZE` is approximate for large tables.
- `quantile_cont` of decimals is a float, and a fraction below 0 is an error.
- `corr` is null if one side is always the same.

**Numbers, dates and series**

- Decimal constants become the closest float.
- Calculations with unsigned numbers can go below 0: `1::UINTEGER - 2::UINTEGER` is -1. With a `UBIGINT`, they give a `DECIMAL(20, 0)`.
- Next to a constant, a `SMALLINT` becomes an `INTEGER`.
- `<<` returns a `BIGINT`, and it's an error if bits get lost. `-8 >> 100` is -1. `&`, `|`, `<<` and `>>` have the same priority.
- Sums of decimals have 64 bits if it's certain that they fit, and otherwise 128 from the start. No query runs a second time because of a sum.
- A product of two decimals has up to 38 digits, and constants with more become floats. A float keeps its exact value as a decimal. A `UNION` of decimals keeps the digits after the point.
- Timestamps with `Z` or an offset in CSV and JSON files, and Parquet columns in UTC, have a time zone. But `'...+02'::TIMESTAMP` ignores the offset.
- An offset is an error in a CSV or JSON column that has none in the sampled rows.
- `10:20` without seconds stays text in CSV and JSON files. `'10:20+02'::TIME` is 10:20.
- A `RANGE` window over days with a time zone is an error if the zone changes its clocks.
- `strptime`, `to_date` and `to_timestamp` need texts that fit the whole format. Except for `strptime`, they take formats as in C and as in PostgreSQL, like `to_char`.
- In PostgreSQL's formats, the `T` in `DDTHH24` stands for itself.
- What's calculated from an infinite date is null, unless it's a date or a timestamp itself.
- `generate_series` over dates returns timestamps without a time zone.
- `generate_series` in `SELECT` makes rows, as in PostgreSQL, and `range` a list.
- `time_bucket(INTERVAL '6 hours', t, 'Europe/Warsaw')` starts at midnight there, also in summer. For steps back in time, days come before hours.
- A list of days with a time zone that depends on the row only works in `FROM` and `unnest`.
- A sum of differences between timestamps is a single number of hours and days. Averages of intervals are exact. If a group has several equal ones, such as 24 hours and 1 day, any of them can be shown.

**PostgreSQL**

- A `numeric` without a scale is a `DECIMAL(38, s)`, with the most digits after the point that PostgreSQL's statistics show, or 10 without statistics, and 20 in views and in `postgres_query`. A value with more of them is an error that says how to cast it.
- `NaN` in a `numeric` is an error, and so are infinite intervals, and timestamps after the year 294246.
- There are at most four connections, unless `ATTACH` says otherwise with `CONNECTIONS`. They stay open between the statements of a call, for ten seconds without any use. Connecting takes at most 30 seconds.
- `sslmode` works as in `psql`, so a server without encryption works. But a password is never sent as it is over such a network. Settings that we don't have are an error if they're in the URL.
- Texts are compared and sorted by their bytes, whatever the collation of a column says, and enums by their text.
- Rows from a server have no order without `ORDER BY`, also with a `LIMIT`.
- `postgres_query` only takes what could also be a subquery.
- Arrays that are declared with several dimensions are text.
- `pg.public.Orders` finds the table `orders`, if there's none with a capital letter.

**Vortex**

- We have a reader of our own, and only read frozen editions. Each new one is work.
- Statistics in files are trusted, as in Parquet, also for sums of whole numbers.
- `pco` is left out until somebody has such files, and so is writing Vortex files.

**Memory and speed**

- Several threads share a large gzip or zstd file, or a row group, if others have nothing to do, although that takes more CPU time and memory altogether.
- Independent parts of a statement run one after the other.
- If a query with a `LIMIT` finds nothing in the first files on S3, it asks for all others at once.
- An upload to S3 that's killed leaves parts there, which a rule for the bucket can remove.
- Reading JSON and CSV counts towards the memory limit.
- The process keeps at most 1 GB of freed memory, plus twice what the largest query has needed.
- An `ASOF JOIN` stores the left table if the right one has at least 32 times as many rows. A constant counts as its time if it has a name.
- Subqueries over lists number the different lists, and not the rows.
- Joins with two inequalities take more time if nearly all pairs match, and more memory while the table is built. In return, nearly all others are much faster.
- A subquery is also filtered by a table in a slow file, but gives up after a 20th of it if too many rows pass.
- A subquery within a name from `WITH` that's used several times is stored. A `UNION ALL` is read again for each use, up to a limit.
- `LIKE` patterns that are calculated don't get generated code of their own, even if they repeat.
