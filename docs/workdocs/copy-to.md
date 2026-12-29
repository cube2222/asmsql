# Writing files with `COPY TO`

A part of step 12 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29. Steps 1 to 4 are built, and how they work is in [writing files](../architecture/writing-files.md).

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

**For CSV and JSON, the query returns lines.** `COPY (SELECT a, s FROM t) TO 'x.csv'` runs the same as `SELECT a || ',' || csv(s) || '\n' FROM (SELECT a, s FROM t)`, where `csv` adds quotes if a text needs them. For JSON, it's `json_object('a', a, 's', s) || '\n'`. The first design had a kernel of its own for that, but `concat` already is that kernel: it has names and delimiters as constants, goes by the statistics, and calculates functions of texts from dictionaries only once for each entry. All 16 columns of `lineitem` take 0.95 s of CPU time that way, with reading them.

1. **Rows aren't collected** if they can be used right away: those of a table or a join that nothing sorts or groups. Each thread copies its lines into blocks of 1 MB. All other results are only known at the end and are in memory anyway, so several threads then turn them into blocks.
2. **The blocks are written in order,** by whichever thread has the next one, so there's no task of its own for that. Meanwhile, the others go on. Once 256 MB are waiting, a thread that's ahead waits as well. It never waits for a part of the table that no thread has started yet, because nobody may be left for it then.
3. **The file gets another name while it's written,** in the same folder, and its real one at the end. So a query that fails leaves the old file as it was. ([Decision](../clarifications.md#writing-files)) The other name is removed after an error, and also if the process is told to end.
4. **Things that aren't files,** such as pipes, are written directly. A few queries run a second time in another way if the first one fails, and what's in a pipe can't be taken back. So if something in the query can fail, its rows are collected there.
5. **It returns the number of rows,** except for `/dev/stdout`, where only the rows go.

**A query can read the file that it replaces,** as in `COPY (SELECT DISTINCT * FROM 'a.csv') TO 'a.csv'`, because the old one stays there until the end.

## Where we go further

- **Generated encoders,** as for reading. One kernel for each query writes a row of CSV or JSON, see above. We know from the statistics that a column has no nulls, or how many digits a number has at most.
- **Each column chunk gets the encoding that suits it.** The first rows of a row group are encoded in several ways, and the smallest result that's fast to read wins: dictionaries, differences for sorted numbers and timestamps, or splitting the bytes of floats. DuckDB and others mostly use dictionaries, and plain values otherwise.
- **Files that are fast to read, also for others:** row groups of about 122,880 rows, exact smallest and largest values, a page index, and Bloom filters where a dictionary doesn't fit.
- **Copying Parquet to Parquet** could take over pages as they are, if a column stays the same and no row is left out. That's for later.

**Our own hashes:** rows of a grouping come in the order of their hashes. If such a file is read by another query, its [first part](../../crates/compiler/src/hash.rs) would use the same ones, and grouping could get slow. So for `COPY`, they depend on which versions of which files are read: the size and the time of the last change, or the ETag on S3. A fixed other seed wouldn't be enough, because a statement can read what it has written before.

## What has to work

- **Types:** everything that a result can have. Lists in Parquet and JSON, and as text in CSV. Intervals and large decimals in Parquet as their own types. Small and unsigned integers as the larger types that they have here, and `UBIGINT` as itself.
- **Options:** `FORMAT`, `HEADER`, `DELIMITER`, `NULL`, `QUOTE`, `COMPRESSION`, `ROW_GROUP_SIZE` and `PARQUET_VERSION`. Any other one is an error.
- **Compression:** Snappy by default for Parquet, as in the others, and zstd or none as an option. gzip and zstd for CSV and JSON. We only have our own code for decompressing so far, so this is the largest part. Snappy gets a kernel of our own. For zstd, see first how far a simple version of our own gets.
- **`PARTITION_BY`,** which writes a folder for each value. With `OVERWRITE_OR_IGNORE`, there can be something in the folder already, and with `WRITE_PARTITION_COLUMNS`, the files also have the columns that their names say.
- **S3,** in parts that are uploaded at the same time, tested with the fake server.

## Steps

1. **Done:** the statement, CSV and JSON, in order, with memory that stays limited, and the change of names at the end.
2. **Done:** Parquet with plain values, dictionaries, statistics and Snappy.
3. **Done:** `PARTITION_BY`, for all three formats.
4. **Done:** zstd for Parquet, and gzip and zstd for CSV and JSON.
5. **Done:** the other encodings, which are differences with few bits, texts with their lengths first, and splitting the bytes of floats.
6. **Done:** the page index.
7. **Done:** Bloom filters.
8. **Done:** S3.

**To measure on real S3,** which isn't possible here:

- How fast is it compared with DuckDB and with writing to a disk and uploading with `s5cmd`, for one large file and for 10,000 small ones?
- Is 8 MB a good size for a part, and is it right to send as many bytes at once as for reading? That formula was measured for downloads.
- Do slow parts need a second try at the same time, as for reading? Today, they're only repeated after 5 seconds without an answer.
- Does finishing a very large file take longer than these 5 seconds without a sign of life?
- How long does it take until an upload has started? The query waits for that, probably about 30 ms.
- Does S3 answer `503 Slow Down` for thousands of small files?
- Does it work with a bucket in another region, and with an empty file, which has a single empty part?

**Tests:** all random tables of the tests are written and then read again, by us and by DuckDB, and Parquet also by PyArrow. Texts with quotes, delimiters, line breaks and bytes that aren't UTF-8. Queries that fail or get cancelled in the middle, a full disk, folders that aren't there, and files that nobody may write.

**Measure:** `lineitem` in all formats against DuckDB and DataFusion, to `/dev/null` and to memory, so that the disk doesn't matter. Also how large the files are, and how fast each engine reads them.

## Results so far

`lineitem` at scale factor 1, read from a Parquet file and written to memory (JSON to `/dev/null`), on the Graviton5 with 8 cores, next to other jobs. CPU time, and the time on the clock:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| CSV | 4.0 s, 1.8 s | - | 1.2 s, 0.65 s |
| JSON | 5.4 s, 2.3 s | - | 1.1 s, 0.45 to 0.7 s |
| Parquet | 2.9 s, 1.1 s | 3.1 s, 1.8 s | 1.6 s, 0.7 s, or 1.2 s, 0.5 s with `v2` |
| Size of the Parquet file | 205 MB, or 163 MB with `PARQUET_VERSION v2` | 154 MB, with zstd | 204 MB, or 160 MB with `v2` |

With partitions, to memory (CPU time, and the time on the clock):

| | DuckDB | Ours |
|---|---|---|
| CSV, by `l_shipmode` (7 files) | 4.8 s, 1.7 s | 1.6 s, 0.5 s |
| CSV, by the year (7 files) | 4.7 s, 1.5 s | 1.5 s, 0.55 s |
| Parquet, by `l_shipmode` | 3.7 s, 1.7 s | 1.9 s, 0.75 s |
| CSV, by `l_suppkey` (10,000 files) | 12.0 s, 6.9 s | 2.9 s, 1.9 s |
| Parquet, by `l_suppkey` | Not measured | 6.1 s, 4.2 s |

Compressed, to memory (CPU time, time on the clock, and size):

| | DuckDB | Ours |
|---|---|---|
| CSV with gzip | 50 s, 36 s, 225 MB | 4.7 s, 1.6 to 2.8 s, 267 MB |
| CSV with zstd | 7.7 s, 4.1 s, 237 MB | 4.4 s, 1.1 to 1.7 s, 240 MB |
| Parquet with zstd | 3.6 s, 1.4 s, 149 MB | 2.3 s, 1.1 s, 148 MB |
| The same with `PARQUET_VERSION v2` | 3.2 s, 0.9 s, 138 MB | 1.7 s, 0.9 s, 137 MB |

The first million rows as CSV have 128 MB. Both tools ran with one thread:

| | Size | CPU time for compressing |
|---|---|---|
| `gzip -1`, `-3`, `-6` | 47.2, 42.7 and 37.4 MB | 0.9, 1.7 and 4.3 s |
| Our gzip | 44.5 MB | About 0.6 s |
| `zstd -1`, `-3`, `-6` | 41.3, 39.5 and 36.1 MB | 0.4, 0.6 and 1.6 s |
| Our zstd | 39.9 MB | About 0.6 s |

- **So a simple version is good enough:** both look for copies like a fast level of zstd, in plain Rust. Ours for a single file is our total without reading and making lines, so it's only an estimate.
- **There are no levels.** One like `zstd -1` only saved 5% of the time, for files that were 2% larger.
- **DuckDB compresses CSV with one thread.** That's why it takes 36 s with gzip.
- **`PER_THREAD_OUTPUT` and a limit for the size of a file** aren't there. Files keep the order of the table, and that wouldn't fit together with the first one.
- **Reading it again:** a query over nine columns takes both engines as long as with DuckDB's file, and longer with DataFusion's, because of zstd.
- **Half of our time for Parquet is Snappy.** The first kernel was slower than plain Rust, because it compared 16 bytes at once. Most copies are short, and nothing can go on before the length is known, so it looks at 8 bytes in a normal register first. Now it takes 0.6 s of CPU time, about as long as Rust. What helps more comes with step 3: numbers such as `l_partkey` don't need Snappy at all if they're stored as differences with few bits, and take half of the space.
- **Texts that come many times** are found by their address while rows arrive, without looking at them. That saved a fifth of the time without compression.
- **Readers don't show that a file is right.** DuckDB read a `DECIMAL(25, 3)` with 64 bits, which the format doesn't allow, and nobody noticed that local timestamps had no old annotation. So `parquet_rules.py` checks the bytes: types, digits, annotations, lists, encodings, sizes and places. The page index and Bloom filters belong in there as well.
- **Intervals can be read again.** 10M of them take 0.02 s, and 0.07 in DuckDB. Longer ones than 292,000 years are an error, as in calculations.
- **The new encodings are an option,** `PARQUET_VERSION v2`, as in DuckDB. According to a search, Impala's tests expect an error for `DELTA_BINARY_PACKED`, and Spark's fast reader couldn't read it for a long time (SPARK-36879, SPARK-40128). A column that somebody can't read is worse than a larger file.
- **They save space and time.** `lineitem` is 22% smaller with Snappy and 7% with zstd, and takes 28% less CPU time to write, because there's less to compress. Reading its five columns that changed takes us 0.11 s of CPU time instead of 0.16, DuckDB 0.35 instead of 0.53, and DataFusion 0.25 instead of 0.33. A file of ClickBench is 6% smaller, and 4% smaller than DuckDB's with `v2`. With zstd, DuckDB's is 2% smaller than ours, but only with `v1`.
- **Floats hardly gain.** Splitting their bytes only wins with zstd, and then saves about a tenth.
- **The page index** takes 0.1 to 0.2% of the file, and about 5% more CPU time to write. For 10,000 orders in a row, DataFusion reads one page of six with it, and 68 KB instead of 407. Our own reader ignores it so far, but [several threads for one row group](parts-of-row-groups.md) could use it to find the pages.
- **S3 works with two servers on this machine:** a fake one in our tests, which is slow, fails and loses answers, and by hand with [moto](https://github.com/getmoto/moto) 5.2.7, which imitates AWS. The latter also checked the signatures of all requests, and refused a wrong secret. With Ctrl-C and `SIGTERM`, the process ended within 0.2 s, and no upload was left.
- **Bloom filters** make finding a single text in 5M MD5 hashes much faster for others: DuckDB takes 30 ms instead of 90, and DataFusion 10 instead of 60. That file gets 2.4% larger, `lineitem` 0.3%, and a file of ClickBench 1.6%. Our own reader ignores them so far, and takes 30 to 40 ms.
- **Programs that don't know Bloom filters ignore them,** and the page index as well. DuckDB 0.8.1, 0.10.3 and 1.1.3, Polars 0.19.19 and 2.2.0, PyArrow 11 and fastparquet read the same values with both and without them.
- **The sample comes from eight places.** From only one, a few columns got 2 to 4% larger, because rows next to each other are alike.
- **Memory:** about 1 GB for ours, and 1.5 GB for DuckDB. Most of it is what's waiting, and the file that's read.
