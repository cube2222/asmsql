# The interface for extensions

Step 14 of the [action plan](../current_status.md). Kuba agreed to it on 2026-12-30. What's decided is in the [clarifications](../clarifications.md#extensions), and what others do in the [notes](../research/20261230-extensions.md).

**Goal:** PostgreSQL, Vortex and our own Parquet, CSV and JSON use the same interface, and it doesn't cost any speed. **The test for it:** the engine still compiles and runs without Parquet, by leaving out one line.

## How it looks from outside

```rust
fn main() {
    asmsql::cli().with(asmsql_parquet::extension()).with(asmsql_postgres::extension()).run()
}
```

Embedding is the same, with `Engine::new(options).with(...)`. The normal binary is such a `main`, and nothing else.

## The three parts

An extension is a name with a list of sources and file formats. Later, functions can follow.

### A source has tables

```rust
trait Source {
    /// `postgres://...` in `FROM` or `ATTACH`, and functions such as `postgres_query(...)`.
    fn names(&self) -> &[Name];
    async fn open(&self, name: &Parsed, with: &Services) -> Result<Arc<dyn Table>>;
}

trait Table {
    fn schema(&self) -> Schema;                       // names, types, and what's known about the values
    fn traits(&self) -> Traits;                       // is it slow to start, can it be read twice, has it changed
    fn takes(&self, wanted: &Wanted) -> Taken;        // see below
    fn scan(&self, taken: Taken) -> Result<Arc<dyn TableScan>>;
}

trait TableScan {
    /// Pieces of work, each with what has to be fetched for it. More can come while others are read already.
    fn parts(&self) -> BoxStream<Part>;
    /// One thread goes through a part, and passes on batches.
    fn run(&self, part: Part, data: Fetched, worker: &mut Worker, sink: &mut dyn Sink) -> Result<()>;
}
```

**`takes` is a negotiation.** The planner asks for each thing on its own: columns, each condition, a limit, an order, and a list of keys from another table. The source says yes, "only roughly" (as with row groups that are skipped), or no. The planner does the rest. So a source can start with nothing but columns.

**It's asked again while the query runs.** Once a joined table is finished, the planner knows its 500 keys, and can ask for only those. Most others have to decide that before they start. Trino waits for the keys, but passes on at most 256.

### A file format only knows one file

```rust
trait FileFormat {
    fn endings(&self) -> &[&str];                     // also `read_parquet`, and its options
    fn recognizes(&self, start: &[u8]) -> bool;       // for pipes
    async fn open(&self, file: Arc<dyn Storage>, options: &Options) -> Result<Arc<dyn OpenFile>>;
    fn table(&self, files: Vec<Arc<dyn OpenFile>>) -> Result<Arc<dyn Table>>;
    fn writer(&self, columns: &Schema, options: &Options) -> Option<Result<Box<dyn FileWriter>>>;   // for `COPY TO`
}
```

**Everything about where files are comes from the engine:** S3, `https://`, pipes, wildcards, folders as columns, `filename`, compression around the whole file, starting with the first of many files, and `union_by_name`.

### What the engine offers them

| | |
|---|---|
| **Kernels** | `services.kernel(key, \|\| function)` compiles with our `backend`, and keeps the result for all threads and queries. The function is written with the same `Builder` as ours |
| **Batches** | `Columns`, which we have already: a column is only read when something asks for it, and only for the rows that are left |
| **Dictionaries** | A column can say "these are codes, and here are the values". Then `LIKE` runs once for each value. Today, only our Parquet reader can do that, from inside |
| **Fetching** | Requests ahead of the threads, within a budget of memory, with buffers that are used again |
| **The rest** | The memory limit, cancelling, threads that help others, and notes for `EXPLAIN ANALYZE` |

**Calls through the interface are for a batch or more,** never for a single row. A batch has 2,048 rows, so a call of a few nanoseconds doesn't count.

## Tried on paper

**PostgreSQL**

1. `ATTACH 'postgres://...' AS pg`, then `FROM pg.public.orders`. As everything else, that only lasts for one call of the tool.
2. **Schema:** types and `NOT NULL` from the catalog are certain, and so are primary keys. Numbers of rows and ranges of values are only estimates there, so they may only decide what's faster.
3. **Conditions:** passed on if they mean exactly the same there. Comparing text with `<` often doesn't, because of its language settings.
4. **Parts:** ranges of pages, one connection for each, all in the same snapshot. With a condition that finds few rows, it's a single query instead, so that PostgreSQL can use an index. DuckDB [gets that wrong](https://github.com/duckdb/duckdb-postgres/issues/369).
5. **Reading:** a normal query with binary results, with a kernel for exactly these columns. That's [cheaper for the server](../research/20261230-postgresql.md) than `COPY`, which others use. They also go through each value by its type.

The whole design is in [reading from PostgreSQL](postgresql.md).

**Vortex**

1. **Opening:** the end of the file has a tree of layouts, and the smallest and largest value of each column. That becomes the schema and its facts. The bounds for each 8,192 rows are separate, and only read for columns with a condition.
2. **Parts:** ranges of rows. Those without a possible match are left out.
3. **Reading:** each encoding is a kernel, and nested ones become a single one. For example, a dictionary whose codes are packed with 6 bits. Columns with dictionaries pass them on as such.

The whole design is in [reading Vortex files](vortex.md).

**What this has shown:** both fit into `Table` and `TableScan`. PostgreSQL needs `takes` most, and Vortex kernels, dictionaries and reading only some rows. Neither needs anything that Parquet, CSV or JSON don't need as well, apart from `takes` for lists of keys.

**What the design for PostgreSQL has added on 2026-12-30.** The main path fits, but these are missing in the traits above, and belong into step 1. The reasons are in [that design](postgresql.md#does-it-fit-into-the-interface):

1. **A part can bring its data along,** because nobody knows how much a connection returns next. It asks for memory from the engine's budget, and waits until there is some.
2. **`async fn estimate(&self, taken: &Taken) -> Estimate`,** with rows and work, next to `takes`. That one stays quick, and is only about meaning.
3. **Something that all tables of a query share,** such as connections and a snapshot. The source is told when the last one was read.
4. **`parts` can look at what's known by now,** such as the bound of the 10 best rows. Parquet has that already, inside the engine.
5. **Cleaning up can take a while,** such as cancelling a query on a server. So a source can start a task for it.
6. **Conditions are a small type of their own:** a column, an operator and constants, with `AND`, `OR` and `NOT`.
7. **A finished batch** can be passed on as well, and not only columns that are read when they're needed.

**What the design for Vortex has added on 2026-12-30.** These belong into step 1 as well, and Parquet could use most of them. The reasons are in [that design](vortex.md#does-it-fit-into-the-interface):

1. **Several parts can need the same bytes,** which are fetched once, and kept until the last of these parts is done.
2. **Conditions that are answered for each batch,** because only then it's known how the values are stored. If the format can't do it, the engine gets the values.
3. **Reading before there are parts,** such as bounds of the columns with conditions, with the engine's own fetching.
4. **A place to keep something for a piece of a file,** which all threads share.
5. **A number for each dictionary,** so that a function over its entries only runs once.
6. **A single value for a whole batch,** next to values and dictionaries.

## What's in the way today

- **`Table` is an enum** that 20 files know about. Most of them ask the same few questions, which become `schema` and `traits`.
- **The engine starts each kind of scan itself:** `scan_one` in `lib.rs` has 100 lines about how Parquet and lines are fetched. That moves to their `parts`.
- **Starting with a few of many files** opens Parquet and lines in different ways (`growing.rs`). With `parts` as a stream, a table can just get more of them. This is the hardest part.
- **`find.rs` mixes where bytes come from and what they are.** These have to be separate.
- **What queries use inside stays an enum:** stored results, `UNION ALL`, `unnest`, series and chosen rows. They aren't sources.

## Steps

Each is merged on its own. After each one, the whole suite passes, and ClickBench, TPC-H and TPC-DS take at most 1% more CPU time.

1. **A crate for the interface,** with the traits and the plain types that they need, such as `Type`, `Facts` and conditions. `compiler` and `runtime` use it, and so do extensions, together with `backend`.
2. **Separate files from formats** in `find.rs`.
3. **Parquet behind the interface,** then CSV and JSON, for reading. Then each becomes a crate of its own.
4. **Many files** for all formats in the same way.
5. **Writing files** with `COPY`.
6. **A tiny format as a test and an example,** with a kernel of its own, as if it came from somebody else. It's also the documentation of how to write one.
7. **PostgreSQL,** then **Vortex,** each with a design of its own.

## Decided by Kuba on 2026-12-30

1. **No promises about the interface for now.**
2. **`ATTACH` for PostgreSQL,** and `postgres_query('pg', 'SELECT ...')` in `FROM` for a query that PostgreSQL runs itself. In addition, a file in the user's folder says what's always attached.
3. **Functions for single values come later.** An extension would write their instructions right into the loop of a query.
4. **Only reading at first.**

**The file in the user's folder:** `~/.config/asmsql/init.sql`, or `$XDG_CONFIG_HOME/asmsql/init.sql`. It has SQL statements that run before each call:

```sql
ATTACH 'postgres://me@db.example.com/shop' AS shop;
CREATE VIEW orders AS SELECT * FROM shop.public.orders;
```

- **There's no new format to learn,** and views work as well. DuckDB does the same with `~/.duckdbrc`.
- **Attaching only remembers the address.** A connection is opened once a query needs one of the tables. So a file with ten databases costs nothing, and none of them has to be there.
- **Only `ATTACH` and `CREATE VIEW` are allowed.** A mistake in the file is an error that says where it is, and `--no-init` leaves the file out.
- **No file is read from the current folder.** Somebody else could have put it there.
- **Passwords belong elsewhere:** `~/.pgpass`, `PGPASSWORD` and `pg_service.conf` work as for `psql`. If there's one in the file and others can read that, there's a warning.
