# More kinds of files

A part of step 12 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29, and not built yet. The four parts don't depend on each other.

**Goal:** the files that people really have can be read as they are.

| File | Today | DuckDB 2.0.1 |
|---|---|---|
| `logs.csv.gz`, `logs.json.gz`, `logs.csv.zst` | "there is no table" | Works |
| `events/year=2024/month=02/a.parquet` | Works, but there's no column `year` | `year` and `month` are columns |
| A JSON file with one large array, `[{...}, {...}]` | A clear error | Works |
| JSON objects over several lines | A clear error | Works |
| 10,000 small files on S3 with `LIMIT 10` | Reads all of them | Reads a few |

## 1. Compressed CSV and JSON

**What makes it hard:** gzip is one long stream, in which everything can refer to the 32 KB before it. So a single thread has to go through all of it, and all others wait. DuckDB does it like that.

1. **First, the simple way:** one thread decompresses and passes on pieces of 1 MB, and the others look for lines and fields. That's much of the work already, above all for JSON. With several files, each of them has its own thread for that.
2. **Then several threads for one gzip file.** A thread can start in the middle by guessing where a block begins, and notes what it can't know yet: "the byte that was 5,000 before here". Once the part before it is done, these are filled in. [Pugz](https://arxiv.org/abs/1905.07224) was the first to do that, but only for ASCII texts. [rapidgzip](https://arxiv.org/abs/2308.08955) can do it with any file: it keeps wrong guesses in a cache, where nobody asks for them. It says that it's 55 times as fast as `gzip` with 128 cores. Read both before building.
3. **zstd** often has several frames that can be decompressed at the same time, for example from `pzstd`. For a single one, it's the simple way.

**Our own code for that:** zstd is there already, for Parquet. gzip needs a kernel for its Huffman codes, like the one for zstd. It's also a codec of Parquet files, which would work with that as well.

**The sample** for names and types only decompresses the start of a file. What a file contains goes by its name (`.gz`, `.zst`), and if that says nothing, by its first bytes.

## 2. Columns from folder names

`year=2024/month=02/` makes `year` and `month` columns of all files in there, as Spark, Hive and DuckDB write them.

- **They come after the columns of the file,** also in `SELECT *`, as in DuckDB.
- **Types:** whole numbers or dates if all values in the paths are, and text otherwise. With `month=1` and `month=02`, DuckDB takes text for `month`, because `02` isn't how a number is written.
- **`__HIVE_DEFAULT_PARTITION__`** is null, and `%20` is a space.
- **A filter only opens the files that it needs,** like one about `filename`. On S3, it also doesn't list folders that can't match, so that a day out of ten years takes one request for the list, and not hundreds.
- **For each file, it's a constant.** So groups by `year` need no hash table within a file, and joins with a calendar skip files.
- **If the file has a column with the same name,** see what DuckDB does. An option turns all of it off.

## 3. JSON arrays, and objects over several lines

Today, a line break is always the end of an object. For these files, the end is where the braces are closed again, outside of texts.

- **A kernel marks quotes, braces and brackets** in 64 bytes at once, as [simdjson](https://arxiv.org/abs/1902.08318) does, and counts how deep it is. That's more work than looking for line breaks, so it's only used if the sample says that the file is like that.
- **Several threads:** a piece in the middle doesn't know whether it starts within a text, or how deep. The same goes for CSV with quotes, where each piece waits until all before it have been searched. That's one pass that only counts, and it's fast.
- **After that, everything is as it was,** except that line breaks within an object count as spaces.
- **Several objects without anything between them,** and `[]`, work as well. A broken array is an error, also if it ends too early.

## 4. Planning with only a few files

With many files, all of them are opened before planning, to know their columns, rows, and smallest and largest values. On S3, that takes [most of the time](../research/20261228-s3.md) of short queries.

- **The first few files decide the columns.** The others are opened while the query runs. If one of them has other types, that's a clear error, or a cast where nothing gets lost.
- **A `LIMIT` without an order stops** as soon as it has enough rows, and never opens the rest.
- **How many rows there are** is estimated from the size of the files. For joins, that's enough to choose a plan, which can still change while the query runs.
- **What needs all footers** still gets them: `ORDER BY` with `LIMIT`, `min`, `max` and `count`. That's decided after planning with the first ones.

**Several tables at once:** all files of all tables are opened at the same time, up to the limit for connections.

## Tests

- **Compressed files** from gzip, pigz, zstd, pzstd and Python, with several members or frames, empty ones, and ones that are cut off. Broken ones like all [files that nobody trusts](../clarifications.md#parquet).
- **Folders** against DuckDB: missing keys, other orders, special characters, and filters on them with subqueries and joins.
- **JSON:** the random tests for lines, written as arrays and over several lines, with pieces of a few bytes.
- **S3** with the fake server, which counts requests and bytes.

## Measure

- gzip and zstd against DuckDB, for one large file and for a hundred small ones, with 1 and 8 cores.
- JSON arrays against the same objects in lines.
- `LIMIT 10` over 10,000 files with a delay of 30 ms for each request.
