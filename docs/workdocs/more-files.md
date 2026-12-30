# More kinds of files

What's left of them, for step 13 of the [action plan](../current_status.md#action-plan). Everything else is done: [compressed files, JSON arrays](../architecture/reading-files.md#how-json-and-csv-files-are-read), [folders](../architecture/reading-files.md#how-a-parquet-file-is-read), and starting with [the first of many files](../architecture/reading-files.md#many-files).

Compressed files are done, too. What's left there is in the [research notes](../research/20261228-reading-files.md#compressed-csv-and-json), and the files to measure with are in `local/experiments/compressed`.

## Left out

`read_csv`, `read_json` and `read_parquet` have the options that people use most, and files can have different columns or be on any server. What's still missing:

- `escape` that's different from `quote`, and delimiters with several bytes. Both need another kernel.
- `skip` for compressed files.
- `ignore_errors` for JSON, and for types without a parser of their own, such as `DECIMAL(30, 2)`.
- Rare options: `comment`, `encoding`, `normalize_names`, `hive_types`, `file_row_number`, `records` and `store_rejects`.
- With `union_by_name`, lists and structs next to JSON or to a single value, and decimals with more than 18 digits next to other numbers. These are errors.
- URLs with a user and a password, other headers, and proxies.
