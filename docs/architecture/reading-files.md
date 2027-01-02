# Reading files

How Parquet, JSON and CSV files are read, also from S3.

## The main idea

- **Generated code [works right on the bytes of a file](../clarifications.md#code-generation).** A **kernel** is a generated function for one task, such as unpacking numbers with 6 bits. Most other engines have readers that are compiled in advance.
- **A column is only read once something asks for it.** Filters go first, so all others are only needed in the rows that are left.
- **Threads that process data don't wait for files.** IO tasks fetch it ahead of them.

## What formats do, and what the engine does

The engine only knows a list of formats, which is empty at first. Parquet, CSV, JSON and Vortex are in crates of their own (`parquet`, `lines` and `vortex`), and `crates/cli/src/main.rs` adds them with `with_format`. Everything that they share with the engine is in the crate `extension`, and the generated code for files is in `kernels`. `runtime/src/formats/tiny.rs` is a whole format in 200 lines, and shows how to write one.

| | Does |
|---|---|
| **A format** | Opens files, says what their columns are, splits them into parts, and turns the bytes of a part into batches of columns |
| **The engine** | Finds the files, decides which of them and which row groups are needed, fetches the bytes, and counts memory. It calculates functions of texts, and adds `filename`, folders, row numbers, and casts for files with other types |

A format also gets hints, such as conditions, a limit, or which rows can be the best ones. It can ignore them, because the engine looks at every row again.

## How a Parquet file is read

A Parquet file has **row groups**, where every column has its own **pages**. The **footer** at the end says where they are. An example with [TPC-H's tables](../development.md#data-and-tools):

```sql
SELECT sum(l_extendedprice) FROM 'lineitem.parquet'
WHERE l_orderkey < 600000 AND l_shipmode = 'MAIL' AND l_comment LIKE '%express%'
```

```
footer:  l_orderkey < 600000      → 5 of 49 row groups
fetch:   4 of 16 columns
filter:  l_orderkey, l_shipmode   → 85,954 of 614,400 rows
         l_comment                → 4,045 rows
read:    l_extendedprice, only in these rows
```

1. **Opening.** All footers are read before planning, unless there are [many files](#many-files). For local ones, [all threads do that](../research/20261228-reading-files.md#opening-many-local-files), and files with the same schema share it. They have the smallest and largest values, so row groups without a possible match are skipped, also for [joins](joins-and-subqueries.md). `min`, `max` and `count` can even come from the footers alone, if these say that their bounds are exact. If not, `min` and `max` at least [start with the best row groups](grouping-and-sorting.md), also next to a `count` that the footers do have.
2. **Looking for single values** (`parquet/search.rs`), for `x = 5`, `x IN (...)`, and joins with a small table. A Bloom filter says that a value certainly isn't in a row group, before anything else of it is read. If all pages of a column have codes, its dictionary says the same without decompressing the others, also for files without filters.
3. **Leaving out pages** (`parquet/index.rs`). If the file has a page index with several pages in a row group, that says how small and large the values of each page are. With all conditions of a query, it gives ranges of rows, and no column needs the pages without any of them. For `ORDER BY t LIMIT 10`, it also says which pages have the first rows.
4. **Fetching.** An IO task gets the needed columns of a row group and puts them into a queue, for [`ORDER BY` with `LIMIT`, `min` and `max`](grouping-and-sorting.md) the best ones first. One thread then processes the row group. If a file isn't in memory yet, [only the needed pages](#files-that-arent-in-memory) are read.
5. **Decompressing.** Each column goes through its pages on its own, and skips those without any needed row. Long stretches that didn't compress can be used where they are.
6. **Decoding,** for a **batch** of 2,048 rows at a time. Plain numbers can stay in the page. Codes come as runs, and short ones have [a loop of their own](../research/20261228-reading-files.md#runs-of-codes) in Rust (`Codes` in `parquet/src/column.rs`), because calling a kernel would take longer than the run. A string becomes 16 bytes, with an address in the page if it's long. So do bytes with a fixed length, which are a `BLOB`, unless the file says that they are a decimal, a UUID or an interval. A decimal with more than 18 digits is a number with 64 bits if the footers say that all values fit, and otherwise [looks like a string](overview.md#what-a-value-looks-like). Numbers that mean something else in memory are converted last, together with the bounds in the footer: milliseconds, and `UBIGINT`, which is stored as the number minus 2^63. That way, the order is the same as for other numbers, and only `front_end/unsigned.rs` has to know about it.
7. **Dictionaries.** If a page only has codes for the entries of a dictionary, a function such as `LIKE` can run once for each entry, and the codes look up its result.
8. **Nulls** aren't stored among the values. So a kernel moves these to their rows, unless the batch has no nulls.
9. **Lists** are stored as single values with two **levels** each, small numbers that say where a list starts and what's null. A kernel makes lists of them if they're needed. `cardinality(a)` only looks at the levels, and `a[2]`, `m['key']` or `5 = ANY(a)` only at the values, without making any lists. (`parquet/answers.rs`) Distances between vectors only need their numbers, and these stay in the page. (`parquet/vectors.rs`) Parquet can't say that all lists of a column have the same length, but the schema that programs with Arrow add to the footer can, and then it's a `FLOAT[768]`. (`parquet/arrow.rs`)
10. **Structs** aren't stored at all, only their fields, and each of these is a column. A level says how much of `a.b.c` is there. So [the planner sees a column for each field](overview.md#what-a-value-looks-like), and one that says whether the struct is there. That one is read from the levels of whatever field the query needs anyway (`parquet/present.rs`). A list of structs is a list for each field, a map is a list of keys and one of values, and all of these are made separately.

**Several threads can share a row group** (`parquet/parts.rs`). It has parts of 30,720 rows, and for everything after the reader, each of them is a [morsel](overview.md). Usually, one thread goes through all of them with the same decoders:

```
row group:   | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 |
one thread:    ────────────────────────────►
with help:     ────────────►  ───────►  ────►
```

- **Only if others have nothing to do,** it gives them its last parts, and each of these threads starts decoders of its own. If there are fewer row groups than cores, the other threads don't even start before that. And once everything is read and handed out, threads without work end, and one that needs help starts them again.
- **Only if it's worth it.** The thread looks every 4 batches how long it takes for its rows, and takes the faster one of the last two, because one of them may have opened a large page. A helper needs at least 200 µs of work, and twice as much as it takes to decompress the pages that its first row is in. Dictionaries also count.
- **For `ORDER BY t LIMIT 10`,** the parts with the best rows come first, if the file has a page index.

**In a session, a file is only opened again if it has changed** (`runtime/src/kept.rs`). Each script finds its files again, and compares their versions: for local ones, that's the size, the times and the number of the file, and for S3, what the listing says. What stays is what a format has found out, such as a footer, and of files on S3 also the small ones as a whole. That's limited to a sixteenth of the machine's memory. Local files themselves are never kept open, because then deleting one wouldn't free its place on the disk.

**They're opened while somebody still types.** Once the name of a local file is complete in a statement, another thread opens it, and keeps what it finds in the same place (`Beside` in `runtime/src/session.rs`). So the statement can start with that, and the tab key knows the columns. It never does that for anything on S3 or the web, because requests can cost money, and not for pipes, because they can only be read once. That also goes for views that use one of these.

**Folders such as `year=2024/` are columns,** and so is the name of the file as `filename`, which isn't a part of `*` (`runtime/src/file_columns.rs`). They come after the columns of the files, and each file has a single value for them. So they're known like the bounds in a footer, also for joins, `min` and `ORDER BY` with `LIMIT`. The names of all files decide about their types, or of those in folders that a filter needs.

**Each row also has a number that no other one has:** the file together with its place in a Parquet file, or with the byte where its line starts. That's a column as well, but without a name, and it's only made if a query has [random numbers](../../crates/compiler/src/front_end/random.rs).

With a filter about them, files that nothing needs [aren't even opened](../../crates/runtime/src/find.rs): one file of the table says what its columns are, then the optimizer moves the filter down to the table, also from outside of a view, and only the files that pass it are opened. That also works for conditions about several of them, such as `make_date(year, month, 1) >= DATE '2024-05-01'`. If the filter needs the value of a subquery or of a joined table, all files are opened, but only those that pass it are read.

### Files that aren't in memory

If it's known which rows of a row group are needed, only their pages are fetched. That's so if a page index or [an earlier part of the query](grouping-and-sorting.md#how-limit-min-and-max-avoid-work) says it. For local files, there are two more ways:

- **The key first** (`parquet/key_first.rs`). For `ORDER BY t LIMIT 10`, a file without an index for `t` gets one while it's read: first, only `t` is fetched, and the smallest and largest value of each 2,048 rows do the same as those of a page. Everything else is only fetched where a row can still be among the best ones. That's only worth it if everything else is at least twice as large as `t`.
- **Headers of pages** (`parquet/headers.rs`). Without an index, a file doesn't say where its pages start. But each header says how long its page is, so reading 8 KB for each of them is enough. That's only done if pages have at least 64 KB, and if less than half of the rows are needed. A dictionary is only fetched if one of the needed pages has codes.

```
t of a row group  →  which rows come before the bound  →  headers of url  →  pages of url with these rows
```

**Reading the key first starts slowly.** Each row group that's done makes the bound better. So if there's a filter, only as many are on their way as are done, and two more.

In memory, both would only cost time, because a page that nobody asks for isn't decompressed anyway. On S3, every read takes a while, so one request after the other would take longer than what it saves.

**Filters run one after the other,** and each one only gets the rows that are left. All conditions on numbers are one filter, and each one on text is its own. If few rows are left at the end, dictionary codes and plain numbers are picked one by one. Delta-packed ones are stored as differences, so all have to be decoded.

## Many files

Finding and opening thousands of small files takes much longer than anything else, above all on S3. So a query over a single path starts with the first files (`growing.rs`):

```
SELECT * FROM 's3://logs/*.csv' LIMIT 10

list    one page with 100 names
read    up to 32 files, which say what the columns are    → enough rows
```

- **The first files say what the columns are.** Nothing else is known about the others, so the query is planned as if they could have any values, and up to 4 billion rows.
- **The others come in chunks:** tables of their own with the same columns, which have whatever was found and opened in the meantime. All threads work on several of them at once. The files of a chunk leave the memory as soon as their rows were read. Their rows come in the order in which the files arrive, so without a `LIMIT`, that can change from run to run.
- **With a `LIMIT`,** nobody asks for the next chunk before the last one is done. How many files it has goes by the rows that were found so far, and without any, it's all of them.
- **If a later file doesn't fit, that's an error,** which says [what's different](../sql-semantics.md#files-that-arent-like-the-first-one). The query doesn't run again.
- **With `union_by_name`,** all files say together what the columns are. DuckDB opens all of them first. We start with a few if the query names its columns, all of these are there already, and the footers or a `LIMIT` make sure that nothing goes unnoticed. If a later file makes a type larger, or there's a value that doesn't fit, the query starts again with all of them (`Error::NeedsAllFiles`).

It's only for statements that read the files once. If the plan needs to know more, all files are opened before any of them is read. It also isn't used for `COPY`, for local files without a `LIMIT`, or if footers can answer more than the rows: `count(*)`, `min`, `max` and `ORDER BY` with `LIMIT` over Parquet files. Files of more than 512 KB with Parquet are opened first as well, because that's fast compared with reading them.

**A Parquet file can have another type for a column than the table, or not have it at all** (`parquet/converted.rs`). Then a generated cast comes between that file and the query, as for one side of a `UNION ALL`, and a missing column is a null constant there. It's the same one for all files with these types. Bounds from the footer are only used if both types are whole numbers, and a filter about a missing column leaves out the whole file.

**On S3, only folders that a filter needs are listed,** one level after the other: with `year = 2024 AND month = 5`, that's all years, the months of 2024, and one folder with files.

## Parquet files that nobody trusts

Whatever is in a file, it must [never make us use memory that isn't ours](../clarifications.md#parquet):

- **A page index is only a hint.** It isn't used if its pages aren't in order, or outside of their column. Each page still has a header of its own, which has to have as many rows as the index says. If a page is needed that wasn't read, that's an error.
- **When a footer or page is opened,** its sizes, counts, positions, encodings and bit widths are checked. A page can't ask for more memory than its compressed bytes could fill.
- **For each batch,** there have to be enough values, and codes have to be in the dictionary. For numbers, it's usually filled up with zeros instead, so that every possible code has an entry.
- **Generated code** checks where each string ends, and how far back zstd copies something. For Snappy, there are 64 KB of zeros before the output instead, which is as far as its kernels can reach.

If a check fails, the query gets an error with the file and the column.

## How JSON and CSV files are read

1. **The sample.** The [first 1,000 rows](../clarifications.md#json-and-csv) give the names and types of the columns, and show which bytes of a key to compare first.
2. **Splitting.** Each thread finds the lines in its own piece of 1 MB. A line that was cut is put together by whoever gets its last part. A CSV piece could start within quotes, so it waits until all pieces before it have been searched for them.
3. **Finding fields.** In CSV, a kernel marks all delimiters and line breaks with a bit each, and another one gets to a column by counting them. In JSON, a kernel searches 64 bytes at once for the needed keys, and only checks the commas and colons in between. After the last needed field, both go to the next line.
4. **Converting** a field, once something asks for it. If a value doesn't fit the type from the sample, the query fails. It always says which line is the first one like that: everything before it is still read, and nothing after it.

Fields that no filter needs are only searched for in the rows that are left, unless these are nearly all.

**JSON files that don't have an object in each line** are changed while they're read, so that they do (`lines/objects.rs`). They can be one large array, have objects over several lines, or several of them right after each other. The start of the file shows whether it's one of these.

```
file    [⏎··{⏎····"a": 1,⏎····"b": [2]⏎··},⏎··{"a": 3}]
lines   ····{·····"a": 1,·····"b": [2]···}⏎···{"a": 3}⏎
```

- **First, a kernel goes through each piece on its own.** It marks all brackets and strings, and counts how many brackets are open after it: once in case the piece starts within a string, and once in case it doesn't. That's nearly all of the work, and all threads do it at the same time.
- **Then it's known what comes before a piece,** as soon as all earlier ones were counted, as in CSV. Now the line breaks go to where objects end. Whatever is wrong between two objects stays there, so it's noticed like any other broken line.
- **Nothing moves,** so an error still says the right line and byte of the file.

**Options,** as in `read_csv('x.txt', delim = ';', nullstr = 'NA')`:

- **Such a function is a table with a long name** (`front_end/file_options.rs`). Its options are checked while parsing. After that, `read_csv('x.txt', delim = ';')` is what the table is called, up to where its files are searched for. So nothing in between has to know about options, and two uses with the same ones are the same table.
- **What a kernel can do is a setting of the format:** the delimiter, the quotes, names, and types with a parser of their own.
- **Everything else is a calculation over the text of the column** (`ReadAs`), which the front end puts in its place: formats for dates, `nullstr` in texts, and types such as `DECIMAL(30, 2)` or lists. So these become a part of the query's own kernels, and filters and joins see through them.

**Pipes** and `/dev/stdin` are read into memory first (`pipes.rs`), once for each path. They count towards the memory of every query that uses them.

**Compressed files** with gzip and zstd are decompressed on the way (`lines/compressed.rs`). Nobody can simply start in the middle of such a file, so there are four ways:

- **Small files are one piece.** Whoever gets a file decompresses it, and goes through its lines right after that. With thousands of them, that's as parallel as it gets, and nothing has to be set up for each one.
- **zstd files with many frames,** such as those from `COPY` and `pzstd`, are split at these. Finding them only takes a look at the header of each block.
- **A large file with gzip** is split anywhere, and [all threads decompress it](#one-large-file-with-gzip).
- **Any other large file gets a thread of its own,** which decompresses it from start to end and passes on what comes out. All others look for lines and fields in there. That's also so for gzip if there are at least half as many large files as threads, because it takes less CPU time.
  **If the others have to wait for it, and it's zstd,** up to five threads [share the work](#one-large-frame-of-zstd).

**gzip has two steps** ([`deflate.rs`](../../crates/kernels/src/generate/deflate.rs)), also for pages of Parquet files:

1. **Decoding** makes a token of 8 bytes in each step: up to three literals, and maybe a copy after them. It has no branches, because nobody can guess what comes next, and doesn't touch the output.
2. **Copying** turns tokens into bytes.

Decoding mostly waits for tables. So it works at five places of a block at once, although nobody knows where a code starts in the middle of it: whoever starts anywhere is wrong at first, but falls into step after 5 to 20 tokens. A part counts from the first place on that the one before it also gets to.

A piece is a part of the compressed file, because only the number of these is known in advance. A few bytes can stand for very many, so what comes out of a piece is passed on in **chunks**, usually of up to 2 MB.

### One large file with gzip

A piece has all blocks that start in it (`lines/blocks.rs`). Two things are missing for a thread that gets one:

- **Where its first block starts.** It searches for something that looks like one: a few bits that have to fit together, and then the description of the codes. That's nearly always right, but it can also be a block of another file that's stored in this one. So it only counts if the piece before has ended exactly there. If not, the piece starts again.
- **The last 32 KB before that,** which copies can refer to. Decoding doesn't need them, but copying does. So right after decoding, each thread finds out where its own last 32 KB come from: it goes through its tokens with 16 bits for each byte, which are either the byte or its place in the 32 KB before, and keeps only the end of that. Then the next thread can go on as soon as this one knows what's before its own piece, and doesn't have to wait for the copying.

```
thread 1    search ─ decode 0 ─┤ last bytes? ├─ copy ─ lines and rows ───┤
                                             ↓ the last 32 KB
thread 2      search ─ decode 1 ─┤ last bytes? ├─ copy ─ lines and rows ───┤
                                               ↓ the last 32 KB
```

**That takes 40% more CPU time for decompressing,** so it's only done if it helps: if the thread before isn't done yet, and if the time for lines and rows is so short that decompressing one piece after the other couldn't keep up.

Files with many others in them, such as from `bgzip`, are the easy case, because nothing refers to what's before one of them. The checksum of each file in there is put together from all threads that had a part of it.

### One large frame of zstd

`zstd` writes a single frame, where each block can copy bytes from up to 8 MB before it. So its output can only be made in order. But everything else can be done for each block on its own (`lines/one_frame.rs`):

```
this thread    reads the file, and cuts it into groups of four blocks
up to 3        decode literals and sequences, and prepare the copies
one            copies, in order
this thread    the checksum, and pieces for whoever looks for lines
```

- **Preparing copies** (`zstd/prepared.rs`) means: which distance each of them has, and that none is longer than two vectors or overlaps with itself. So whoever copies has nothing left to decide or to check, and is twice as fast.
- **Two things come from earlier blocks.** Tables can be older ones, and a look at each block tells which (`Earlier`). The last three distances are only known after the first few sequences, so until then, these stay as they are.
- **It starts within a file,** once the first pieces have shown that all threads together go through the lines faster than one thread decompresses. So a query with much to do for each row stays with one thread.
- **At most 14 groups are on their way,** each with 512 KB of output. That's what is lost if a `LIMIT` has enough, and they count towards the memory limit with 4 MB each.

## IO next to processing

- **Local files** are used in place if they're cached, and otherwise read into a buffer.
- **A budget** limits how much is fetched but not processed yet, to 1 GB by default. It starts small and then grows, so a query that stops early doesn't read far ahead.
- **On S3,** it's all there from the start, unless there's a `LIMIT`, to keep the network busy. How many requests run at once [depends on their size](../../crates/runtime/src/web/pace.rs), because small ones mostly wait. If one takes unusually long, a second one races it.
- **From other servers,** as in `'https://example.com/x.parquet'`, it works in the same way, but with at most 16 requests at once. Not all of them can send a part of a file. Then it's sent as a whole and kept in memory, which counts towards the query (`web/files.rs`).

## What's decided while the query runs, and from what

- **Order of filters:** measured time per removed row
- **Asking Bloom filters and dictionaries:** whether at least one in 16 row groups could be left out so far. On S3, only for row groups that need 1 MB or more
- **Sharing a row group:** threads without work, the time for its rows so far, and the size of its pages
- **Using a page index:** the same, if it leaves out at least an eighth of the rows of a row group
- **Looking for pages by their headers:** size of the column and of its first pages, and how many rows are needed
- **Filtering first, or in one loop with the rest:** rows left in earlier batches. With text, JSON and CSV, it's always first
- **Picking single values:** encoding, and number of rows left
- **A function once per dictionary entry or per row:** size of the dictionary, and values needed so far
- **Variant for Snappy and zstd:** a look at some of the data
- **Decompressing a piece of a gzip file before it's known what comes before it:** how long decompressing took so far, and how long everything else did

## What's compiled at runtime

| Kernels for | One for each |
|---|---|
| Dictionary codes, delta-packed numbers | Bit width, and size of the values |
| Strings | Way to store them, such as lengths first |
| Decimals stored as bytes | How many bytes, and size of the values |
| Intervals, bytes with a fixed length, such as UUIDs | - |
| Nulls, and picking values | Size of the values |
| Snappy | Short, medium or long pieces, or sorted numbers |
| zstd | Step, blocks at once, and kind of data. For copies that were prepared, whether to fetch ahead |
| gzip | Step, places at once, and whether most copies are long |
| Lists | Bit width of the levels, and type of the values |
| Keys in JSON | Length, and how to compare them, but not their names |
| CSV | Delimiter, and quote |
| Brackets in JSON | Nothing, there's a single one |
| Values in JSON and CSV | Type |

**The first thread that needs one of these generates it,** because only the page says how many bits a value has. Then all threads and queries share it until the process ends.

**Others belong to one query:** filters, functions such as `LIKE`, finding columns in CSV, and paths within JSON. Filters have versions with and without nulls, and for when few rows pass.

`SELECT sum(l_quantity) FROM 'lineitem.parquet'` needs four, as `asmsql --timing` shows: for Snappy, codes with 6 bits, the sum, and the result.

**Plain Rust** makes the tables for zstd and gzip, and reads footers, page headers, repeated codes, which rows are null, and unusual values.

## What must never break

- **Kernels may read 128 bytes after the end of a page.** These have to be readable, and must not be from another file.
- **The smallest and largest values in a footer are only bounds.** Long texts can be cut off, and some writers don't mention `NaN`. Nobody checks them, so wrong ones give wrong results. Sizes of memory must never come from them.
- **Strings point into pages,** and are only valid until the next batch, unless they're copied.
- **Nothing is read twice.** Rows that were removed never come back.
- **A format reads each row group that's needed exactly once, and no other one.** What the engine knows about the others can be a part of the result already. Nobody would notice a row group that was lost while they are sorted, so Parquet checks that none is left.
- **Rows that are left out still count.** Later parts of a query find rows again by the number of their morsel and their place in there, so a reader says how many it skips (`PassOn::skip_rows`).
- **Every part has a number, in the order of the file,** also those without any needed rows. A `LIMIT` and everything else that keeps the order waits for all of them.
- **The order of filters never decides whether a query fails.** One that fails waits for the others, which may remove that row.

## What it can't do well

- **A row group with a single page for each column,** as DuckDB writes them, is hardly ever shared, because every thread would have to decompress all of it.
- **Two ranges with `OR`** are only known as the range around both, when row groups and pages are left out.
- **Columns with lists** are always fetched as a whole, because a page doesn't say how many values its rows have.
- **JSON and CSV have no statistics,** so no part can be skipped.
- **A large file with gzip that only has a single block** is decompressed by a single thread, but hardly any program makes these. For zstd, a single frame gets at most about 3.5 times as fast.
- **If another program shortens a local file,** the process crashes.

## Where things are

- `crates/extension/src/`: `format.rs`, `table.rs`, `reader.rs`, `batch.rs`, `wanted.rs`, `best.rs`, `fetch.rs`
- `crates/runtime/src/`: `file_table.rs`, `from_file.rs`, `skipping.rs`, `growing.rs` for everything around formats
- `crates/parquet/src/`: reading Parquet files
- `crates/lines/src/`: reading CSV and JSON files
- `crates/runtime/src/`: `formats.rs`, `broken.rs`, `web/`, `s3/`, `storage.rs`, `schedule.rs`, `batch.rs`, `order.rs`, `kernels.rs`
- `crates/kernels/src/`: Snappy, zstd and gzip, and all kernels for files in `generate/`, such as `decode.rs` and `levels.rs` for Parquet, and `lines/` for CSV and JSON
- `crates/runtime/tests/broken/`: broken files
