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

## How it's put together

An extension is a name with a list of sources and file formats. Later, functions can follow. What an extension uses is in the crate `extension`:

```
backend ← extension ← kernels ← compiler ← runtime ← cli
                         ↑                            |
                         └─────── parquet, lines ←────┘   (only `main` names these two)
```

- **`extension`** has the traits, and the plain types that they need: types, time zones, conditions, what's known about columns, files, fetching, and batches.
- **`kernels`** has generated code that several parts need: Snappy, zstd and gzip for Parquet and `COPY`, and reading numbers and dates for CSV, JSON and `CAST`.
- Functions about expressions stay in `compiler`, because extensions don't have to know our expressions.

### Crates for Parquet, CSV and JSON

Planned on 2027-01-01. Today, they're folders in `runtime`, with 9,000 and 5,800 lines. Only a few places in the engine still know them, such as `COPY` and the list of formats. But they use a lot from both other crates, which has to move first. Each step is one or two commits that can be merged on their own, and only moves code unless it says something else.

| Step | What moves | From |
|---|---|---|
| 1. **`kernels`: compression** (done) | The kernels for Snappy, zstd and gzip, and everything around them: reading in pieces, writing for `COPY` | `compiler/src/{snappy,zstd,deflate}`, `runtime/src/{snappy,zstd,decompress,compress}` |
| 2. **`kernels`: decoders** (done) | Packed numbers, texts, levels, ranges of lists, picking values, and Bloom filters | `compiler/src/{decode,decode_text,levels}.rs`, `runtime/src/{pick,bloom}.rs`, and a part of `runtime/src/kernels.rs`. Together with what they share with `compiler`: how texts, lists, intervals and large decimals are stored |
| 3. **Parquet without the engine** (done) | Picked values go to `kernels`, and a few constants to `extension`. Which texts of a list a query asks for is found out by a small loop in `item_texts.rs`, in place of `Outputs` and `SameTexts` | Within `runtime` |
| 4. **The crate `parquet`** (done) | `runtime/src/parquet`. The engine starts without it, and `main` adds it with `with_format` | `runtime` |
| 5. **`kernels`: numbers and dates in texts,** which `CAST` needs as well (done) | All kernels for CSV and JSON, reading dates in plain Rust, and the tables of time zones | `compiler/src/lines`, and a part of `front_end/dates.rs`, `zones.rs`, `generate/offsets.rs` and `runtime/src/kernels.rs` |
| 6. **The crate `lines`** | `runtime/src/lines`, in the same way as Parquet | `runtime` |

- **What stays in `runtime`:** writing files with `COPY`, folders and `filename`, many files, S3 and pipes, dictionaries of texts with their functions, and everything that plans. It only knows formats by their names.
- **In tests,** `Engine::new` is there over 250 times. They get a function that adds all formats, which is a single replacement.
- **Speed:** a small function in another crate isn't inlined unless it says so. So after each step, `quick_check.py` runs, and after steps 4 and 6, all four benchmarks. If something gets more than 1% slower, it gets an `#[inline]`, or stays where it was.
- **The engine works without Parquet.** That's what we had set as the goal, and it's a test (`tests/queries/without_parquet.rs`). On 2027-01-01, we also tried it with the program itself, by leaving out the line for Parquet in `main`:
  - It compiles, and is 1 MB smaller. Queries over CSV, JSON and Vortex return the same.
  - **`COPY` still writes Parquet files,** because writing is a part of the engine.
  - **Reading one** is an error: `orders.parquet` is a file, but there's no format for its ending. There are some for .vortex, .json, and so on.
  - **With a wildcard or `read_parquet`,** it's the same error as for any other name that nobody knows: there is no table with that name.
  - **Through a pipe,** it was read as CSV, and the answer was a wrong number. CSV used to take everything that no other format recognizes. Now it only takes text, without a zero in the first 4 KB, so that's an error as well. That also goes for other files, such as from Excel.
- **CSV and JSON don't need the engine either,** apart from imports that change with the crate. They only use `extension` and `kernels`:
  - **Three questions about SQL** go through `SqlTypes`, a small trait that comes with `NewTable`: the type with a name, such as `DECIMAL(10, 2)`, a format of dates with the texts that fit it, and whether a type can be cast to another one. Other formats can ask as well.
  - **Buffers that are used again,** for what comes out of compressed files, come with `ReadWith`.
  - **The handle of `tokio`,** to read ahead while a thread decompresses, is the one of the runtime that a table is opened in. So the engine doesn't pass it on.

### A file format only knows its files

```rust
trait FileFormat {
    fn names(&self) -> &'static Names;               // endings, functions such as `read_parquet`, options
    fn recognizes(&self, start: &[u8]) -> bool;      // for pipes
    fn check(&self, options: &[GivenOption]) -> Result<(), WrongOption>;
    fn opener(&self, table: &NewTable) -> Arc<dyn Opener>;    // for the files of one table
}
trait Opener {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<Result<OpenFile>>;
    fn table(self: Arc<Self>, files: Vec<OpenFile>) -> BoxFuture<Result<Arc<dyn Table>>>;
}
```

**Everything about where files are comes from the engine:** S3, `https://`, pipes, wildcards, folders as columns, `filename`, compression around the whole file, starting with the first of many files, and `union_by_name`.

- **The parser only knows what `names` says,** so nothing about a format is written down anywhere else. `check` makes mistakes in the options an error while parsing, before any statement runs. A few options are the same for all formats, such as `filename`, and only the engine knows these.
- **An `Opener` is for one table,** so there's a place for what its files share, such as their schema. It also says whether an open file knows its columns, as with Parquet, or whether that takes a sample of its rows.
- **There's one way to open a file,** as if every read took a while. For local files, the engine calls it on a thread that may wait for the disk, where nothing has to be handed over.
- **`OpenFile` is a struct** with the file, its size, and whatever the format wants to remember. The engine only asks for the first two. It can also say from where on the end of the file is needed again. The engine keeps that if it was read anyway, and small files as a whole.
- **`table` is asynchronous,** because CSV and JSON read a sample. For later files of the same table, it also needs the first table. How exactly is open.
- **Writing** is one more function that returns a writer, or nothing.

### A table says what it knows, and the engine does the skipping

**What a format has to do** is two traits with three functions. (All of this is in the crate `extension`: `table.rs`, `reader.rs`, `format.rs` and `fetch.rs`. Parquet, CSV and JSON use it, and don't know any other way to the engine for reading a table.)

```rust
trait Table {
    /// Names and types of the columns, and what's known about them.
    fn schema(&self) -> Schema;
    /// `needed` has the files and pieces that a scan needs. No other piece may be read.
    fn read<'s>(self: Arc<Self>, needed: NeededFiles, with: ReadWith<'s>) -> Reading<'s>;
}
trait Reader {
    /// A thread goes through a part, and passes on its batches.
    fn run(&self, part: Part, thread: Thread, to: &mut dyn PassOn) -> Result<()>;
}
struct Reading<'s> {
    parts: BoxStream<'static, (Part, Fetch)>,  // one task asks for the next one, as far ahead as there's room
    reader: Box<dyn Reader + 's>,              // shared by all threads
    ..                                         // `Reading::new` has something for all the rest
}
struct Part {
    file: usize,
    own: Box<dyn Any + Send>,    // whatever the reader wants to remember
    data: Option<Fetched>,       // what the engine has read for it
    ..
}
struct Fetch {
    number: usize,               // the place of the part in the order of the table
    file: Arc<dyn Storage>,
    ranges: Vec<Range<u64>>,     // can be empty
    ..
}
struct ReadWith<'s> {
    wanted: &'s Wanted,          // columns with their types, and hints
    progress: &'s Arc<dyn Progress>,  // whether anything else is needed
    memory: &'s dyn Memory,
    ..
}
```

**What else is there,** which a format only has to know if it needs it:

| | |
|---|---|
| **`Reading`** also says how many parts there are, how much memory a thread takes, how far to read ahead, and whether one thread should read all parts in their order | All of them can have defaults. Without them, the engine reads ahead as far as there's room |
| **`Reader::feeders` and `feed`** | Threads that make more parts, for large gzip and zstd files. That's gone once the engine decompresses files for all formats (step 4) |
| **`Reader::finish`** | Notes for the record of a statement |
| **`ReadWith`** | Whether it's a sample, which single rows are read again, how many threads there are, how much can be fetched ahead, and buffers for a reader that fetches or decompresses something itself |
| **`NewTable::types`** | Answers about the types of SQL: the one with a name, formats of dates, and whether there's a cast |

**What it may do** saves work, and a format that ignores all of it still returns the right result:

| | |
|---|---|
| **`Needs::patterns`**, and `ReadBatch::matching` | Patterns such as `'%x%'` that a query compares a column with. A format can say itself which rows match, which can be far less work than making the texts. If it doesn't, or not for some batch, the engine does it. |
| **`Hints`**, and `Needs` of each column | Conditions, a limit, which columns filters need first, and questions about a column, such as `a[1]`. The engine checks every row again. (Both are there, in `extension/src/wanted.rs`.) |
| **`Table::pieces` and `statistics`** | Then the engine skips row groups, answers from footers, and reads the best ones first. It gives the reader the pieces that are needed, in the order in which it wants them. That's the only thing that a format can't ignore, but only one that has pieces gets it |
| **`Table::prepare`** | Reads what the table still needs to know for a scan, such as the zones of Vortex. It's asynchronous, and gets all hints. What it reads stays with the table, so it's counted as memory of the statement. The engine waits for it right before each scan, because only then does it know the keys from other tables of a join. So estimates for the order of joins, which are made earlier, don't know the zones yet, unless they were read for another scan |
| **`Opener::more`** | A table of later files, for a scan that has started with the first of many. Without it, a statement waits until all files are open |
| **`Table::sample`** and `is_for_one_thread` | Only for tables without pieces: rows from many places, for estimates, and whether it's so small that one thread is enough |
| **`Table::most_keys`** | With how many keys of a join it gets a list of them. For files, 10,000 are enough to skip row groups. A server can want far more, because it can look them up |
| **`Table::grouped`** | A table of groups of its rows, which are made where the rows are. The same group can come several times, and the engine groups them once more. It's the only one where the engine can't check anything again, so the table has to say no unless it does exactly the same. An answer is needed right away |
| **`Table::first_rows`** | The same table with only the first rows in some order, for `ORDER BY ... LIMIT`. More rows don't matter, because the engine still sorts them |
| **`Table::different`, `is_exact`** | What the two before need: about how many different values a column has, and whether the table checks some conditions exactly as the engine does |
| **`Table::other_types`** | Which columns have another type in a file, or aren't there. The engine casts them |
| **`Thread`** | Buffers that a thread keeps from one part to the next, and giving some of its part to a thread that has nothing to do |

**The test for it is a tiny format** (`runtime/src/formats/tiny.rs`), which is also the example of how to write one: a line with names, and then rows of 64-bit numbers. It has these three functions, and ignores everything else. Its stream of parts is a plain list, with one for each file. Queries over it return the same as over CSV files: with filters, limits, joins, groups, folders and `filename`. Broken files are clear errors. What it has shown:

- **It takes about 200 lines** with its comments, a third of them for opening files and checking what's in there.
- **Whoever writes one doesn't have to know about pieces, statistics or hints.** Without pieces, the engine treats a table like CSV: it reads all files that the names don't rule out, and doesn't look up single rows later.
- **The number of a part is there twice,** in what's fetched and in what the reader remembers. `Part` should have it, once `Fetch` is a part of the interface.
- **It only uses the crate `extension`,** so it could be a crate of its own.

**What somebody has to do to connect a format:**

1. Implement `FileFormat`, `Opener`, `Table` and `Reader`, in this order. The tiny format has all of them, with comments.
2. Give it to the engine with `Engine::new(options).with_format(MyFormat)`. So the engine doesn't have to know its crate. That's also how our own program adds Parquet and Vortex. CSV and JSON are still in a list in `runtime/src/formats.rs`, and will be added in the same way.
3. Compare queries over it with the same rows in CSV, as in `runtime/src/formats/tests.rs`. After that, add what saves work, one function at a time: `Table::pieces` usually helps most.

### A source, such as a server

It has the same `Table` and `Reader` as a format. Only finding the tables is different (`extension/src/source.rs`):

```rust
trait SourceKind {
    /// What its URLs start with, such as `postgres`, its options for `ATTACH`, and its function for whole queries, such as `postgres_query`.
    fn names(&self) -> &'static SourceNames;
    fn check(&self, options: &[GivenOption]) -> Result<(), WrongOption>;
    /// For `ATTACH 'postgres://...' AS shop (CONNECTIONS 2)`. It doesn't connect yet.
    fn attach(&self, url: &str, options: &[GivenOption]) -> Result<Arc<dyn Source>>;
}
trait Source {
    /// Everything that a statement needs of it, at once, so that it can be from the same snapshot. Moments are shown in this time zone.
    fn open(self: Arc<Self>, asked: Vec<Asked>, zone: Zone) -> BoxFuture<Result<Vec<Arc<dyn Table>>>>;
    /// Waits for what still has to be done after the last statement, such as cancelling on the server.
    fn finish(self: Arc<Self>) -> BoxFuture<()>;
}
enum Asked {
    /// For `shop.public.orders`, it's `["public", "orders"]`.
    Table(Vec<String>),
    /// For `postgres_query('shop', 'SELECT ...')`, it's the text of the query.
    Query(String),
}
```

**What somebody has to do to connect a source:**

1. Implement `SourceKind`, `Source`, `Table` and `Reader`. The tests have a small one of each: `runtime/src/attach/tests.rs`, and `FromServer` in `runtime/src/formats/tests.rs`.
2. Give it to the engine with `Engine::new(options).with_source(MySource)`.
3. Compare queries over it with the same rows in a file.

**What the engine promises to a source:**

- **`open` gets everything at once,** also tables and queries within views. A view is a single place, however often a statement uses it. If a statement has tables of two sources, both open them at the same time. Each statement opens its tables again, also if the one before had the same ones.
- **Names are in lowercase, unless they are in quotes,** as in PostgreSQL. In `FROM shop.public.orders`, the table is called `orders` in the rest of the query.
- **Each table is there once, and each query once for each place,** because it can return something else each time. If its `Table::is_repeatable` is false, the engine stores the rows once it needs them twice. In the rest of the statement, a query is called like its function, unless it has another name.
- **No error of the engine has the URL in it,** because that can have a password.
- **`open`, the stream of parts and `finish` run on the same `tokio` runtime,** which lives until `finish` has returned. So a source can start tasks of its own whenever something is dropped, and only has to wait for them in `finish`. The engine doesn't have to know them.
- **`finish` is always called,** also after an error. It gets a few seconds. That's also the case at Ctrl-C in our own program, and in any other one that calls `clean_up_at_signals`: the signal cancels the query first, and only ends the process after that.

**What else is different for it:**

| | |
|---|---|
| **A part that brings its data along** | It's in `Part::own`, and `Fetch::brought(number, bytes)` says how many bytes that is. The engine counts them like what it fetches, and gives them back when the part is dropped. So the source can't forget it, and the next part is only asked for if there's room |
| **Parts can fail** | The stream has a `Result` for each of them. That's also for a file where something is broken |
| **Nobody knows how many parts there are, or in which order they come** | `Reading::count` and `numbers` are an `Option`. Only tables of files always have to know them. No order is promised for the rows of a source |
| **Everything that a statement shares** | Is in the tables that `open` returns, such as an `Arc` of the snapshot. It ends when the last of them is dropped |
| **A table without files** | The engine treats it like a single file with this name that's somewhere else. So casts, filters and row numbers work in the same way. It has no column `filename` |

**`Hints::enough` can be passed on as a `LIMIT`.** It counts rows of the table, before any condition, and is only set if the statement has none.

**What should only stay possible for now:**

- **Estimates for the order of joins.** The source could ask the server about all tables at once, before joins are ordered.
- **The bound of the best rows as a value,** for `WHERE t >= $1` in the next query.
- **Tables that do a part of the work,** such as `Table::grouped(groups, aggregates) -> Option<Arc<dyn Table>>`. That's simply another table, with keys and partial results, and the planner puts a normal grouping on top. It could replace `takes`.

### How many rows there are at most

**Generated code relies on it,** for example when a sum only gets 64 bits. But a table can be wrong about itself, or not know it. `Facts::unknown` says 2^32 - 1 then. So the engine counts the rows that a reader passes on, and it's an error if there are more than the table has said.

**How others fit:**

| | A part | What's fetched | Pieces |
|---|---|---|---|
| Parquet | A row group, or some of its parts | Its columns | Row groups |
| CSV and JSON | A piece of a file | Its bytes. Compressed files have threads that make more parts | None |
| Vortex | A range of rows, for `VortexFile::batches` | `VortexFile::needed` | Zones of 8,192 rows, once `prepare` has read them |
| PostgreSQL | What has arrived on a connection | Nothing, because the part brings its data along | None, only estimates |

**If several parts need the same bytes,** that's up to the format. It can make a part as large as what's fetched together, and let threads give some of it away, as in Parquet. The engine reads each part's ranges, whatever others have.

**Who counts memory:** the engine counts what it fetches. If a part brings its data along, whoever makes it says how many bytes that is, and the engine counts them in the same way. What a reader needs besides that counts with `thread.memory`, or with `Taken::new(bytes, with.memory)`.

**What's dropped first,** after the last row as well as after a `LIMIT`, an error or Ctrl-C:

1. **The stream of parts,** as soon as the task that asks it notices. Threads can still be busy with their last parts then.
2. **All parts that nobody has taken,** with their data, and then the ones that threads have. A reader has to look at `with.progress.is_stopped()` between two batches.
3. **The `Reader`,** once all threads have returned and the stream is gone.
4. **The `Table`,** once no later part of the statement needs it.

**Nothing may wait while it's dropped.** A source that has to, such as for the end of a transaction, starts a task that the engine knows. The engine waits for these at the end of the statement, for a few seconds at most, also if the statement failed or was cancelled. (Not built yet. It comes with the source for PostgreSQL.)

**One file or thousands:** for the first of many files, each group of them is a table of its own with a reader of its own. Then `scan_one` in `lib.rs` is the same with a single group, and both become one function.

- **`statistics` is enough for a lot:** which pieces no row can pass in, which ones have the best rows, answers from footers, samples and estimates. All of that is in the engine once, and not in each format. Finer things stay with the format, such as pages, Bloom filters and dictionaries.
- **`Statistics` says how much it's worth:** whether the smallest and largest value are exact or only limits, whether a text was cut off, whether there can be a `NaN`, and how many nulls there are. Skipping only needs limits, but answers need exact values.
- **There's one call for each piece and column.** Asking for many pieces of a column at once was at most a sixth faster, and planning a scan over 10,000 row groups with three conditions only takes 0.2 ms longer than without the interface (measured on 2026-12-30, with 1,000 to 100,000 row groups).
- **What's known about whole columns** is a part of `schema`. `Facts::of_pieces` puts it together from the statistics, so that a format can't forget nulls that nobody has counted, or a `NaN`. Parquet has a faster way for its own footers, and a test compares the two.
- **`Reader`** is what the designs for PostgreSQL and Vortex call `TableScan`.
- **A format only knows about what's in its files.** `filename`, folders such as `year=2024`, the numbers of rows, and casts for files with other types are added by the engine (`runtime/src/file_table.rs`). So a reader is only asked for columns that a file has, with the types that they have there. It gets the row groups or files that are needed, and doesn't look at the names.
- **For the numbers of rows, a reader says where they are in their file:** the number of the row, or where its line starts. Any number below 2^40 works, as long as no other row of the file has it. The engine adds the number of the file.
- **A reader says which file it goes on with.** Usually that's the one of its part. But a thread that reads CSV or JSON can also take over a part of another file that had to wait for the ones before it.
- **Estimates have a type of their own:** about how many rows, different values and nulls there are, and about what the smallest and largest value is. PostgreSQL only has these. If they came through `statistics`, somebody could leave out rows because of them by mistake. With another type, that can't even be compiled. For files, they're calculated from `statistics` by default.
- **The order of the best rows is a hint,** as in `ORDER BY t DESC LIMIT 10` (`BestRows` in `extension/src/best.rs`). With pieces, the engine finds out which ones come first. Parquet also leaves out single pages: it asks the hint where the rows of a page can start in the order of the query, given their statistics. So a format doesn't have to know how the engine packs rows for sorting.
- **The engine only asks for the next part if not too many are waiting.** How far that is depends on the query: with a `LIMIT`, it starts small.

### A source has tables

**It opens all tables of a statement at once:** `open(&self, names: &[Name], ...)` returns a table for each of them, because PostgreSQL can answer for all of them in a single round trip. So the front end has to collect the names first. For files, that's a loop.

**What it can do itself is a negotiation:** the planner asks for each condition, a limit, an order, or a list of keys from another table. The source says yes, "only roughly", or no. That's the function `takes`, which comes with PostgreSQL, because files don't need it.

**It's asked again while the query runs.** Once a joined table is finished, the planner knows its 500 keys, and can ask for only those. Most others have to decide that before they start. Trino waits for the keys, but passes on at most 256.

### What the engine offers them

| | |
|---|---|
| **Kernels** | `services.kernel(key, \|\| function)` compiles with our `backend`, and keeps the result for all threads and queries. The function is written with the same `Builder` as ours |
| **Batches** | `Columns`: a column is only read when something asks for it, and only for the rows that are left. What comes back is [one of three things](#dictionaries) |
| **Fetching** | Requests ahead of the threads, within a budget of memory, with buffers that are used again |
| **The rest** | The memory limit, cancelling, threads that help others, and notes for `EXPLAIN ANALYZE` |

**Calls through the interface are for a batch or more,** never for a single row. A batch has 2,048 rows, so a call of a few nanoseconds doesn't count.

**The engine keeps its own `Columns` and `Sink`** for joins, stored results and everything else inside it, with functions that only it needs. The interface has smaller ones, and a single file translates between the two, `runtime/src/from_file.rs`:

```rust
trait ReadBatch {
    /// A column of the file, in all rows of the batch or only in some of them. `None` if that isn't faster than all.
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<Values>>;
    /// Where the rows are in their file.
    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>);
    // And five more that only lists need, such as whether the reader answers `a[1]` itself
}
enum Values {
    Rows(ColumnBatch),    // one for each row
    Texts(Texts),         // without gaps for nulls: codes with a dictionary, or the texts
}
```

<a id="dictionaries"></a>
### Columns with a dictionary

Kuba agreed to this on 2026-12-30. A format only passes on codes and entries, and the engine runs functions such as `LIKE` once for each entry, for every format. Today, `parquet/text.rs` does both: it reads codes, and it runs functions on the entries. All other tables run the same functions themselves, each in its own place.

- **A column of a batch is one of three things:** values, codes with a dictionary, or a single value for all rows. The first two are there, and the third one comes with folders.
- **Texts and codes have no gaps for nulls,** next to a bit for each row that says whether it has one. That's how Parquet stores them, and functions don't have to know about nulls then.
- **A dictionary has its entries and a number.** Results for its entries are kept for as long as the number stays the same. So each row group in Parquet has another one, also if the dictionaries are in the same place and have the same size.
- **The engine asks for a column of the file,** and calculates what the query needs of it. So functions disappear from all readers, and are in the file that translates.
- **The engine decides what's faster,** by today's rule: once for each entry, or only for the rows that are left if the dictionary is large.
- **It can ask twice for the same batch:** first for all rows, and later for some of them. Then it already has the codes, and the format isn't asked again.
- **A reader can return all rows if only some were asked for,** because a batch went over the end of a page. So `Texts` says for how many rows it is.

What stays with the format:

- **Numbers.** Parquet unpacks codes and looks them up in a single loop, so they come as values. If the engine only needs something about each entry, it can have the reader look that up instead: `dictionary` returns the entries, and `read_as` the rows, with a number of the engine for each entry, or with the codes themselves. Entries stay where they are until the reader calls `end_dictionaries`. Joins use that, and it takes as long as reading the values. A format without these two functions works as before.
- **Mixed batches,** where a page with codes is followed by one without. The reader makes values out of them.
- **Skipping,** such as looking for `x = 5` in a dictionary before anything else is decompressed.
- **How intervals and large decimals are read.** That depends on what the query needs of them, such as only the months. So a scan has to say that when it starts.
- **Questions about lists,** such as whether one has a value. Lists use the same code as texts for everything else.

**Joins and groups by codes** use these [two functions](dictionary-codes.md).

### What the engine promises

- **It drops a `Table` as soon as no later part of the statement needs it,** also after a `LIMIT`, an error, or if the query is cancelled. PostgreSQL ends its transaction then. There has to be a test for each of these.
- **An error of the engine passes through an extension unchanged.** So `?` is all that a reader needs after calling a sink.

### What an extension has to guarantee

Generated code relies on it, so each of these is also written next to the function that it's about. The engine checks what's cheap to check. For our own formats, these are the rules for files that nobody trusts.

- **Buffers:** how many bytes can be read after their end.
- **Codes** are all within their dictionary.
- **Texts** have the right length, and their bytes stay where they are until the batch is done.
- **Limits in `Statistics`** are never too narrow, since rows would be missing otherwise.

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

How it works now is in [Vortex files](../architecture/vortex.md).

**What this has shown:** both fit into `Table` and `Reader`. PostgreSQL needs `takes` most, and Vortex kernels, dictionaries and reading only some rows.

**The two designs have added 13 things.** The reasons for the first seven are in [PostgreSQL](postgresql.md#does-it-fit-into-the-interface). What only one of them needs comes with it:

| | Where it goes | When |
|---|---|---|
| **PostgreSQL** 1. A part brings its data along | `Part` has data, or what to fetch. Large gzip files need it already. Nobody has to ask for memory first, because the engine only asks for a part if there's room | Step 3 |
| 2. `estimate`, with rows and work | A function of `Table` with a type of its own, by default from `statistics` | PostgreSQL |
| 3. Something that all tables of a query share | A place in `Services`, one for each query | PostgreSQL |
| 4. What's known by now, such as the bound of the 10 best rows | `scan` gets it, as Parquet has today | Step 3 |
| 5. Cleaning up, such as cancelling on a server | `Services` can start tasks (step 3), and waits for them at the end | PostgreSQL |
| 6. Conditions as a small type | One enum for the four kinds that we have. `AND`, `OR` and `NOT` come later | Step 3, PostgreSQL |
| 7. Finished batches | A struct that implements `Columns` | PostgreSQL |
| **Vortex** 1. Several parts need the same bytes | Inside the engine's fetching. Parts still name ranges of a file | Vortex |
| 2. Conditions that are answered for each batch | `Columns::test`, which returns nothing by default | Vortex |
| 3. Reading before there are parts | `Services` fetches. Page indexes and Bloom filters need it already | Step 3 |
| 4. A place to keep something for a piece of a file | Next to the shared bytes in `Fetched` | Vortex |
| 5. A number for each dictionary | It's a part of the [dictionary](#dictionaries) | Step 3 |
| 6. A single value for a whole batch | One of the [three kinds of columns](#dictionaries). Folders need it already | Step 3 |

## What's in the way today

- **`Table` is an enum** that 20 files know about. Most of them ask the same few questions. Since step 3.2, all formats are a single kind there, `Files`, and only `Contents` in `file_table.rs` has one for each.
- **The engine starts each kind of scan itself:** `scan_one` in `lib.rs` has 100 lines about how Parquet and lines are fetched. That moves to their `parts`.
- **Starting with a few of many files** opens Parquet and lines in different ways (`growing.rs`). With `parts` as a stream, a table can just get more of them. This is the hardest part.
- **`find.rs` mixes where bytes come from and what they are.** These have to be separate.
- **The kernels that read numbers and dates in CSV and JSON are also those of `CAST`,** so they can't become a part of the crate for these formats.
- **What queries use inside stays an enum:** stored results, `UNION ALL`, `unnest`, series and chosen rows. They aren't sources.

## Steps

Each commit can be merged on its own. After those that touch what runs for each batch or file, ClickBench, TPC-H, TPC-DS and the Join Order Benchmark take at most 1% more CPU time, and opening 1,000 small files takes no longer.

1. **The crate `extension`:**
   1. Types, facts, conditions and time zones. That only moves code.
   2. Batches. Readers get a `&mut dyn Sink`, which is called once per batch.
   3. `Storage`, memory, kernels and errors. Fetching follows together with `Part`.
2. **Files and formats apart from each other** in `find.rs`:
   1. One way to open a file, instead of one for local files and one for others.
   2. `FileFormat` in `find.rs` and `growing.rs`. Making a table stays in `runtime` until `Table` is a trait as well.
   3. Names and options come from the formats, so the parser doesn't know any.
3. **Parquet behind the interface,** then CSV and JSON, for reading:
   1. `statistics`, and skipping in the engine (`runtime/src/skipping.rs`).
   2. `filename`, folders and the numbers of rows come from the engine, and not from each format. Skipping by them is in the same place by then.
   3. [Dictionaries](#dictionaries), before anything moves, because **that's the largest risk for speed.** Each step is measured and merged on its own:
      - Split `parquet/text.rs` into reading and calculating (`outputs.rs`), still within Parquet. That made no difference: between -1.3% and +0.4% of the CPU time for queries with functions of texts, and -0.1% to +0.5% for the four benchmarks.
      - Add codes and texts to the interface, next to plain values, and let Parquet pass them on. The engine calculates the functions (`from_file.rs`, `outputs.rs`). That made no difference either: between -2.3% and -0.5% for queries with functions of texts, and -1.2% to +0.4% for the four benchmarks. CSV and JSON came next, with the same interface.
      - The functions of all other tables were in one place already (`TextKernels::calculate`): stored tables, unions, `unnest` and so on. None of them has a dictionary, so nothing moves.
      - Folders such as `year=2024` are calculated once for each file already (`OfFile` in `file_columns.rs`). A single value as a third kind of column only comes with a format that has some, such as Vortex.
      - After the first two: the four benchmarks, and all queries with `LIKE` on their own. **If anything loses more than 1%, it stops there,** and the calculating half stays a helper that a format calls itself.
      - Tests: random files with and without dictionaries, with nulls, mixed pages and few rows left, compared with the same data as plain values.
   4. `Table` and `Reader`, then the crates `kernels`, `parquet` and `lines`. What both formats still take from `compiler` and `runtime` says in which order:
      - **JSON that nobody has read yet as another kind of values:** where it is in the file. Then the engine looks for the paths there, and CSV and JSON don't calculate any functions anymore.
      - **What a query wants,** as a type of its own: columns, conditions, limits, and questions about lists such as `a[1]`. Today, formats look at `Scan` and `TextFunction` for that.
      - **Fetching:** `Fetch`, `Fetched`, budgets, and when to stop. Then `Table` and `Reader`, so that `scan_one` in `lib.rs` has one way for all formats.
      - **The first of many files** with the same parts (`growing.rs`).
      - **The generators of kernels** go into the crates. `kernels` has what both sides need, such as Snappy, zstd, gzip, and reading numbers and dates.
4. **Many files** for all formats in the same way.
5. **Writing files** with `COPY`.
6. **A tiny format as a test and an example,** with a kernel of its own, as if it came from somebody else. It's also the documentation of how to write one.
7. **PostgreSQL,** then **Vortex,** each with a design of its own. PostgreSQL brings opening all tables at once, estimates, `takes`, and waiting for tasks at the end.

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
- **Its views are only checked if a query that uses them fails.** Then the error says which view is wrong. Checking them before would open connections that nobody needs, and a single broken view would stop all queries.
- **Only the program reads it,** and passes it on as `Options::init`. Whoever embeds the engine can do the same, or attach something in another way. Tests and benchmarks set `XDG_CONFIG_HOME` to a folder that isn't there.
- **No file is read from the current folder.** Somebody else could have put it there.
- **Passwords belong elsewhere:** `~/.pgpass`, `PGPASSWORD` and `pg_service.conf` work as for `psql`. If there's one in the file and others can read that, there's a warning.
