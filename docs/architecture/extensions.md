# Writing an extension

An extension is a Rust crate that becomes a part of the program. It can do everything that our own formats can, also generate machine code, because Parquet, CSV and JSON are written in exactly this way. What others do, and why we don't load libraries, is in the [notes](../research/20261230-extensions.md).

**There are two kinds:**

| | Is | Then this works | Ours |
|---|---|---|---|
| **A file format** | How to read one kind of file | `FROM 'logs/*.tiny'`, `FROM read_tiny('x')` | Parquet, CSV, JSON, [Vortex](vortex.md) |
| **A source** | Something with tables that aren't files, such as a server | `ATTACH 'tiny://...' AS t`, then `FROM t.orders` | PostgreSQL |

**One line adds it,** in `crates/cli/src/main.rs`, or wherever somebody embeds the engine. The last format that is added comes first if a file doesn't say by its name what it is. So CSV is first in the list, because it takes any text.

```rust
let engine = Engine::new(options)
    .with_format(CsvFormat::default())
    .with_format(Tiny)
    .with_source(MyServer);
```

It only needs the crate `extension`, where each function says what it's for, and `backend` if it generates code. `kernels` has our own kernels, such as the ones for Snappy, packed numbers and dates in texts. Nothing is promised about later versions of these crates for now.

## A format

**[`formats/tiny.rs`](../../crates/runtime/src/formats/tiny.rs) is a whole format in about 200 lines,** and the best start. It answers five questions, and does nothing else:

| Question | Where |
|---|---|
| 1. What is it called, which endings, functions and options does it have? | `FileFormat` |
| 2. What does the engine have to know about a single file? | `Opener::open` |
| 3. What do some files look like as a table? | `Opener::table`, `Table::schema` |
| 4. Which parts can threads read on their own, and which bytes do they need? | `Table::read` |
| 5. Which rows are in a part? | `Reader::run`, and `ReadBatch::read` for a column of up to 2,048 rows |

```
open        the end of the file, or a few rows of it
table       columns with their types, and maybe pieces with statistics
read        a stream of parts, each with the bytes that it needs
              ↓ the engine fetches them, as far ahead as there's memory
run         one thread for each part: batches of 2,048 rows
              ↓ the engine asks for a column once something needs it
read        values, or codes with a dictionary
```

**What the engine does, so that a format doesn't have to:**

- **Finding and fetching files:** wildcards, S3, `https://`, pipes, files that are compressed as a whole, and starting a query while other files are still being opened.
- **Everything around a file:** `filename`, folders such as `year=2024`, numbers of rows, `union_by_name`, and casts if a file has another type.
- **All of SQL:** it filters, calculates and joins. It looks at each row again, so a format can ignore all hints, and the result is still right.
- **Threads, memory limits, cancelling,** and dropping everything in the right order.

**What makes it faster,** in the order in which it usually helps. All of it has a default, so add one thing at a time and measure:

| | |
|---|---|
| `thread.columns`, and reading a column only in `ReadBatch::read` | Columns and rows that nobody needs cost nothing |
| `Table::pieces` with `statistics` | The engine leaves out pieces that can't match, answers `min`, `max` and `count(*)` without reading, and reads the best ones first for `ORDER BY ... LIMIT` |
| Texts with a dictionary (`TextValues::Codes`) | Functions, joins and groups only look at each entry once. For numbers, that's `dictionary` and `read_as` |
| `Wanted::hints` | Conditions, keys of joins and limits, to leave out pages or batches. `Table::prepare` can read what's needed for that |
| `ReadBatch::matching` | Which texts match a pattern such as `'%x%'`, if that's possible without making the texts |
| Kernels (`SharedKernels`) | Generated code, which all threads and queries share |

**`progress.note(&|| Detail::Read { .. })`** adds a line about the scan to the record of the statement. `Detail` has the usual ones, such as what was read and what was left out, and `Detail::Other` is for anything else.

## A source

It has the same `Table` and `Reader`. Only finding tables is different (`source.rs`), and a small one is in [`attach/tests.rs`](../../crates/runtime/src/attach/tests.rs).

- **`SourceKind`** says what its URLs start with, and which options `ATTACH` has. Attaching doesn't connect yet, because maybe no statement needs it.
- **`Source::open`** gets all tables and queries of a statement at once, so that they can be from the same snapshot.
- **`Source::tables`** names all of its tables for `SHOW TABLES`.
- **`Source::finish`** waits for what's left at the end, such as cancelling a query on the server.
- **A part brings its rows along** (`Fetch::brought`), and says how many bytes they are. The engine only asks for the next one if there's room.

**It can also do a part of the work** if that's faster: conditions (`Table::is_exact`), groups (`grouped`), the first rows in some order (`first_rows`), and looking up keys of a join (`most_keys`).

## What both sides can rely on

**The engine promises:**

- **A table is dropped as soon as nothing needs it anymore,** also after a `LIMIT`, an error or Ctrl-C. Parts go first, then the reader, and the table last.
- **`finish` of a source is always called,** and gets a few seconds.
- **Everything asynchronous runs on the same `tokio` runtime.** So an extension can start tasks of its own, and keep `Handle::current()`.
- **Its own errors come back unchanged.** So `?` is enough after every call.

**An extension promises,** because generated code doesn't check it again:

- **Enough bytes after the end of each buffer,** as the comments of `ReadBatch` and `ColumnBatch` say. A few kernels read whole vectors.
- **Codes are within their dictionary,** and texts stay where they are until the batch is done.
- **Statistics are never too narrow,** or rows would be missing. If something is only an estimate, it has a place of its own, such as `Table::different`.
- **Memory of its own is counted,** with `thread.memory` or `Taken::new`. The engine only counts what it fetches, and what a part brings along.
- **Nothing waits while it's dropped.** What takes a while, such as the end of a transaction, is a task that `finish` waits for.
- **Everything in a file was checked.** Anybody can have made it. A broken one may return anything, but must never make us use memory that isn't ours.
- **No error shows a URL or an option of `ATTACH`,** because they can have a password.

## What's compiled at runtime

**The engine generates the code of a query,** and it works on whatever `ReadBatch::read` returns: a pointer to values of one type, or to codes. So a format doesn't need any kernels, and the tiny one has none.

**Its own kernels** are written with the same `Builder` as ours, and decode what's in the file. `SharedKernels` compiles one for each key, such as a number of bits, the first time that it's needed. All threads and queries share them. Calls between both sides are for a whole batch, and never for a single row, so they cost nothing that can be measured.

## Testing it

**Compare queries over it with the same rows in CSV or Parquet,** as [`formats/tests.rs`](../../crates/runtime/src/formats/tests.rs) does for the tiny one: with filters, limits, joins, groups, folders and many files. For broken files, `tests/broken/` of Parquet and Vortex change single bytes, with memory around all buffers that can't be accessed.

## What isn't possible yet

- **Writing files:** `COPY` only knows Parquet, CSV and JSON, and they're a part of the engine.
- **Functions of its own,** and sources that can be written to.
