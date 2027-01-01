# Choices to review

**Goal:** Kuba is mostly hands-off while steps 2 to 13 of the [action plan](../current_status.md) are built. This lists what Claude chose in the meantime, where Kuba would normally have been asked. Each entry says what was chosen, why, and what else was possible.

What Kuba decides moves to [clarifications.md](../clarifications.md), and what Kuba has seen and is fine with, to the [last section](../clarifications.md#choices-that-kuba-doesnt-oppose) there, as a short line. This file is deleted at the end.

## New

- **Tables of something that was attached have names as in PostgreSQL:** without quotes, `shop.public.Orders` is the table `orders`. For DuckDB's own tables, it never matters how the letters are written. We haven't tried what its PostgreSQL extension does with a table called `Orders`.
- **With something attached as `shop`, `FROM shop.csv` is its table `csv`,** and `FROM 'shop.csv'` in quotes is still a file.
- **`ATTACH` takes `TYPE` and `READ_ONLY` as in DuckDB,** although nothing needs them. There's no `DETACH`, because everything ends with the last statement anyway, and the same name twice is an error.
- **Several subqueries over the same table each read it on their own,** such as `SELECT (SELECT count(*) FROM t WHERE a), (SELECT sum(x) FROM t WHERE b)`. Merging them into one with `FILTER`s would make TPC-DS Q9 and Q88 three to five times as fast, but all of TPC-DS only by 2.4%, and by 4.1% with ten times as much data. SQLStorm has hardly any of them, while a study at Microsoft found them in 43% of its customers' queries. The bar was 5%, so it's left out for now. It would be a single rule in the planner, and the [design](similar-subqueries.md) says how to tell when it pays off. Neither DuckDB nor DataFusion does it.
- **Independent parts of a statement still run one after the other,** although running them at the same time saved 7.8% in TPC-DS, and 17% in the 34 queries where it's possible. With ten times as much data, it was only 2.4%, and large groupings next to each other got slower. It would also be a lot of work, because 14 places count on a single part. The bar was set before the [trial](independent-parts.md#what-the-trial-has-shown), and two of its three numbers missed it.
- **If two columns of a subquery have the same name, it's the first one,** as in DuckDB. So `SELECT id FROM (SELECT * FROM a JOIN b ON a.id = b.a_id)` returns the `id` of `a`, without saying that `b` has one as well. That's an error in PostgreSQL and DataFusion, which would be safer, but stop queries that work in DuckDB.
- **`postgres_query('pg', 'SELECT ...')` runs once for each place in a statement,** also if the text is the same. That's as with two subqueries in PostgreSQL, where `random()` returns something else in each of them. Within a view or a name from `WITH`, it only runs once, however often a statement uses that.
- **`init.sql` only takes `ATTACH` and `CREATE VIEW`.** Everything else would cost time in each call, such as a temporary table, or print something that a script doesn't expect. A mistake in a view only shows up once a query uses it, so that a database that's gone doesn't stop all other queries.
- **`--no-init` leaves `init.sql` out,** and `$XDG_CONFIG_HOME` is used in place of `~/.config` if it's set, as in other programs. If the file has a password and others can read it, each call prints a warning with the command that changes that.
- **Bytes are written and shown as in PostgreSQL,** because the three others don't agree on anything there: `'\x00ff'::BLOB` has two bytes, and that's also how they look in the output, in CSV and in JSON. In DuckDB, `'\x00ff'` has three bytes, and `X'4142'` is shown as `AB`. DuckDB's `'\x00\xff'` works as well. There's a [table](../sql-semantics.md#bytes) with all of this.
- **`X'00ff'` is a `BLOB`,** as in DuckDB and DataFusion. In PostgreSQL, it's a `BIT`, which we don't have.
- **`b::VARCHAR` returns the digits, and `decode(b)` or `convert_from(b, 'UTF8')` the characters.** In DuckDB and DataFusion, the cast returns the characters if all bytes are ASCII.
- **`decode(x, 'base64')`, `from_base64` and `unhex` return a `BLOB` now,** as in the others. Before, it was text, so `from_base64(x) LIKE '%a%'` needs a `decode` around it.
- **`sha256` and its relatives still return digits as text,** as in DuckDB. In PostgreSQL and DataFusion, they're bytes. With those, `sha256(email) = 'ba78...'` would silently never be true.
- **A `BLOB` next to a text makes a `BLOB` of the text,** also if it's a column, as in DuckDB and DataFusion. PostgreSQL only does that for constants.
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
- **`encode(x, 'base64')` has `=` at the end and no line breaks.** PostgreSQL breaks lines after 76 characters, and DataFusion leaves out the `=`.
- **`version()` returns `asmsql 0.1.0`.**
- **A large gzip file takes more CPU time than before if several threads share it.** A query that hardly does anything takes 120 instead of 390 ms with 8 threads, but 840 instead of 590 ms of CPU time. That's only done if there are fewer than half as many large files as threads, and if the query has little to do for each row. Otherwise, it costs what it did.
- **If a gzip file has several mistakes, it can change which one the error is about.** Threads look for lines in one part while others are still checking the parts before. So a broken file can fail because of a line that isn't really there, instead of its checksum.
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
- **The flag for spilling to disk takes a folder,** as in `asmsql --spill /mnt/fast "..."`, and has no default, because `/tmp` is in memory on many Linux systems. There's no limit for how much of the disk it takes. The [design](spilling.md) is written, and being built.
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
- **`SUMMARIZE` is approximate for large tables,** as in DuckDB: the number of different values, with a usual error of 0.81%, and the quantiles, which come from a random sample. So these can change a bit from run to run.
- **`approx_quantile` without groups comes from a random sample from 134M rows on.** You had seen that it's always exact. That's still about as fast, but all values take 1 GB by then.
- **`USING SAMPLE 10%` takes each row with a chance of 10%.** DuckDB takes or leaves 2,048 rows at once, so from a small table, you get all rows or none.
- **`s NOT LIKE ANY ('a%', 'b%')` is true if one of the patterns doesn't match,** as in PostgreSQL. `NOT LIKE ALL` is for texts that match none of them.
- **`HUGEINT` is another name for `DECIMAL(38, 0)`,** so the largest ones, with 39 digits, are an error.
- **`try(...)` only works for casts, `strptime` and sums of whole numbers.** For everything else that can fail, it's an error that says so.
- **There are only `TEMP` tables.** `CREATE TABLE` without that word is an error that says why, because the table would be gone after the call. All of them count towards the memory limit of each later statement, also if it doesn't use them.
- **`format` is the one of DuckDB if there are any `{}`, and the one of PostgreSQL otherwise.** Both only take a constant that says what it looks like, and so does `printf`.
- **`ARRAY[1, NULL] @> ARRAY[NULL]` is false,** as in PostgreSQL and DataFusion, but not in DuckDB.
- **`'20240131'::DATE` works,** as in PostgreSQL and DataFusion. In DuckDB, it's an error.
- **Rows of many files on S3 come in the order in which the files arrive,** so without an `ORDER BY`, it can change from run to run. Before, it was the order of the names, but that was never promised.
- **If the first file has a `SMALLINT` and a later one an `INTEGER`,** the column is a `SMALLINT`, and larger values are an error, as in DuckDB. Before, it became an `INTEGER`.
- **If a query with a `LIMIT` finds nothing in the first files on S3, it asks for all others at once.** For a rare row among 10,000 files, that takes about half the time, 143 instead of 301 ms on a fake server. But it needs more requests, about 5,200 instead of 500, which cost $0.002.
- **With `read_csv(..., nullstr = 'NA')`, empty values are null as well,** because you decided that they always are. In DuckDB and with PostgreSQL's `COPY`, they're empty texts then.
- **What comes out of a pipe or `/dev/stdin` is read into memory as a whole,** so that a query can use it twice. More than the memory limit of a query is an error.
- **With `union_by_name`, types that have nothing in common become text,** such as a number and a date. DuckDB picks one of them, and then fails at the first value that doesn't fit.
- **With `union_by_name`, `BIGINT` and `DECIMAL(10, 2)` become `DECIMAL(18, 2)`,** so an integer with more than 16 digits is an error there. In DuckDB, it's `DECIMAL(21, 2)`.
- **UUIDs in Parquet files are texts with small letters,** because there's no type for them. So `id = 'ABCD...'` with capital letters finds nothing, and in DuckDB and PostgreSQL it does.
- **`http://` works as well as `https://`,** as in DuckDB. But if a server with `https://` says that the file is at an address with `http://`, that's an error.
- **If a server can't send parts of a file, all of it is kept in memory.** More than the memory limit of a query is an error.
- **A large `.csv.zst` or `.json.zst` takes more memory than before,** 233 instead of 103 MB for 773 MB of CSV, and with `zstd -1` also 11% more CPU time. In return, it's 2.8 to 3.5 times as fast on 8 cores. The other way was to keep one thread for it.
- **`printf('%.2f', 2.675)` is 2.68,** because `2.675` is a decimal and gets rounded as one, like `round(2.675, 2)`. C and DuckDB first make a float of it, which is slightly smaller, and return 2.67.
- **If a join makes far too many pairs of rows, it stops and the query starts again in another way,** once there are 32 million pairs and what's left would take at least four times as long as everything so far. Its files are read a second time then. If there's no better way after all, up to a fifth of the time was in vain.
- **An average over a join can differ in the last digit from before,** if some tables are grouped before that. It's still calculated from the exact sum and count.

- **What's calculated from an infinite date is null, unless it's a date or a timestamp itself.** So `valid_to - valid_from` is null for something that hasn't ended yet, and so is `extract(year FROM valid_to)`. In PostgreSQL, the first one is an error for dates and an infinite interval for timestamps, and the second one is `Infinity`. DuckDB returns a number without any meaning for two dates, and an error for two timestamps. If both timestamps are infinite in the same way, it's an error in both of them.
- **`to_char` and `strftime` of an infinite date are null,** as in PostgreSQL. In DuckDB, they return `infinity`.
- **A date plus a long interval is an error from the year 294247 on,** because there are no timestamps after that. In the others, it always is one, so they have the same limit. For intervals of up to 1,000 years, nothing checks it.
- **A query with an interval above 292,000 years runs a second time from the start,** if that's only found out while it runs. Constants say it before. So it's only about intervals that are calculated, or come from a file or a text.

<a id="reading-from-postgresql"></a>
## Reading from PostgreSQL

How it works is in [tables of PostgreSQL](../architecture/postgresql.md). Queries can read tables and views with `ATTACH`, and pass on conditions, limits and groups.

- **`NaN` in a `numeric`** is an error. DuckDB returns null unless told otherwise. If PostgreSQL makes the groups, it's only an error if a `NaN` comes back, as with `sum` and `max`, but not with `count(*)`, which counts these rows. The same goes for dates that we can't show.
- **Four connections** at most, unless `ATTACH ... (CONNECTIONS 8)` says otherwise. DuckDB takes 1.5 for each core, between 4 and 32. That costs speed if most of a table is read: with 8 instead of 4, seven queries took up to 26% less time on a machine with 8 cores. With 4, we're up to 45% slower than DuckDB there, and with as many as it has, usually faster. But everybody else on the server gets less of it.
- **`sslmode` as in `psql`,** so a server without TLS works, but nobody is told that the connection isn't encrypted. Requiring it for all servers that aren't local would be safer, and break some URLs that work in `psql`.
- **Enums are ordered by their text,** not in the order in which they were made.
- **Two texts are only equal if their bytes are,** also in a column whose collation ignores capital letters, for conditions and for groups. PostgreSQL would find `Anna` for `name = 'anna'` there. Such columns are rare, and the same goes for `<` and `ORDER BY`, which always go by the bytes with us.
- **No order is promised for rows from PostgreSQL** without an `ORDER BY`, also with a `LIMIT`. PostgreSQL doesn't promise one either, and an index returns them in another order than ranges of pages. For files, it stays as it is.
- **A password is never sent as it is over a network without encryption,** and that's an error which says so. `psql` does it. It only matters for servers that ask for that, which is rare. With MD5 and SCRAM, nothing changes.
- **Connections stay open between the statements of a call,** without a transaction, and for at most ten seconds without any use. DuckDB keeps them for a minute.
- **Connecting takes 30 seconds at most,** unless `connect_timeout` says otherwise. `psql` waits as long as the system does, which can be minutes.
- **Settings that we don't have** are an error if they're in the URL or a service, such as certificates of the client. In a variable, they're ignored, unless the connection would be less safe without them, such as `PGSSLCRL`.
- **A `numeric` without a scale has 10 digits after the point if there are no statistics,** so before the first `ANALYZE`. With them, it's as you've seen: the most digits that they show. DuckDB makes it a float, where the last digits get lost silently.
- **In views and in `postgres_query`, it has 20,** because averages and divisions need up to that many there. So an average of 5.5 is shown as `5.50000000000000000000`. Casting it in the query, such as to `numeric(12, 2)`, avoids that.
- **`postgres_query` only takes what could also be a subquery.** So `SHOW` and `EXPLAIN` are errors. DuckDB has the same limit.
- **Arrays that are declared with several dimensions** are text, as PostgreSQL prints them, such as `{{1,2},{3,4}}`. DuckDB makes nested lists of them. Without such a declaration, PostgreSQL allows them as well, and then it's an error that says how to read them, as in DuckDB.
- **Infinite intervals, and timestamps after the year 294246,** are errors, because we can't store them. PostgreSQL only has the first ones since version 17.
- **Table names with capital letters** are looked for as they're written, and then with small letters, because that's what PostgreSQL makes of names without quotes. So `pg.public.Orders` finds `orders`.

<a id="reading-vortex-files"></a>
## Reading Vortex files

All of them are built. How it works is in [Vortex files](../architecture/vortex.md).

- **Our own reader without the official library.** I'd do that, because our kernels need the encoded values, and because nobody can check 221 crates for broken files. The price: whenever an edition is frozen, somebody has to add what's new.
- **Only frozen editions.** I'd refuse everything else, also `preview`, because an encoding could still change under the same name, and then we'd return wrong results without noticing. The error says so.
- **Statistics are trusted as in Parquet.** So `min`, `max` and `count` can come from the footer, and a file with wrong ones gives wrong results. I'd do the same with sums of whole numbers, which Parquet doesn't have. Sums of floats are left out, because ours would differ in the last digits.
- **Compact files come second.** I'd do zstd in step 6, and `pco` only if somebody has such files. It's a format of its own, and a lot of work.
- **No writing at first.** Later, `COPY TO 'x.vortex'` could be worth it, because the files are smaller and faster to read than Parquet. Then we'd also decide how they look.

<a id="arrays-with-a-fixed-length"></a>
## Arrays with a fixed length

From the [design](fixed-arrays.md). Nothing of it is built yet.

- **Arrays such as `FLOAT[768]` can't have nulls in them,** as in pgvector. DuckDB allows them, but then every distance is an error.
- **Next to a `FLOAT[]`, the numbers of a constant list are `FLOAT`s,** also if they're written as `1.2e-05`. In DuckDB, that makes all of it a `DOUBLE`. With us, that takes 4.5 times as long today, for digits that the vectors in the file don't have.
- **`INTEGER[3]` and `TEXT[2]` stay an error** that says they aren't supported. PostgreSQL ignores the number, which would hide mistakes, and DuckDB has all of them.
- **The cosine distance from a vector of zeros is `NaN`,** as today, and as in DuckDB and pgvector. In DataFusion, it's null.

## Waiting for Kuba

- **May `asmsql` remember between two calls how a PostgreSQL server lets us in?** That goes against your decision that nothing is stored between calls, so we don't. It would save the first connection up to three of its eight round trips: three with SCRAM, TLS and `sslmode=require`, two if the certificate is checked, and one without TLS. With 50 ms for each, that's 150 ms for every call. The file would say which address answered, whether it can encrypt, and which way of logging in it wants, but no passwords.
