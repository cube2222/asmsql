# Files with different columns, and files from `https://`

What's left of step 12 of the [action plan](../current_status.md#action-plan). The options of `read_csv`, `read_json` and `read_parquet` are done, and how they work is in [reading files](../architecture/reading-files.md#how-json-and-csv-files-are-read).

## `union_by_name`

`read_parquet('x/*.parquet', union_by_name = true)`, also for CSV and JSON, and as a flag of the command-line tool. Until then, it's an error that says so. Columns are matched by name, a missing one is null, and types get larger where they differ. Columns come in the order in which they first appear.

- **Parquet:** the type of a column is the one that a `UNION` of the files would have. Files with another type already get a cast (`parquet/converted.rs`), so what's new is only a column that isn't there, as `InFile::Missing`, which becomes a null constant.
- **CSV and JSON:** all files are sampled, and not only 32. Columns that a file doesn't have are null already.
- **Going further than DuckDB,** which opens all files before it starts, even with a `LIMIT`: a query that names its columns can start with the first files. If a later one has a larger type for one of them, it starts again with all files (`Error::NeedsAllFiles`). That's fine here, because the user has asked for files that differ. `SELECT *` needs all of them first.
- **The errors about files that differ** should then suggest the option (`ADVICE` in `parquet/converted.rs`).

## `https://`

Single files and lists of them, without wildcards. It should share as much as possible with S3: requests for ranges, retries, a second try for slow parts, and the budget. A server that doesn't support ranges, or doesn't say how large a file is, sends the file as a whole. The tests need a local server, like the one for S3.

## Parquet columns with UUIDs

They fail for now, so `SELECT *` and `DESCRIBE` fail for the whole file. They should become text in the usual form, like what `uuid()` returns. Reading them is a new kind of value next to intervals (`parquet/wide.rs`), with a kernel like the one in `text/uuid.rs`. The rest is what makes it more than a small fix: the file has 16 bytes where the query has 36 characters. So whatever compares a constant with the file has to convert it first, or filters return wrong results: statistics, the page index, dictionaries and Bloom filters. The order is the same in both forms, so all of them can be used.

## Options that are left out

- `escape` that's different from `quote`, and delimiters with several bytes. Both need another kernel.
- `skip` for compressed files.
- `ignore_errors` for JSON, and for types without a parser of their own, such as `DECIMAL(30, 2)`.
- Rare ones: `comment`, `encoding`, `normalize_names`, `hive_types`, `file_row_number`, `records`, and `store_rejects`.
