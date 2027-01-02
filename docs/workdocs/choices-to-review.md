# Choices to review

Important choices that Claude made, and that Kuba hasn't seen yet. Each one says what was chosen, why, and what else was possible.

**Every choice that Kuba would normally be asked about goes here first,** also from agents. Every few merges, the main agent goes through the list and removes what isn't important, so that only a few are left. Important is what can return something else than people expect without an error, loses data, costs money, is about safety, or is hard to change later. What follows PostgreSQL or DuckDB in a rare case isn't. If others need to know about it, it belongs into the [note on semantics](../sql-semantics.md) instead.

What Kuba decides moves to [clarifications.md](../clarifications.md), and what Kuba has seen and doesn't oppose, to the [last section](../clarifications.md#choices-that-kuba-doesnt-oppose) there, as a short line.

## New

Kuba went through the important ones on 2027-01-01, and the other 110 were removed.

- **In a session, a file isn't read again completely if it looks the same as before:** a local one if its size, its times and its number are the same, and one on S3 or the web if its `ETag` or date is. So only a file that changes without changing any of these would give an old result, such as on some network drives. If a local file was changed less than two seconds ago, or if a web server says neither, it's always read again. Opening every file again each time would be safer, but on S3, that's a request for each file and query.

- **If a PostgreSQL server used to encrypt and doesn't anymore, that's a warning, and not an error,** if `sslmode` allows it, which is the default. It comes before we log in, and once such a connection has worked, it doesn't come again. `sslmode=require` makes it an error, as always. An error by default would be safer, but then a server that was changed on purpose needs another URL.

- **What's remembered about PostgreSQL servers doesn't have their certificates.** With `sslmode=require`, that would save a third round trip for the first connection of a call. But whoever can change that file, and is between us and the server, could then read our queries.

- **What somebody types in a session stays in `~/.local/state/asmsql/history`,** which only they can read, as in `psql` and DuckDB. Statements with a password in a URL, or with the word `password` anywhere, aren't written there. Other secrets are, such as a key that's compared with a column.

- **Columns in files are `FLOAT[768]` if the file says that all lists have the same length,** which our own Parquet files do, those of PyArrow and Polars, and Vortex. The plan had been to read them as `FLOAT[]`, as DuckDB does, but then the type would be lost with each `COPY TO`. Nobody checks the length or nulls in them while reading, only distances do, because that would take time and make files an error that work otherwise.

- **All rows of a statement get the same time from `uuidv7()`,** which is when the statement started, as for `now()`. So its UUIDs come after those of earlier statements, but among themselves, they're in a random order, and sorting by them doesn't bring back the order of the rows. In PostgreSQL, each one is larger than the one before. In DuckDB, that's only so between milliseconds. Counting up would need an order of the rows that all threads know.

- **`EXPLAIN ANALYZE` has one plan for the whole statement,** as it was before anything ran, and then the steps. Before, each part had a plan of its own, with what was known by then, such as the value of a subquery in a condition. That value is now a line of the step that has found it. The plan of each part could come back below its heading, but then most of it would be there twice.

## Waiting for Kuba

What goes against a decision. Nothing at the moment.
