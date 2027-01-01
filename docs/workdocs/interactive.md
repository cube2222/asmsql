# An interactive mode

Step 15 of the [action plan](../current_status.md#step-15-an-interactive-mode). Designed on 2027-01-01.

**Goal:** `asmsql` without a statement starts a session, where everything lasts: views, temporary tables, attached databases, and what was read and compiled. And everybody who looks at a result in a terminal gets a table that's easy to read, also from a single call.

```
$ asmsql
asmsql 0.1.0, .help shows what there is besides SQL
> CREATE VIEW orders AS SELECT * FROM 'orders/*.parquet';
> SELECT o_orderstatus AS status, count(*) AS n, sum(o_totalprice) AS total
  FROM orders GROUP BY 1 ORDER BY 1;
 status │       n │           total
 VARCHAR│  BIGINT │   DECIMAL(38,2)
────────┼─────────┼─────────────────
 F      │ 729,413 │ 110,186,391,...
...
3 rows, 12.1 ms
```

The exact look is up to whoever builds it, as long as it's compact and works with 80 columns.

## What others do

From using them, so check what matters with the versions in `local/tools`:

- **DuckDB** draws boxes, shows the first and last 20 rows, and leaves out columns in the middle if the terminal is too narrow. Commands start with a point, such as `.timer on`. It completes keywords, tables and columns, colors SQL, and has a progress bar for slow queries.
- **`psql`** pipes long results to a pager, and has commands with a backslash, such as `\d orders`.
- **`datafusion-cli`** uses the crate [rustyline](https://docs.rs/rustyline), prints up to 40 rows, and reads each file's schema again for each query, unless it's an external table.

## The parts

### 1. A session in the engine

**Done,** in `runtime/src/session.rs`. `Engine::session()` returns a `Session`, and `Session::run(sql, cancel, pass_on)` runs a script in it. `Engine::single_call()` returns one for a single script, which keeps nothing of files and doesn't allow `CREATE TABLE` without `TEMP`. Everything else is the same.

- **The names that the parser knows** are `Names` in `compiler/src/front_end/script.rs`. A statement only changes them once it has worked. So after a mistake in the middle of several statements, those before it count, and nothing of the others is left.
- **What was found in files stays,** and not the tables that are made of them, as it was planned first. Tables would keep local files open, so that deleting one doesn't free its place on the disk. They also don't help queries that only need some files, or that start before all were found. The [page about reading files](../architecture/reading-files.md) says how it works. Footers of Vortex files on this machine are the exception: what's known about them includes the open file, so they're read again.
- **Files can change between two scripts, but not within one.** So whoever types several statements at once gets the same files for all of them.
- **A local file that was changed less than two seconds before isn't kept,** because it could change again without getting another time.
- **Memory:** what's kept of files has its own limit, a sixteenth of the memory. It doesn't count for a query, because a query shouldn't fail in a session that works on its own.
- **Connections to PostgreSQL** stay for a minute, as in DuckDB. Each statement still gets its own snapshot.
- **`init.sql`** is `Session::start`. It fails as a whole if there's a mistake in the syntax, and otherwise, statements before the one that failed count.
- **`SHOW TABLES`** lists views, temporary tables, and the tables of attached databases, each with its kind, and `SHOW TABLES FROM shop` only those of one. If a server doesn't answer, a row says so, and the others are still there.
- **`CREATE TABLE x AS ...`** is the same as `CREATE TEMP TABLE` in a session. (Kuba, 2027-01-01)

### 2. Printing tables

In a new file of `crates/cli`, for sessions and for single calls whose output goes to a terminal. Files and pipes get tabs, as today. (Kuba)

- **Long results:** the first and last 20 rows, and how many there are between them. Only those are turned into text, so a result with 100M rows is shown as quickly as one with 50. Results on disk are read with `Rows::in_parts`.
- **Wide results:** the widest columns are cut first, with `…`. If that isn't enough, columns in the middle are left out, and the last line says how many.
- **Numbers are aligned to the right.** In a single column of decimals, the points are below each other. Whole numbers get no separators, because people copy them.
- **The width of a text** isn't its number of characters: Chinese characters take two columns, and accents none. Line breaks and control characters are shown as `\n` and so on, because a file could otherwise send commands to the terminal. That's about safety, so it needs a test.
- **Types** are below the names, in gray. `NULL` is gray as well, so that it's different from the text `NULL`. No colors with `NO_COLOR` or without a terminal.
- **The last line** has the number of rows and the time.

### 3. Editing

With rustyline, unless something important is missing there. It's only loaded for a session, so single calls don't get slower.

- **A statement ends with `;`,** and the enter key starts a new line before that. Semicolons in quotes and comments don't count, which our tokenizer knows.
- **History:** in `~/.local/state/asmsql/history`, or `$XDG_STATE_HOME`. Only its owner can read it. Lines with a password aren't written there, for which `has_password` exists in `main.rs`. A statement over several lines comes back as one.
- **The tab key** completes keywords, functions, names of tables and views, and paths within quotes. For columns, it looks at the tables that the statement names, also if `FROM` comes later. Opening a file for that happens in the background, and never for S3, where each request costs money. (Kuba)
- **Ctrl-C** stops a query with `Cancel`, and the session goes on. While typing, it drops the line. Ctrl-D ends the session. `clean_up_at_signals` has to know about that.
- **Commands besides SQL:** `.help`, `.quit`, `.timing`, `.record` and `.read file.sql`. `exit` and `quit` work as well, as in the others.

### 4. Statements that don't come from a person

`asmsql < script.sql` and `echo "..." | asmsql` run everything from the input without a prompt, and stop at the first error, as a single call does. `asmsql -f script.sql` is the same.

## Where we go further

- **The second query is much faster,** because footers, generated code and connections are still there. Measure it: the same query of ClickBench twice in a session, next to DuckDB and DataFusion.
- **Files are opened while somebody still types.** Once a path in quotes is complete, its footer is read in the background, as long as it's local. So the query itself starts with that, and names of columns are there for the tab key.
- **Results appear at once, however long they are,** because only what's shown becomes text.

## Steps

1. The session in the engine, with tests in `runtime/tests/queries/`: names after errors, changed files, temporary tables, `SHOW TABLES`, `DETACH`, and memory.
2. Printing tables, with tests that compare whole outputs for different widths.
3. Editing, history, the tab key and signals. Tests start the program in a pseudo terminal, type, and compare what's shown.
4. Input from a file or a pipe, `--help`, and the readme.

Each step is a commit of its own that can be merged alone.

## Not now

Macros, a pager, colors for SQL while typing, and a progress bar. They go to the [ideas](../ideas.md) if they still make sense at the end.

## Choices

What Kuba would be asked about goes to the [choices to review](choices-to-review.md).
