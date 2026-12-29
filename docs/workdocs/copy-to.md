# Writing files with `COPY TO`

A part of step 12 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29, and not built yet.

**Goal:** the result of a query can go to a Parquet, CSV or JSON file, on all cores, and without all of it being in memory.

```sql
COPY (SELECT * FROM 'logs/*.json' WHERE status = 500) TO 'errors.parquet';
COPY my_view TO 'result.csv' (DELIMITER ';', HEADER false);
```

## What others do

| | PostgreSQL | DuckDB | DataFusion |
|---|---|---|---|
| Formats | CSV and text | CSV, JSON, Parquet, and more | The same three |
| How the format is chosen | An option | An option, or how the name ends. `.csv.gz` is compressed | `STORED AS`, or how the name ends |
| A name with another ending | - | CSV | Error |
| An existing file | Replaced | Replaced | Replaced |
| What's returned | `COPY 3` | The number of rows | The number of rows |
| Null, and an empty text, in CSV | Nothing, and `""` | The same | Both are nothing |
| `NaN` in JSON | - | `NaN`, which isn't JSON | `null` |
| Decimals in JSON | - | `1.50` becomes `1.5` | `1.50` |
| Folders such as `year=2024/` | - | `PARTITION_BY`. An error if there's something in the folder | `PARTITIONED BY` |

Tried with DuckDB 2.0.1, DataFusion 56 and PostgreSQL 18.7. PostgreSQL's replacing of files is from its documentation.

**What we do where they differ:** another ending is an error unless there's a `FORMAT`, because a typing mistake is likelier than a CSV file called `.abc`. Null and empty texts stay different in CSV, although [we read both as null](../clarifications.md#json-and-csv). `NaN` becomes `null` in JSON, so that others can read it, and decimals keep all their digits.

**DuckDB is fast at this,** with all cores: `lineitem` at scale factor 1 takes 2.3 s of CPU time as Parquet, 3.2 as CSV, and 4.7 as JSON, next to other jobs. The time on the clock was several times that, probably because of the disk here.

## How it runs

1. **Each thread encodes what it has just calculated.** The result isn't collected first. For Parquet, a thread fills row groups of its own, and for CSV and JSON blocks of text.
2. **One task writes the blocks in order,** while the others go on. Rows keep the order of the file, or of the `ORDER BY`, like any other result. If a thread is far ahead, it waits, so that memory stays limited.
3. **The file gets another name while it's written,** in the same folder, and its real one at the end. So a query that fails leaves the old file as it was. ([Decision](../clarifications.md#writing-files)) The other name is removed after an error, and when the query is cancelled. That's not possible for things that aren't files, such as `/dev/stdout`, which are written directly.
4. **It returns the number of rows.**

**A query can read the file that it replaces,** as in `COPY (SELECT DISTINCT * FROM 'a.csv') TO 'a.csv'`, because the old one stays there until the end.

## Where we go further

- **Generated encoders,** as for reading. One kernel for each query writes a row of CSV or JSON: names of fields and delimiters are constants in it, and numbers, dates and texts use the code of `concat` and `to_json`. We know from the statistics that a column has no nulls, or how many digits a number has at most.
- **Each column chunk gets the encoding that suits it.** The first rows of a row group are encoded in several ways, and the smallest result that's fast to read wins: dictionaries, differences for sorted numbers and timestamps, or splitting the bytes of floats. DuckDB and others mostly use dictionaries, and plain values otherwise.
- **Files that are fast to read, also for others:** row groups of about 122,880 rows, exact smallest and largest values, a page index, and Bloom filters where a dictionary doesn't fit.
- **Copying Parquet to Parquet** could take over pages as they are, if a column stays the same and no row is left out. That's for later.

**Our own hashes:** rows of a grouping come in the order of their hashes. If such a file is read by another query, its [first part](../../crates/compiler/src/hash.rs) uses the same ones, and grouping could get slow. So a file must not have that order, or that order must not matter.

## What has to work

- **Types:** everything that a result can have. Lists in Parquet and JSON, and as text in CSV. Intervals and large decimals in Parquet as their own types. Small and unsigned integers as what they were, once [these are there](unsigned-integers.md).
- **Options:** `FORMAT`, `HEADER`, `DELIMITER`, `NULL`, `QUOTE`, `COMPRESSION`, and `ROW_GROUP_SIZE`. Any other one is an error.
- **Compression:** Snappy by default for Parquet, as in the others, and zstd or none as an option. gzip and zstd for CSV and JSON. We only have our own code for decompressing so far, so this is the largest part. Snappy gets a kernel of our own. For zstd, see first how far a simple version of our own gets.
- **`PARTITION_BY`,** which writes a folder for each value.
- **S3,** in parts that are uploaded at the same time, tested with the fake server.

## Steps

1. The statement, CSV and JSON, in order, with memory that stays limited, and the change of names at the end.
2. Parquet with plain values, dictionaries, statistics and Snappy.
3. The other encodings, zstd and gzip, the page index and Bloom filters.
4. `PARTITION_BY`, and S3.

**Tests:** all random tables of the tests are written and then read again, by us and by DuckDB, and Parquet also by PyArrow. Texts with quotes, delimiters, line breaks and bytes that aren't UTF-8. Queries that fail or get cancelled in the middle, a full disk, folders that aren't there, and files that nobody may write.

**Measure:** `lineitem` in all formats against DuckDB and DataFusion, to `/dev/null` and to memory, so that the disk doesn't matter. Also how large the files are, and how fast each engine reads them.
