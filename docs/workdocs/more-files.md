# More kinds of files

A part of step 12 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29. Parts 1 to 3 are done.

**Goal:** the files that people really have can be read as they are.

| File | Today | DuckDB 2.0.1 |
|---|---|---|
| 10,000 small files on S3 with `LIMIT 10` | Reads all of them | Reads a few |

## 1. Compressed CSV and JSON

**Done, the simple way.** How it works is in the page on [reading files](../architecture/reading-files.md#how-json-and-csv-files-are-read), how fast it is in the [research notes](../research/20261228-reading-files.md#compressed-csv-and-json), and what others do in the [note on semantics](../sql-semantics.md#json-and-csv-files).

**Left for later:**

- **Several threads for one gzip file.** Today, a single one decompresses it and decides how long that takes, 0.9 s for 773 MB. A thread can start in the middle by guessing where a block begins, and notes what it can't know yet: "the byte that was 5,000 before here". Once the part before it is done, these are filled in. [Pugz](https://arxiv.org/abs/1905.07224) was the first to do that, but only for ASCII texts. [rapidgzip](https://arxiv.org/abs/2308.08955) can do it with any file: it keeps wrong guesses in a cache, where nobody asks for them. It says that it's 55 times as fast as `gzip` with 128 cores. Read both before building.
- **A kernel for gzip's Huffman codes,** like the one for zstd. Decompressing is about 75% of the CPU time, so it could help with many small files.

## 2. Columns from folder names

**Done.** How they're read is in the page on [reading files](../architecture/reading-files.md#how-a-parquet-file-is-read), and what others do in the [note on semantics](../sql-semantics.md#folders). `--no-folders` turns them off.

- **A filter only opens the files that it needs,** also if it's about several folders at once, such as `year * 100 + month > 202410`. All paths have to be listed for that.
- **Left for part 4:** folders on S3 that can't match are still listed, because the types of the columns go by all names.

## 3. JSON arrays, and objects over several lines

**Done.** How it works is in the page on [reading files](../architecture/reading-files.md#how-json-and-csv-files-are-read), how fast it is in the [research notes](../research/20261228-reading-files.md#json-without-an-object-in-each-line), and what others do in the [note on semantics](../sql-semantics.md#json-and-csv-files).

## 4. Planning with only a few files

With many files, all of them are opened before planning, to know their columns, rows, and smallest and largest values. On S3, that takes [most of the time](../research/20261228-s3.md) of short queries.

- **The first few files decide the columns.** The others are opened while the query runs. If one of them has other types, that's a clear error, or a cast where nothing gets lost.
- **A `LIMIT` without an order stops** as soon as it has enough rows, and never opens the rest.
- **How many rows there are** is estimated from the size of the files. For joins, that's enough to choose a plan, which can still change while the query runs.
- **What needs all footers** still gets them: `ORDER BY` with `LIMIT`, `min`, `max` and `count`. That's decided after planning with the first ones.

**Several tables at once:** all files of all tables are opened at the same time, up to the limit for connections.

## Tests

- **S3** with the fake server, which counts requests and bytes.

## Measure

- `LIMIT 10` over 10,000 files with a delay of 30 ms for each request.
