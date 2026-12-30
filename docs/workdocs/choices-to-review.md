# Choices to review

**Goal:** Kuba is mostly hands-off while steps 2 to 13 of the [action plan](../current_status.md) are built. This lists what Claude chose in the meantime, where Kuba would normally have been asked. Each entry says what was chosen, why, and what else was possible.

What Kuba decides moves to [clarifications.md](../clarifications.md), and what Kuba has seen and is fine with, to the [last section](../clarifications.md#choices-that-kuba-doesnt-oppose) there, as a short line. This file is deleted at the end.

## New

- **`time_bucket(INTERVAL '6 hours', t, 'Europe/Warsaw')` starts at 00:00 and 06:00, also in summer.** In DuckDB, it's 01:00 and 07:00 in summer, because it counts the hours from a day in winter. Without a zone, buckets start in UTC, as in the others, and so does a start that's given, such as `time_bucket(INTERVAL '1 day', t, <start>)`.
- **For steps back in time, days come before hours.** So in a series with `INTERVAL '-1 day -7 hours'` and a time zone, the day is subtracted first, as in PostgreSQL. DuckDB subtracts the hours first.
- **A list of days with a time zone that depends on the row is an error,** such as `SELECT range(m, m + INTERVAL '2 days', INTERVAL '1 day')`. In `FROM` and `unnest`, it works.
- **The sum of differences between timestamps is a single number,** so two times 1 day and 15 hours are `3 days 06:00:00`. PostgreSQL adds days and hours separately, and returns `2 days 30:00:00`. Both are equally long, and DuckDB can't sum intervals. That keeps such sums as fast as those of numbers.
- **Joins with two inequalities got slower if nearly all pairs match:** 414 instead of 234 ms of CPU time for 250M pairs, where DuckDB takes 2,387. All others that we measured got faster, by 1.5 to 640 times. Avoiding this would cost all of them something.
- **They also take more memory while the table is built:** 695 instead of 570 MB for 5M sessions.
- **Calculating with unsigned numbers never fails below 0:** `1::UINTEGER - 2::UINTEGER` is -1, and `~5::UINTEGER` is -6. In DuckDB, the first one is an error, and in DataFusion 4294967295. Calculations with a `UBIGINT` give a `DECIMAL(20, 0)`.
- **Next to a constant, a `SMALLINT` becomes an `INTEGER`,** as in PostgreSQL. So `32767::SMALLINT + 1` is 32768. In DuckDB, it's an error, and in DataFusion a `BIGINT`. Two `SMALLINT` are a `SMALLINT`, and it's an error if the result doesn't fit.
- **`1 << 31` is 2147483648,** because `<<` always returns a `BIGINT`. Bits that get lost are an error. PostgreSQL wraps around.
- **`-8 >> 100` is -1,** as when dividing by two again and again and rounding down. The others return -8 or 0.
- **`&`, `|`, `<<` and `>>` have the same priority,** as in PostgreSQL and DuckDB. So `1 | 2 & 4` is 0. In DataFusion, `&` comes first, and it's 1.
- **A query whose decimals don't fit in 64 bits may run a second time.** If the statistics say that a sum can get that large, it has 128 bits from the start, as in TPC-H Q1. But a join can return more rows than expected, and then it only shows at the end. That's rare, and such a query takes about twice as long.
- **A product of two decimals has up to 38 digits,** as in PostgreSQL. In DuckDB, a `DECIMAL(16, 2)` times itself fails if it needs more than 18.
- **Constants with more than 38 digits become floats.** DuckDB does the same if they have a point, and PostgreSQL keeps all digits.
- **A float keeps its exact value as a decimal,** so 1e30 becomes 1000000000000000019884624838656, as in DuckDB and DataFusion. In PostgreSQL, it's 10^30.
- **In a `UNION` of `DECIMAL(38, 4)` and `DECIMAL(38, 0)`, the digits after the point stay,** as in PostgreSQL and DataFusion. DuckDB rounds them away.
- **Averages of intervals are exact.** PostgreSQL also rounds the days that are left of a month, so its averages can be a few hundredths of a second off.
- **If a group has several equal intervals, such as 24 hours and 1 day,** any of them can be shown. The others show the first one.
- **Intervals above 292,000 years are an error,** such as `INTERVAL '100000000 months'`. All three others can do that, so by your rule we should as well. It comes with the search for such differences after step 11, unless you want it earlier.
- **A few things don't work yet for intervals with several parts,** such as `1 month 2 hours`: `mode`, `sum(DISTINCT ...)`, `array_agg(DISTINCT ...)`, comparing lists of them, and `UNION` without `ALL` in a recursion. They're clear errors.
- **An `ASOF JOIN` by null has no matches,** instead of being an error.
- **`GROUP BY` with a `LIMIT` and no order returns the groups with the smallest keys,** and they come sorted. That's up to a limit of 10,000, and if one of the keys is a number, a date or the like. Otherwise, it's any groups, as before.
- **A sum that's too large in a group outside of the `LIMIT` may be an error or not,** depending on whether its rows were skipped.
- **Texts are compared byte by byte in an `ASOF JOIN` as well,** so `9:00` comes after `10:00`. By JSON, a list or a very large decimal, such a join is an error.
- **Casting a `TIME_NS` to `TIME` cuts the last digits off,** as for our timestamps. DuckDB rounds.
- **A date or timestamp plus a `TIME_NS` is a `TIMESTAMP_NS`,** so it's an error before 1677 and after 2262. The difference of two `TIME_NS` only has microseconds, because it's an interval.
- **`JSONB` is another name for `JSON`,** and stays as it's written. So keys keep their order, and `'1'::jsonb = '1.0'::jsonb` is false. In PostgreSQL, it's true, and keys are sorted.
- **`||` of two values in JSON** is going to merge them, as in PostgreSQL. DuckDB puts the texts together, which isn't JSON anymore, and that's what we did so far. (An error until it's built)
- **`json_extract(j, '/a/0')` takes `/a/0` as a path,** as in DuckDB, but `j->'/a/0'` as a key, as in PostgreSQL.
- **`json_each` of a number is an error,** as in PostgreSQL. DuckDB returns a row without a key.
- **`NaN` and infinity become `null` in JSON,** as in DataFusion and in JavaScript. DuckDB writes `NaN`, which others can't read.
- **`COPY` to a file whose ending says nothing, such as `.abc`, is an error,** unless there's a `FORMAT`. DuckDB writes CSV. `.tsv` gets tabs, where DuckDB writes commas.
- **A file isn't forced to the disk before it gets its name.** So it's always complete for other programs, but after a power failure, it could be broken. Waiting for the disk would make small files much slower.
- **An empty text in CSV is `""`, and null is nothing,** as in PostgreSQL and DuckDB. If we read that again, [both are null](../clarifications.md#json-and-csv).
- **In JSON files, line breaks within a value of the type `JSON` become spaces,** because each row has to stay on one line.
- **If a column of texts has bytes that aren't valid UTF-8, a Parquet file declares all of it as bytes.** Otherwise, others couldn't read the file. DuckDB then shows it as `BLOB`.
- **Intervals in Parquet files are cut to milliseconds,** because the format has nothing smaller, and negative ones are an error. Both are as in DuckDB. When reading, one that's longer than about 292,000 years is an error, as in our calculations. DuckDB can read these.

- **The order of a sorted subquery also counts for aggregates over it,** as in PostgreSQL and DuckDB. So `array_agg(x) FROM (SELECT x FROM t ORDER BY y)` goes by `y`. Before, it silently went by the order of the table.
- **`json || '{"b": 1}'` merges two objects, as in PostgreSQL,** if the constant is an object or an array. Any other text is put after it as text, as in DuckDB.
- **Nothing changes, instead of an error,** if `jsonb_insert` finds that a key is there already, or if a path has a name such as `x` for an array. That's as in DuckDB, and PostgreSQL fails.
- **`json_merge_patch` follows the standard (RFC 7396),** also where DuckDB 2.0.1 has a bug.
- **`$.a.b` where `a` is an array** is null, as in DuckDB. Only within a condition, it finds the values of all items, as in PostgreSQL.
- **`COPY` with `PARTITION_BY` into a folder that isn't empty is an error,** unless there's `OVERWRITE_OR_IGNORE`. Then files with the same names are replaced, and all others stay. That's as in DuckDB, and so are the names, such as `a=__HIVE_DEFAULT_PARTITION__` for null.
- **All columns in `PARTITION_BY` is an error,** because the files would have no columns. DuckDB does the same.
- **`GROUP BY k LIMIT 100` without an order can fail,** if one of the groups that we pick can't be calculated, such as a sum that's too large. 100 other groups may have worked. As it's written, all groups are calculated first, and then it fails as well, so no optimization makes it worse.
- **`median`, `quantile_cont` and `percentile_cont` of a `UBIGINT` are floats,** like for all other whole numbers. The approximate ones return one of the values.
- **Our gzip files are about 19% larger than DuckDB's,** but all threads compress, for a tenth of the CPU time. There are no levels, so `COMPRESSION_LEVEL` is an error. If the size matters, zstd is better at both.
- **Parquet files are compressed with Snappy by default,** as in DuckDB. `COMPRESSION zstd` makes them about a quarter smaller. gzip isn't an option there.
- **Folders such as `year=2024/month=5/` become columns, after those of the files, and in the order of the path,** as in DataFusion and Spark. DuckDB and ClickHouse sort them by name. `--no-folders` turns that off.
- **They are whole numbers or dates if all values fit, and otherwise text.** So with `month=1` and `month=02`, it's text, because the 0 would be lost.
- **If the files have a column with the same name, the folder's value wins,** in the place of that column, as in DuckDB.
- **If not all files have the same folders,** none of them becomes a column, as in DuckDB.
- **`k=NULL` is the text `NULL`,** as in DataFusion and ClickHouse. DuckDB reads it as null. What `COPY` writes for null is `__HIVE_DEFAULT_PARTITION__`, and that's null when it's read.
- **Special characters in the name of such a column stay as they are,** so `a%20b=1` is a column called `a%20b`, as in the other three. In values, they're decoded.
- **Nulls in lists follow DuckDB:** `list_distinct` leaves them out, and `list_sort` puts them last, also with `'DESC'`.
- **`list_intersect(NULL, a)` and `list_resize(a, NULL)` are null.** In DuckDB, they're an empty list.
- **`list_median` of decimals is a float,** like our `median`. In DuckDB, it's a decimal.
- **`SIMILAR TO` is the one of standard SQL,** as in PostgreSQL and DataFusion. In DuckDB, it's a regular expression, where `%` stands for itself.
- **`chr(0)` is an error,** and so is `overlay` with a start below 1, as in PostgreSQL. DuckDB returns something for both.
- **`COPY` writes Parquet files that all programs can read by default,** as DuckDB does. With `PARQUET_VERSION v2`, they are about a fifth smaller with Snappy, but many other programs can't read the encodings for that.
- **Casting JSON to a struct makes a missing field null.** In DuckDB 2.0.1, it's an error.
- **Rows without names,** such as `row(1, 'a')`, get the fields `element1`, `element2` and so on in files and in `r.*`, as in DuckDB.
- **If a single field of a struct can't be read,** or differs between files, only that field and the struct as a whole can't be used.
- **Parquet files always get Bloom filters where they pay off,** without an option: for texts and whole numbers whose column is at least 16 times as large as the filter. DuckDB also writes them by default, but has an option to turn them off.
- **`sin('inf')`, `asin(2)` and `acosh(0.5)` are errors,** as in PostgreSQL, and like the root of -1. The others return `NaN`.
- **Angles from 2^45 on are calculated by Rust,** and not by generated code. Nobody has such angles on purpose, and otherwise all others would get slower.
- **`gcd` and `lcm` always return a `BIGINT`,** and `factorial` a decimal with up to 38 digits, so it's an error from 34 on, as in DuckDB.
- **`regexp_count('aaa', 'a*')` is 1,** as in DataFusion. PostgreSQL says 2, because it also counts the empty text at the end.
- **`encode(x, 'base64')` has `=` at the end and no line breaks.** PostgreSQL breaks lines after 76 characters, and DataFusion leaves out the `=`. `decode` returns text, because we have no type for bytes.
- **`version()` returns `sqlasm 0.1.0`.**
- **The first bytes of a CSV or JSON file decide how it's compressed,** and not only its name. So an `x.csv.gz` that isn't compressed works, and so does gzip in a file called `x.csv`. DuckDB, DataFusion and ClickHouse fail for both.
- **Zeros after the end of a gzip file are ignored,** as `gzip` itself does. A wrong checksum is an error, which DuckDB doesn't notice.
- **With a `LIMIT`, a compressed file that's cut off is only an error** if the query gets that far.
- **`unnest(items)` over a list of structs returns one column with the struct,** as in DuckDB. `unnest(items, recursive := true)` returns one for each field.
- **Errors for now:** `array_agg(DISTINCT s ORDER BY ...)` of structs, and `list_reduce` with a struct as its result.
- **`COPY` with `PARTITION_BY` to S3 keeps small files in memory until the end,** up to 8 MB for each, so that none of them appears before the query is done. With thousands of them, it can reach its memory limit and fail.
- **If something fails while the files of a folder appear on S3,** some of them may be there already. S3 can't make several files appear at once.
- **`OVERWRITE_OR_IGNORE` works on S3 as on a disk.** DuckDB says that it doesn't support that there.
- **If the process is killed during an upload, parts of it stay on S3** and cost money, although nobody sees them. A rule for the bucket can remove them, which [writing files](../architecture/writing-files.md) describes.
- **`TABLESAMPLE` has two meanings,** because the others don't agree: after `BERNOULLI` and `SYSTEM`, a number is a percentage, as in PostgreSQL. `10%`, `10 ROWS` and a plain `10` mean the same as in DuckDB. `SYSTEM` looks at each row, and not at whole pages.
- **`uuid()` and `gen_random_uuid()` return text,** because we have no type for UUIDs.
- **After `setseed(0.5)`, `random()` returns the same numbers with any number of threads,** for the rows of tables, and for joins and groups of these. In DuckDB, that changes from run to run with 8 threads.
- **`SELECT random() ... ORDER BY random()` is sorted by the number that's shown,** as in PostgreSQL and DuckDB.
- **Bloom filters and dictionaries of Parquet files are only asked for up to 100 values,** and no longer if they don't rule out at least one of the first 16 row groups. On S3, a filter is only read if the row group needs at least 1 MB. That number is a guess, because we can't measure real S3 here.
- **A JSON file that's one large array may only have objects in it.** Numbers, lists and `null` are an error. DuckDB makes a row of nulls for `null`, and a column called `json` for the others.
- **Several arrays after each other in a file** give the objects of all of them. DuckDB makes a row of each array, and ClickHouse fails.
- **`{"data": [...]}` is a single row,** as in DuckDB, so it needs `unnest`. It can't be larger than 4 GB.
- **`x = '1.5'` with a whole number is the same as `x = 1.5`,** so it's never true. PostgreSQL and DataFusion return an error, and DuckDB rounds it to 2.
- **`ORDER BY 'name'` and `ORDER BY NULL` are errors,** as in PostgreSQL and DuckDB, because somebody who writes that probably means a column.
- **`WITH q AS MATERIALIZED` and `NOT MATERIALIZED` are accepted, but ignored.** We still decide ourselves what's stored.
- **In `WITH RECURSIVE`, `SELECT 1::SMALLINT UNION ALL SELECT n + 1 ...` becomes an `INTEGER`.** In PostgreSQL, that's an error.
- **`unnest(m)` of a map is an error,** as in DuckDB and DataFusion. `unnest(map_entries(m))` works.
- **If a file has the same key twice in a map, `m[k]` is the first value,** as in DuckDB and DataFusion. Making such a map in a query is an error.
- **`TRY_CAST` to a map is null as a whole** if one of its keys can't be converted.
- **The page index of a Parquet file is only used for a row group if it rules out at least an eighth of its rows.** If its places don't fit the pages, it's ignored without a message, and the column is read as a whole. `--without 'reading page indexes'` turns it off.
- **`'5'::INTERVAL` is 5 seconds,** as in PostgreSQL and DuckDB. In DataFusion, it's 5 months.
- **If a CSV or JSON file has several broken lines, the error is about the first one,** whichever thread finds one first.
- **The flag for spilling to disk takes a folder,** as in `sqlasm --spill /mnt/fast "..."`, and has no default, because `/tmp` is in memory on many Linux systems. There's no limit for how much of the disk it takes. The [design](spilling.md) is written, and being built.
- **Threads that have nothing to do help with the row groups of others,** even if that takes more CPU time in total. In ClickBench, that's up to a third more for a single query, which then takes half as long, and 1.3% for all of them.
- **Sums of floats over a single row group can now differ in the last digits** between two runs, as for all other files.
- **`generate_series` in `SELECT` makes rows, as in PostgreSQL.** Before, it was a list there, as in DuckDB, which you had seen. But queries for PostgreSQL that make a row for each day are far more common. `range` still returns a list.
- **The columns of a `PIVOT` are in the order of their values,** so 2 comes before 10. DuckDB sorts them as texts. There can be at most 2,000.
- **`substring(x FROM '2')` is a pattern,** as in PostgreSQL, because the 2 is in quotes.
- **68 names of functions from other databases work,** such as `nvl`, `iif`, `listagg` and `dateadd`, and so do `SELECT TOP 10` and `LIMIT 5, 10`. None of the three others has all of them. Where a name means different things, we take the one that most people know, and [the note on semantics](../sql-semantics.md) has a table:
  - `group_concat(a, b)` has `b` between the values, as in SQLite and DuckDB. MySQL joins both.
  - `listagg(a)` has nothing between the values, as in Oracle, Snowflake and Redshift. DuckDB has a comma.
  - `date_format` takes MySQL's formats. Those of Spark, such as `yyyy-MM`, are an error.
- **A view that's called `"orders.parquet"` comes before a file with this name, also without quotes.** In DuckDB, `FROM orders.parquet` is the file then, and `FROM 'orders.parquet'` the view.
- **`'20240131'::DATE` works,** as in PostgreSQL and DataFusion. In DuckDB, it's an error.
- **Rows of many files on S3 come in the order in which the files arrive,** so without an `ORDER BY`, it can change from run to run. Before, it was the order of the names, but that was never promised.
- **If the first file has a `SMALLINT` and a later one an `INTEGER`,** the column is a `SMALLINT`, and larger values are an error, as in DuckDB. Before, it became an `INTEGER`.
- **If a query with a `LIMIT` finds nothing in the first files on S3, it asks for all others at once.** For a rare row among 10,000 files, that takes about half the time, 143 instead of 301 ms on a fake server. But it needs more requests, about 5,200 instead of 500, which cost $0.002.
- **With `read_csv(..., nullstr = 'NA')`, empty values are null as well,** because you decided that they always are. In DuckDB and with PostgreSQL's `COPY`, they're empty texts then.
- **What comes out of a pipe or `/dev/stdin` is read into memory as a whole,** so that a query can use it twice. More than the memory limit of a query is an error.
- **With `union_by_name`, types that have nothing in common become text,** such as a number and a date. DuckDB picks one of them, and then fails at the first value that doesn't fit.
- **With `union_by_name`, `BIGINT` and `DECIMAL(10, 2)` become `DECIMAL(18, 2)`,** so an integer with more than 16 digits is an error there. In DuckDB, it's `DECIMAL(21, 2)`.
- **UUIDs in Parquet files are texts with small letters,** because there's no type for them. So `id = 'ABCD...'` with capital letters finds nothing, and in DuckDB and PostgreSQL it does.

## Waiting for Kuba

Nothing yet.
