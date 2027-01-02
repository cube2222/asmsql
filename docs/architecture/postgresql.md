# Tables of PostgreSQL

How `FROM shop.public.orders` is read after `ATTACH 'postgres://...' AS shop`. All measurements, and what we found out about servers, are in the [notes](../research/20261230-postgresql.md).

**It's an extension:** `crates/postgres` only uses the crate `extension`, and `crates/cli/src/main.rs` is the only place that names it. It has its own code for the protocol, because others make an object of each row, which takes ten times as long as our whole kernel.

## The main idea

- **PostgreSQL is the bottleneck,** with over 80% of the CPU time. So what saves the server work or bytes counts, and a faster kernel hardly does.
- **Each piece of a table is a query of its own,** with everything that's known by then. Once a join has its keys, or the 10 best rows so far are known, the next piece has that as a condition.
- **The server may return more rows than needed, but never fewer.** The engine looks at each row again. Only for groups and first rows, it has to be exactly the right ones.
- **All connections see the same data.** They take over the snapshot of the first one, so several of them can share a table, and all tables of a statement are from the same moment.

## From a statement to a batch

```
open     one round trip: a transaction that can only read, its snapshot, and the catalog for all tables of the statement
prepare  an index or all pages? If that isn't clear, the server says what it would do
scan     ranges of pages on up to four connections, or keys from a join, 1,000 for each query
part     about 256 KB of whole rows, as they came
batch    a kernel for exactly these columns goes through the rows
```

1. **Connecting** (`settings.rs`, `server.rs`, `login/`, `tls/`). Settings mean the same as for `psql`. The first connection finds out how the server lets us in, and all others send everything at once, without waiting until they're asked. Connections are kept for the next statement, without a transaction. The next call [knows most of it as well](#what-the-next-call-knows).
2. **The catalog** (`catalog.rs`). Types, keys and the number of pages are certain. The rest are estimates, which may decide what's faster, but never what's in the result. Types that we don't have are text (`types.rs`).
3. **Conditions** (`conditions.rs`) have parameters, so nothing has to be escaped. Texts are compared by their bytes, with `COLLATE "C"`. `is_exact` says whether exactly the right rows come.
4. **Scanning** (`scan.rs`). The next range is always on its way already, and ranges grow until they take 100 ms. If the first rows may be enough, there's only one connection, and nothing is asked for ahead.
5. **Stopping** is an error for the server, which would end the transaction, and the snapshot with it. So there's a `SAVEPOINT` before the first query, and each connection goes back to that.

**If a connection doesn't come,** the others go on without it. A server can refuse it, or not know the snapshot because it's another one. And programs such as PgBouncer let everybody in, but then make them wait for a place that we have ourselves. So if it isn't there after three times as long as the first one took, another one that's finished reads its range.

## What else the server does

The engine asks a table for another one, which has groups or only the first rows (`Table::grouped` and `first_rows`). To everybody else, that's a normal table. [The optimizer](optimizer.md) has a rule for each.

| | What the server gets | What's left for us |
|---|---|---|
| **Groups** (`groups.rs`, `group_there/`) | `GROUP BY` for each range of pages, if everything means exactly the same there | Putting the groups of all ranges together |
| **Calculations** | Nothing. It groups by the columns that they are about, such as by day instead of month | Calculating them for each group |
| **Groups before a join** | Groups by everything that the join, its conditions and the aggregates need | The join, with groups instead of rows |
| **First rows** (`sort_there.rs`) | `ORDER BY ... LIMIT`, with an index, or for each range | Sorting them, and the same limit again |
| **Whole queries** | `postgres_query('shop', 'SELECT ...')` in parentheses, like a view | Everything around it. So all of the above works for it as well |

- **Left out is everything that could mean something else:** sums of floats, groups by floats, a `numeric` without a scale, and conditions that aren't exact. Columns of other conditions become keys, and we filter the groups.
- **Too many groups:** if a range had more than a tenth of its rows as groups, the rows come, as groups with one row each. Nobody else notices that.
- **Groups or rows:** groups save bytes, but hardly any work. So over a network they are faster, and on the same machine often slower. For tables with at least 80 MB, that's measured: after the first ranges with groups, 100 pages come as rows, and then 500 on each connection if that didn't take twice as long. If a page takes less than 85% of the time then, all others come as rows. ([Measurements](../research/20261230-postgresql.md#groups-or-rows))

## What the next call knows

`~/.local/state/asmsql/postgres_servers` has a line for each server and `sslmode`: which address has answered, whether it encrypts, and which way of logging in it wanted (`memory.rs`). That saves up to [two round trips](../research/20261230-postgresql.md#what-the-next-call-knows) for the first connection of a call. Whoever uses the engine as a library has to say where that file is, or there's none. `ATTACH ... (REMEMBER false)` turns it off.

**It's as safe as without the file,** also if somebody changes it, or is in between by now. It only leads to one attempt before all others, where we don't wait for some answers. If that fails, everything goes on as if there was no file, and then it's corrected.

- **Only addresses that the name still has** are used, so the name is looked up first, as always. An old address can be somebody else's by now.
- **Nothing secret is sent early.** With SCRAM, it's the first message, which only has a random number. The proof that we know the password comes once the server has offered exactly the same as before. A plain password waits until the server asks for it. Queries only come early if the server lets everybody in, which anybody in between could also claim, and not if `require_auth` or `channel_binding` rule it out.
- **Encryption can only start earlier.** If there was none the last time, we still ask for it. If there is none anymore and `sslmode` allows that, there's a warning before we log in, because somebody in between could be the reason.
- **What we accept doesn't depend on the file:** certificates, the server's own proof, and what kind of server it is.
- **Certificates aren't in there.** With `sslmode=require`, knowing the last one would save a third round trip. But then the file would say who gets our queries before they have proven that they know the password.

## What's compiled at runtime

**The kernel for rows** (`kernels/`), one for each list of types, and whether they can be null. It checks each length against the end of the buffer, and writes columns. Intervals, lists and unusual decimals are only found by it, and then converted in plain Rust (`convert.rs`).

## Servers that nobody trusts

- **A server isn't trusted more than a file.** Whatever it sends, the result is an error at worst, and never takes more memory than a limit. `tests/wrong_answers.rs` has servers that send nonsense.
- **Passwords never show up** in errors, records or `Debug`. They are only sent as they are if the connection is encrypted or local.
- **Everything only reads.** A query of somebody's own can call a function that writes, and then the transaction refuses it.

## Being a good guest

- **At most four connections,** unless `ATTACH ... (CONNECTIONS 8)` says something else, and fewer for small tables.
- **Transactions end with the last row,** because PostgreSQL can't clean up old rows before that.
- **Cancelling arrives there,** also if our process is killed: then the server notices it after at most 10 seconds.
- **A server nearby gets to send its last answer,** because it would log something fatal otherwise.

## What can't be read

- **Arrays with several dimensions,** unless they're declared like that. Then they are text. Infinite intervals and timestamps after the year 294246 don't fit into our types.
- **Through PgBouncer with `pool_mode = statement`,** because we need transactions. `session` and `transaction` work.
- **Not there yet:** certificates of the client, Kerberos and OAuth.

**The tests** need the PostgreSQL in `local/tools`. Random queries return the same as over files with the same rows, with each table here or there.
