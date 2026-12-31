# Reading from PostgreSQL

The first extension, for step 14 of the [action plan](../current_status.md). Except for [the protocol](#steps), it needs [the interface](extensions.md). What we measured, and where all numbers come from, is in the [notes](../research/20261230-postgresql.md).

**Goal:** `FROM shop.public.orders` works like a file. It's as fast as the server allows, asks it for as little as possible, and always returns what the same query would return over a copy of the table.

## What the measurements say

1. **PostgreSQL is the bottleneck.** 83% of the CPU time is there, and 5% is our parser. So a faster parser hardly helps, and everything that saves the server work or bytes does.
2. **A normal query is cheaper for the server than `COPY`,** by 9 to 18%.
3. **Four connections are 3.5 times as fast as one.** Eight add little if the server has 8 cores.
4. **If few rows are wanted, an index takes 3 ms instead of 145.** DuckDB only uses one if PostgreSQL does [the whole query](../research/20261230-postgresql.md#whole-queries-within-postgresql).
5. **With few groups, grouping costs the server about as much as sending all rows,** and it saves nearly all of the bytes. DuckDB 2.0 already hands over whole queries.
6. **Keys from a join are worth it up to about 5% of the rows,** if 1,000 are asked for at a time. If they are all in one query, PostgreSQL gives up its index.

## Where we go further than others

- **Each piece of a table is a query of its own, with everything that's known by then.** We read 1,000 pages at a time. Once a join has its keys, or the 10 best rows so far are known, the next piece already has that as a condition. Nobody else does this, as far as we know.
- **Groups for each range of pages,** on several connections, which we merge. DuckDB sends the whole query as one, so a single process does it, or a few with PostgreSQL's own parallel plans. And we can change our mind after the first ranges.
- **Keys in small groups.** Trino passes on up to 256 keys, and only their range if there are more. DuckDB passes on none. With an index, 200,000 keys of orders took us 146 ms, and reading everything about 400.
- **An index or all pages** is a choice for each query, and PostgreSQL itself says what it would do.
- **What's passed on is checked by our comparison of engines,** which asks PostgreSQL and us the same 51,000 questions.

## Connecting

**Our own code for the protocol, and no crate.** `tokio-postgres` would work, but:

| | `tokio-postgres` | Our own |
|---|---|---|
| CPU time for 6M rows with 5 columns, without the kernel | 0.69 s, before any value is read | 0.07 s, with all values |
| Size | 0.8 MB more, and 50 crates. That's 2% of our tool | Little, because TLS, HMAC and PBKDF2 are there already |
| A kernel that reads right from the buffer | No, each row is an object | Yes |
| Effort | Little | About 1,200 lines, by our estimate. Most of it is logging in |

**Where the settings come from** is the same as for `psql`, in this order: the URL, the service from `pg_service.conf`, `PGHOST` and the others, and then the defaults. The password comes from the URL, `PGPASSWORD`, or `~/.pgpass`. If others can read that file, it's ignored, and the error says so.

**Logging in:** SCRAM, also bound to the TLS connection, and MD5 for old servers. A password is only sent as it is if the connection is encrypted or local. Not at first: Kerberos, certificates of the client, and OAuth.

**TLS** with `rustls`. `sslmode` means the same as in `psql`, so without one, it's used if the server has it.

**Attaching doesn't connect.** The first query that needs a table does, and sends all of this at once, so that it only waits once:

```sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL ...;                      -- UTC, and to notice if we're gone
SELECT pg_export_snapshot();
SELECT ... FROM pg_class ...;       -- everything about all tables of the query
```

**Round trips matter more than anything else over a long distance.** So `Server` in `crates/postgres` remembers how the first connection got in: which address answered, whether it can encrypt, how it lets us in, and what was calculated from the password. The next one sends all of that without waiting until it's asked.

How many round trips it takes until the first row is there, without the one for TCP. The tests count them:

| | Step by step, as `psql` does it | Our first connection | Each later one |
|---|---|---|---|
| **Without TLS:** no password | 2 | 2 | 1 |
| Plain password | 3 | 2 | 1 |
| MD5 | 3 | 2 | 2 |
| SCRAM | 4 | 3 | 2 |
| **With TLS:** no password | 4 | 4 | 2 |
| Plain password | 5 | 4 | 2 |
| MD5 | 5 | 4 | 3 |
| SCRAM, and we don't know who the server is (`sslmode=require`) | 6 | 6 | 3 |
| SCRAM, and its certificate is checked | 6 | 5 | 3 |

- **The first queries go along with the last message of logging in.** But if we can't know yet who the server is, they wait until it has proven that it knows the password. That's the line with `sslmode=require`.
- **From version 17 on, encryption starts without asking for it.** Older servers need one more round trip for each later connection. So does TLS 1.2, for all of them.
- **With `sslmode=prefer`,** the default, a server without TLS takes one more for the first connection.
- **If any of this fails, it's done step by step,** for example because the server wants something else by now, or because a program in between only expects one message at a time.
- **Such a program could also just forget the queries.** PgBouncer [doesn't](../research/20261230-postgresql.md#how-we-read-the-values), but nobody has tried the others. So if nothing comes back for 200 ms, we ask for something small. If the answer to that comes first, the queries were lost, and are sent again. If they only take long, it makes no difference.
- More connections are opened at the same time, as soon as a table turns out to be large.

<a id="between-two-statements"></a>
### Between two statements

**The connections of a statement are kept for the next one,** without any transaction. Its snapshot ends with a `ROLLBACK`, which nobody waits for. That's also the end of everything that was set, because it's all `SET LOCAL`. The next statement starts a snapshot of its own, so it sees the newest data. (`Server::take_back`)

- **If a connection broke in the meantime,** there's a new one, and nobody notices. Everything that we send only reads, so it can be sent again. If a server doesn't answer at all, it takes a second to find out.
- **After ten seconds without any use,** they are closed, because a server only has so many.
- **Each `ATTACH` has its own,** also if two of them are the same database.
- **At the end of a call,** we leave without waiting for the last answer.

**What could still be saved:** a statement asks for the catalog again, although the one before may have had the same tables. The answer would have to be the same for the new snapshot, and mostly isn't, because tables grow. Knowing from an earlier call how a server lets us in would save up to three round trips for the first connection, but nothing is stored between calls.

## Planning

### What's certain, and what's an estimate

- **Certain:** types, primary keys, valid unique indexes without a condition, and `NOT NULL` if the constraint was checked. The number of pages is certain too, if we ask after taking the snapshot. So there are at most 291 rows for each page.
- **Estimates:** how many rows there are, how many different values, their range, and how many are null. These may only decide what's faster.

**What's missing in ours:** `Facts` has an estimate for the number of rows, but not for a column. The order of joins could use both the range and the number of different values.

### Which conditions are passed on

They come from the [hints](extensions.md) of a scan, and the engine looks at every row again. So the server may return more rows than needed, but never fewer. (`conditions.rs`)

| Type | What the server gets | What's special |
|---|---|---|
| Numbers, decimals, dates, times, timestamps, booleans | `x >= $1`, `x = ANY ($1)` | A constant that the type doesn't have becomes the next one that it has: `x < 3000000000` for an `integer` is always true, and a date before 4714 BC would be an error there. Infinite dates and `NaN` come in the same order in both |
| `text`, `varchar` | `x = $1`, and `x COLLATE "C" >= $1` for everything about an order | `=` can use any index, and is true for at least the same bytes in every collation. Without `COLLATE`, the order would depend on a language. If the column goes by bytes anyway, it's left out, and then an index works as well |
| `char(n)` | `x = $1`, and `x::text COLLATE "C"` for the rest | Spaces at the end don't count for `=`. For the rest, the constant is a `text`, because it would lose its own spaces as a `char(n)` |
| `uuid`, `bytea` | `x >= $1` | The order of a `uuid` is the one of its text |
| Enums, JSON, and everything that we read as text | `x::text COLLATE "C" = $1` | No index, but the rows don't have to be sent |
| Intervals and arrays | Nothing | |

- **`LIKE 'abc%'`** comes as a range of texts, whose end isn't always a text: after `abc\xff`, there's no character. Then the server gets the next text that there is.
- **Up to 10,000 keys** come as one list. With more, only the smallest and largest one count.
- **If the server has another encoding than UTF-8,** it only gets `=` for ASCII, because it may not have the characters, and nobody knows its order.
- **If a condition is true for all values,** what's left of it is `x IS NOT NULL`.
- **Constants are parameters,** never a part of the text. So nothing has to be escaped.
- **A `LIMIT`** is passed on if there's no condition, for each range.

### An index, or all pages

1. **Small tables,** up to 1,000 pages: one query with all conditions.
2. **Without a condition that's passed on:** ranges of pages.
3. **Otherwise, ask `EXPLAIN`.** If PostgreSQL would use an index and has to look at no more than 5% of the rows for that, it's one query, and otherwise ranges with the conditions. That's the largest number of rows in its plan, and not what's left after all conditions.

In our measurements, both took equally long at 4% of the rows, but the index needed a quarter of the CPU time. So the limit can be 5%, also to spare the server. (`RemoteTable::prepare`)

**Each table asks on its own,** right before it's read, because only then are the keys of other tables known. That's a round trip for each, but only if the answer isn't clear: the table has more than 1,000 pages, a condition is about a column of an index, and it isn't certain that there are few rows, going by how common the most common value is. Reading such a table takes much longer than a round trip.

**Views, foreign tables and servers before version 14** have no ranges of pages, so it's always one query. Partitioned tables are read partition by partition.

### Keys from a join

Once a filtered table is finished, its keys are known, and so is about how many rows they stand for: `keys × rows / different values`.

| | What we do |
|---|---|
| There's an index, and at most 5% of the rows are expected, or 15% if similar keys are next to each other | 1,000 keys for each query, on all connections (done) |
| At most half as many keys as pages, between 10,000 and 50,000, and at most half of the different values | Ranges of pages, with the keys as a condition (done) |
| Everything else | Ranges of pages, and our own lookup |

- **`pg_stats.correlation`** says whether similar keys are next to each other.
- **If the server expects too many rows, we count them** for 1,000 of the keys, from everywhere in the list. Its estimates are often several times too large.
- **How many keys the engine lists** is up to the table (`Table::most_keys`): two for each page if there's an index, up to a million, and otherwise as many as a condition can have. Making the list takes about as long as sorting it.
- **It corrects itself.** After the first groups of keys, we know how long a row takes and how many there are for each key. If it's slower than expected, the rest is read in ranges, without the keys that are done already.
- **These limits come from a table in memory.** On a slow disk, random rows are more expensive. PostgreSQL's own costs (`random_page_cost`) say something about that, so a server that sets it high gets a lower limit.

## Reading

**A part is a buffer of about 256 KB with whole rows.** One task for each connection reads from the socket, and passes on such buffers. Any thread can then read the values. So one slow connection keeps several threads busy, and a single large result never has to fit into memory.

**The kernel** is made for exactly these columns. It goes through all rows of a buffer, checks each length against the end of the buffer, and writes columns, like the kernels for CSV. A server isn't trusted more than a file.

**Ranges grow** to about 100 ms of work each, so that new conditions are used soon. They start with 1,000 pages on all connections, and the next one is always on its way already, so none of them waits for us in between. If the first rows may be enough, as for a `LIMIT`, it's 100 pages on a single connection instead, and the next range is only asked for once somebody needs it. Then there's usually nothing to cancel. The last range has no end, so rows can't be left out if a table has somehow got larger.

**Stopping a query** is an error for PostgreSQL, which ends the transaction, and with it the snapshot. So each connection sets a `SAVEPOINT` before it reads anything, and goes back to that.

**If somebody changes a table** between our first look and reading it, the types that come back are others than expected. That's an error.

**A `LIMIT`** is passed on if there are no conditions. With some, the engine stops the scan once it has enough rows.

**`count(*)`** runs in PostgreSQL, as [a group without a key](#groups-and-totals).

### Types

| PostgreSQL | Ours |
|---|---|
| `smallint`, `integer`, `bigint`, `real`, `double precision`, `boolean`, `date`, `time`, `timestamp`, `timestamptz`, `interval`, `text`, `varchar`, `json` | The same |
| `numeric(p, s)` with up to 38 digits | A decimal |
| `numeric` without a scale | A `DECIMAL(38, s)`, with the most digits after the point that the statistics show. In PostgreSQL, each value has its own number of digits, so one can have more. That's an error which says how to cast it |
| `char(n)` | Text, without spaces at the end |
| `jsonb` | JSON |
| Enums, `uuid`, `name` | Text |
| Arrays with one dimension | Lists. A value with more dimensions is an error. The type doesn't say how many there are, so we only notice while reading |
| Domains | Whatever they are made from |
| `bytea` | `BLOB`, once we have it |
| `inet`, ranges, `money`, `xml`, `timetz`, PostGIS and all others | The text that PostgreSQL shows for them, by `x::text` |

## The same data for all of a query

- **One snapshot for everything:** all connections take over the one of the first, so all tables of a query are from the same moment, and can be read again.
- **Several statements** in one call each have a snapshot of their own, as in PostgreSQL. A temporary table is the way to keep one.
- **The transaction ends as soon as the last row was read,** and not when we're done. As long as it's open, PostgreSQL can't clean up old rows.
- **With PgBouncer,** a transaction keeps its connection, so this works. We only use `SET LOCAL`, within the transaction. If a second connection ends up on another server and doesn't know the snapshot, everything goes over the first one.
- **On a replica,** a long query can be stopped by new data. That's an error which says so, because we may have used some of the rows already.

## Being a good guest

- **At most 4 connections,** or fewer if the table is small. If the server refuses one, we go on with the others. `ATTACH ... (CONNECTIONS 8)` changes the limit.
- **Always `READ ONLY`,** also for `postgres_query`.
- **Cancelling** a query cancels it there as well, for each connection. If our process is killed, `client_connection_check_interval` lets the server notice within 10 seconds, from version 14 on.
- **`application_name` is `asmsql`,** so that whoever looks at the server knows who that is.
- **The limits of the server stay as they are,** such as `statement_timeout`. If one stops us, the error says which one.

## Groups and totals

**PostgreSQL groups each range of pages, and we merge the results** like those of our own threads. It's always the same snapshot, and it runs on all connections. That comes right after conditions and `LIMIT`, because nothing that we do on our side can make up for 5 rows instead of 339 MB.

**Only if it means exactly the same there:**

| | |
|---|---|
| `count(*)`, `count(x)` | Passed on |
| `sum` of whole numbers and `numeric` | Passed on. PostgreSQL returns a `numeric` for a `bigint`, so its result always fits, and we check the total after merging. That's when we'd have an error, too |
| `min` and `max` of numbers, dates and timestamps, `bool_and` and `bool_or` | Passed on |
| `avg` of whole numbers and `numeric` | As sum and count, since ours is a float |
| `min` and `max` of texts | With `COLLATE "C"`. With another collation, that can't use an index |
| Groups by texts | With `COLLATE "C"`, so only the same bytes are the same group, as with us |
| `count(DISTINCT x)` | As groups by `x`, if there are few |
| `sum` and `avg` of floats | Not passed on at first. The last digits depend on the order, but that's the case for ours as well, so they could be |
| `min` and `max` of floats, groups by floats | Not passed on, because of `NaN` and `-0` |
| `numeric` without a scale | Not passed on, because of `NaN`, and because sums can have any number of digits |
| Everything else | Not passed on |

**When it's worth it,** judging by [the measurements](../research/20261230-postgresql.md#whole-queries-within-postgresql):

- **With few groups, there's nothing to decide.** It costs the server between 20% less and 10% more CPU time.
- **With as many groups as rows, it costs six times as much,** and everything still has to be sent. With 90,000 groups for 6M rows, it was twice as much, and 2% of the bytes.
- **The number of different values from `pg_stats` says before** which case it is, and the first ranges say it for sure. If a range with at least 100,000 rows returns more than a tenth of them as groups, the others are sent as rows. These limits are guesses.

**What we'd want of the planner.** The source has everything for it in `groups.rs`:

- **A single question,** `Table::grouped(conditions, keys, aggregates)`, which returns another table or nothing. Its columns are the keys and then the partial results, and for each aggregate, the source says how to merge them: add them up, take the smallest or largest, or divide a sum by a count.
- **A normal grouping on top,** because the same group comes once for each range. Everything after it stays as it is, such as `HAVING` and `ORDER BY ... LIMIT`. If the rows come for some ranges after all, each is a group of its own, with 1 as its count and its value as the sum. So nobody has to know which ones these are.
- **All conditions of the query have to be a part of the question,** and that's the largest difference to today. For rows, a hint may let too many of them through, because we look at each again. For groups, nobody can do that anymore. So the source has to say no unless each condition means exactly the same there. `Filter` doesn't know that yet: `x = 'a'` isn't exact if the collation ignores capital letters, and a constant that was moved to the next possible value is.
- **Sums of whole numbers and decimals come with up to 38 digits,** and only the total has to fit. So the grouping on top adds up large decimals, and casts at the end.
- **The source decides whether it's worth it,** because it has the statistics, and changes its mind after the first ranges.
- **Before a join as well:** if the planner groups by the key of a join first, as it does for files, that's the same question.
- **Only columns at first.** `date_trunc('month', placed)` and `price * amount` are common enough to be next, and need a small type for expressions.
- **`count(DISTINCT x)`** needs nothing new, if the planner groups by `x` first and then counts.

## What runs there later

In this order, each only if everything about it means the same:

1. **`ORDER BY` with a `LIMIT`:** with an index, that's 10 rows instead of all. `NULLS LAST` is only written if the column can have nulls, because PostgreSQL doesn't use the index otherwise.
2. **Joins between two of its tables,** if few rows come out. DuckDB does it, and for 200 parts and an index it saves the server 97% of the time. For such a small table, [keys from the join](#keys-from-a-join) should get close to that.
3. **Conditions for `jsonb`,** which can have an index.
4. **Text in place of binary numbers** over slow networks, because `COPY` as text has a third fewer bytes.

## Does it fit into the interface?

Yes, with a few additions. All of them are agreed on, and most are in the [table](extensions.md) of what comes when:

1. **All tables of a query are opened at once,** with one round trip for everything about them.
2. **Estimates are a type of their own.** What `pg_stats` knows is neither exact nor a limit, so it may only decide about the order of joins and such, and never about what's skipped.
3. **A part brings its data along,** because nobody knows how much comes next. The engine asks for the next part when it has room for it, and only then we read from the network. If each connection has a task of its own, that has a queue of one or two buffers.
4. **`estimate`** says how many rows and how much work it is, and may ask the server. `takes` stays quick, and is only about meaning.
5. **All tables of a query share something:** the connections and the snapshot. The engine drops a `Table` once nothing needs it anymore, so the transaction ends with the last one.
6. **New conditions while a scan runs.** `parts` can look at what's known by now, such as the bound of the 10 best rows.
7. **Cleaning up can take a while,** such as cancelling a query. So a source can start a task for that.
8. **Conditions are a small type of their own:** a column, an operator and constants, with `AND`, `OR` and `NOT`. Extensions don't have to know our expressions.
9. **A finished batch** can be passed on, and not only columns that are read when they're needed. Here, all of them are read at once.
10. **An error that isn't about a file,** with everything that the server says.

For groups and joins, a source would have to take over a part of a plan, and return a `Table` for it. That can come later without changing the rest.

## Steps

1. **The protocol,** in `crates/postgres`, which knows nothing about the engine. Tests run against servers that they start themselves, and against others that do something wrong.
   - Done: all settings, logging in, TLS, several queries at once, rows as buffers of 256 KB, cancelling, errors, and few [round trips](#connecting).
   - Left out: certificates of version 1 for `verify-ca` and `verify-full`, unless the same one is in `sslrootcert`. Old instructions for `openssl` made those, and `rustls` can't check them. The error says so.
2. **`ATTACH`, types, and reading whole tables** in ranges of pages.
   - Done, also in `crates/postgres`: everything about the tables of a statement in one round trip (`catalog.rs`), our types for theirs (`types.rs`), the kernel for rows (`kernels/`), and reading in ranges over several connections with the same snapshot (`scan.rs` and `read.rs`).
   - Done: `ATTACH` (`source.rs`), and tables and views for the engine (`table.rs`). 53 queries return the same as over Parquet files, alone, joined with each other and twice in the same one. At Ctrl-C, the server has stopped after a few milliseconds.
   - Done: connections are kept [between the statements of a call](#between-two-statements).
3. **Conditions and `LIMIT`,** with `EXPLAIN`.
   - Done: SQL out of the hints, and the server's own estimates. For each type, random conditions return at least what ours do. Random queries return the same as over files, with each table here or there.
   - Also done: samples for the order of joins, with `TABLESAMPLE SYSTEM`, and an estimate for views, with one `EXPLAIN` for all of them when they are opened.
4. **[Groups and totals](#groups-and-totals)** for each range of pages, which includes `count(*)`.
   - Done: SQL for each range, what has to be merged, and changing to rows if there are too many groups (`groups.rs`).
   - Left: the planner.
5. **Keys from joins.**
   - Done: 1,000 at a time over an index, or as a condition for each range.
   - Done: [more than 10,000 of them](../research/20261230-postgresql.md#many-keys), depending on how large the table is.
   - Left: correcting itself while it runs.
6. **Replicas, PgBouncer and `postgres_query`.** Cancelling is done.
7. **Measuring over a real network,** with TLS, and with a table that's larger than memory. Then the limits above are checked again.

## Choices

They're in the [choices to review](choices-to-review.md#reading-from-postgresql), under "Reading from PostgreSQL".
