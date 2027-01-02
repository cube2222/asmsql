# Choices to review

Important choices that Claude made, and that Kuba hasn't seen yet. Each one says what was chosen, why, and what else was possible.

**Every choice that Kuba would normally be asked about goes here first,** also from agents. Every few merges, the main agent goes through the list and removes what isn't important, so that only a few are left. Important is what can return something else than people expect without an error, loses data, costs money, is about safety, or is hard to change later. What follows PostgreSQL or DuckDB in a rare case isn't. If others need to know about it, it belongs into the [note on semantics](../sql-semantics.md) instead.

What Kuba decides moves to [clarifications.md](../clarifications.md), and what Kuba has seen and doesn't oppose, to the [last section](../clarifications.md#choices-that-kuba-doesnt-oppose) there, as a short line.

## New

Kuba went through the important ones on 2027-01-01, and the other 110 were removed.

- **In a session, a file isn't read again completely if it looks the same as before:** a local one if its size, its times and its number are the same, and one on S3 or the web if its `ETag` or date is. So only a file that changes without changing any of these would give an old result, such as on some network drives. If a local file was changed less than two seconds ago, or if a web server says neither, it's always read again. Opening every file again each time would be safer, but on S3, that's a request for each file and query.

- **What somebody types in a session stays in `~/.local/state/asmsql/history`,** which only they can read, as in `psql` and DuckDB. Statements with a password in a URL, or with the word `password` anywhere, aren't written there. Other secrets are, such as a key that's compared with a column.

## Waiting for Kuba

What goes against a decision. Nothing at the moment.
