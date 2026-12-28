## Clarifications

Kuba's decisions, on top of [idea.md](idea.md). Where the two disagree, this file wins. Only what Kuba said or explicitly agreed to belongs here, and all of it does.

Circumstances may change, so it's ok to challenge an old decision from here and bring it up to Kuba again.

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

## Planning and running queries

- The optimizer is rule-based. E-graphs are deferred.
- Queries are planned again while they run, from exact numbers and measured performance. Planning should take a reasonable time compared with the query. It's ok to take more time, if it's a good tradeoff.
- Choices that depend on the data can be made while a query runs, from what's measured. For example, in which order filters run.
- How many rows there can be at most, and how many we expect, are two separate things.
- Only the fields that a query uses are read, in every source. The optimizer has to make sure of that for all queries.
- A `LIMIT` stops the work below it.
- One call of `sqlasm` can have several statements, such as `CREATE VIEW ...; SELECT ...`. Views only exist within that call, and nothing is stored between calls.
- Later, there may be sources such as a remote PostgreSQL. So decisions must not assume that reading a table again is cheap, or returns the same. If such a table is too large to read, looking up single rows should be possible.
- Groups, sorts and joins have to fit in memory for now, or the query fails. Spilling to disk comes later, behind a flag that's off by default.
- The memory that reading a Parquet file takes counts towards the limit of a query.
- It's fine if the process keeps freed memory for the next query.

## What SQL means

Where SQL leaves room, we check PostgreSQL, DuckDB and DataFusion. PostgreSQL is the gold standard. If all agree, that's a good reason to do the same. If not, we pick the more reasonable one, or something of our own. More details are in the [note on semantics](sql-semantics.md).

### Numbers

- A sum of integers that doesn't fit in 64 bits is an error. Only the final total counts, not the partial sums on the way. A running sum in a window fails at the row where it doesn't fit.
- Other calculations with integers and decimals that overflow are errors, too.
- `/` always returns a float. So `5 / 2` is 2.5, and `1 / 0` is infinity. For whole numbers, there's `//`.
- `avg` returns a float, also for decimals. `1.5` is a decimal.
- Sums of floats may differ in the last digits between two runs.
- `NaN` behaves as in DuckDB and DataFusion for now, also when row groups are skipped.
- Math without a real result, such as the root of -1, is an error.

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
- `WITH RECURSIVE` follows PostgreSQL: aggregates over the recursion, and having it on the inner side of an outer join, are errors in the second part, and so is another type there. But its name can be used twice. `SEARCH`, `CYCLE` and `USING KEY` are left out.
- A recursion that certainly never ends is an error right away, as long as there are no false positives.

### Windows

- All ranking functions, sliding frames with `ROWS`, `RANGE` and `GROUPS`, `QUALIFY` and named windows are supported.
- If several rows have the same key, `row_number()` goes by their place in the file, unless that costs more than about 10%.

### Text and dates

- The escape character of `LIKE` is a backslash by default.
- `\w`, `\d`, `\s` and `\b` are about Unicode. Everything else follows RE2, including the `\p` classes. No pattern is rejected because it could take long.
- A group of a regular expression that matched nothing is an empty string. Asking for one that the pattern doesn't have is an error.
- `substring` with a negative start counts from the end, as in DuckDB.
- `string_agg` also takes numbers. A missing separator is an error.
- Timestamps with nanoseconds have a type of their own, `TIMESTAMP_NS`, and aren't cut.
- Whole numbers can be cast to dates.
- Timestamps with a time zone are shown in the time zone of the machine.
- Intervals keep what they were written with, as in PostgreSQL, DuckDB and DataFusion: `INTERVAL '26 hours'` is 26 hours, and not a day and 2 hours. So `extract(hour ...)` of it is 26.

### Lists

- `a[-1]` is the last value. `array_length(a, 1)` is the same as `array_length(a)`, which is 0 for an empty list.
- They're printed like in DuckDB, as `[b, NULL, a]`, and stored as one gapless block of memory.
- Lists in Parquet files are supported. `STRUCT` and `MAP` can wait.

### JSON

- Nested JSON always has the type `JSON`, and so do fields with several types. Nested objects don't get types for their fields. Whole numbers together with other numbers are floats.
- Comparing JSON with a number, a boolean, a date or a timestamp means the same as casting it first, so it fails for other values.
- Comparing it with text reads the text as JSON. For comparing with text, there's `->>`.
- Two JSON values are compared by how they're written, so 10 is smaller than 9.
- `->` and `->>` come before all other operators, also before `::`.

## Files

### Writing files

- If the file of a `COPY TO` already exists, it's replaced, but only once the new one is complete. So a query that fails doesn't destroy the old one.

### Parquet

- Files can come from somebody that nobody trusts. A bad file may return wrong results or crash the query, though a clear error is better. But it must never make us read or write memory that isn't ours, or run foreign code.
- That may cost up to 10% of the speed, but should cost much less. There's no option to turn it off. Files that another program changes while we read them are left out.
- Byte columns that a file doesn't label as text are read as text anyway.

### JSON and CSV

- JSON files have one object in each line. Others are an error for now.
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
