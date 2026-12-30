# More kinds of files

What's left of them, for step 13 of the [action plan](../current_status.md#action-plan). Everything else is done: [compressed files, JSON arrays](../architecture/reading-files.md#how-json-and-csv-files-are-read), [folders](../architecture/reading-files.md#how-a-parquet-file-is-read), and starting with [the first of many files](../architecture/reading-files.md#many-files).

- **Several threads for one gzip file.** Today, a single one decompresses it and decides how long that takes, 0.9 s for 773 MB. A thread can start in the middle by guessing where a block begins, and notes what it can't know yet: "the byte that was 5,000 before here". Once the part before it is done, these are filled in. [Pugz](https://arxiv.org/abs/1905.07224) was the first to do that, but only for ASCII texts. [rapidgzip](https://arxiv.org/abs/2308.08955) can do it with any file: it keeps wrong guesses in a cache, where nobody asks for them. It says that it's 55 times as fast as `gzip` with 128 cores. Read both before building.
- **A kernel for gzip's Huffman codes,** like the one for zstd. Decompressing is about 75% of the CPU time, so it could help with many small files.

How fast it is today is in the [research notes](../research/20261228-reading-files.md#compressed-csv-and-json). The files to measure with are in `local/experiments/compressed`.

## Left out

`read_csv`, `read_json` and `read_parquet` have the options that people use most, and files can have different columns or be on any server. What's still missing:

- `escape` that's different from `quote`, and delimiters with several bytes. Both need another kernel.
- `skip` for compressed files.
- `ignore_errors` for JSON, and for types without a parser of their own, such as `DECIMAL(30, 2)`.
- Rare options: `comment`, `encoding`, `normalize_names`, `hive_types`, `file_row_number`, `records` and `store_rejects`.
- With `union_by_name`, lists and structs next to JSON or to a single value, and decimals with more than 18 digits next to other numbers. These are errors.
- URLs with a user and a password, other headers, and proxies.
