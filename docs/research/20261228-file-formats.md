# File formats

What's in the files that we read, what other programs get wrong about them, and what a broken file can do. How our reader works is on the page about [reading files](../architecture/reading-files.md), and what makes it fast in the [note next to this one](20261228-reading-files.md).

It was found from 2026-12-23 to 28, with DuckDB 2.0.1, DataFusion 56.0.0 and PyArrow 27, mostly on small files that weren't kept.

## How Parquet stores values

- **Dictionaries:** a column can start with a page of different values, and its other pages then have codes. If there are too many different values, the writer changes to plain ones in the middle of the column.
- **Codes are a mix** of repeated and bit-packed ones. The same mix says which rows are null.
- **Plain strings** have their length in front of them, so finding row N means going through all lengths before it.
- **Nulls** aren't stored among the values, so these don't line up with the row numbers.
- **"Optional" often doesn't mean that there are nulls.** DuckDB declares all calculated columns as optional, and so do ClickBench's files with all of theirs, without a single null. The footer has the number of nulls. The same column can be optional in one file and required in the next.
- **Row groups can be empty.** PyArrow writes one for a table without rows, with an offset that points nowhere.
- **The number of bits of the codes** could change with every page, but never did within a column of ClickBench's row groups.
- **Decimals** are whole numbers of 32 or 64 bits, or bytes with the most significant one first. For the same `DECIMAL(15, 2)`, DuckDB writes 64 bits, and PyArrow 7 bytes. With more than 18 digits, DuckDB always writes 16 bytes, and PyArrow as few as the digits need. Both write the smallest and largest value as well.

Sources: [encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md), [overview](https://github.com/apache/parquet-format/blob/master/README.md), [logical types](https://github.com/apache/parquet-format/blob/master/LogicalTypes.md), and our own files

### Delta-packed integers

`DELTA_BINARY_PACKED` stores the differences between neighbors, minus the smallest one of a block. So 100, 103, 104, 109 and 110 become 100, then 1, and then 2, 0, 4, 0 with 3 bits each.

- **The number of bits changes** every 32 values or a multiple of that, so an outlier only makes its own group larger.
- **There's no way to jump to a row,** because all differences before it have to be added up.
- **32-bit columns can have differences with 33 bits.** Writers should let them wrap around, but DuckDB calculates with 64 bits. So a reader has to accept wider groups, and keep the low 32 bits.
- **Some writers leave out the end of the last group** in a page. A check for that would reject valid files.

Source: [encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md#DELTAENC)

### Rarer encodings

- **`DELTA_BYTE_ARRAY`** stores how many bytes a value shares with the start of the one before, and then the rest. Java's library uses it in version 2 if a dictionary gets too large, for strings and for bytes of a fixed length. By default, it writes version 1, which doesn't have it.
- **`BYTE_STREAM_SPLIT`** stores the first bytes of all values, then all second ones, and so on, so that they compress better. DuckDB uses it for floats if it writes version 2. In Java's library, it has to be turned on.

Sources: parquet-java's [`DefaultV2ValuesWriterFactory`](https://github.com/apache/parquet-java/blob/master/parquet-column/src/main/java/org/apache/parquet/column/values/factory/DefaultV2ValuesWriterFactory.java) and [`ParquetProperties`](https://github.com/apache/parquet-java/blob/master/parquet-column/src/main/java/org/apache/parquet/column/ParquetProperties.java)

### Smallest and largest values are only bounds

**The format allows values that aren't in the column,** such as `B` for `Blart Versenwald III`. They only certainly exist if `is_min_value_exact` or `is_max_value_exact` is set. So they're always fine for skipping row groups, but `min(x)` can only come from the footer if they're marked. DuckDB and PyArrow mark them. ClickBench's files don't have these fields.

**It's only worth it for large tables.** For 10M rows, `min` and `max` took 0.7 instead of 1.7 ms (Graviton5, 2026-12-26). So for local files, we only do it if at least 500,000 rows don't have to be read.

Source: [metadata definition](https://github.com/apache/parquet-format/blob/master/src/main/thrift/parquet.thrift), `Statistics`

### Floats in the footer

- **PyArrow leaves out `NaN`.** A file with 1, 2, 3 and `NaN` says that the largest value is 3. DuckDB writes no bounds at all then.
- **The format has a field for the number of `NaN`s,** `nan_count`. If it's missing, readers shouldn't rely on the bounds when they look for `NaN`. DuckDB writes it, also if it's 0, and PyArrow doesn't. We don't read it yet.
- **What engines make of it** is in the [note on semantics](../sql-semantics.md#floats).

Source: [metadata definition](https://github.com/apache/parquet-format/blob/master/src/main/thrift/parquet.thrift), `Statistics` and `ColumnOrder`

## What writers and readers get wrong

**Java's library** (`parquet-java`, which Spark uses, for example). We only know this from its source, and from comments in Arrow's:

- Its pages of version 1 name an old encoding for levels, even for columns that have none.
- Its pages of version 2 with only nulls claim to be compressed, but have no bytes after the levels.

**Readers disagree** about files that are unusual or contradict themselves:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| Only the newer label says that it's a date, or a decimal | An integer | A date, or rejects the file | A date, or a decimal |
| The older and the newer label contradict each other | The older one counts | Rejects the file | Rejects the column |
| A decimal without a scale | Rejects it | Rejects it | Scale 0, as specified |
| A decimal with 12 digits in 32 bits | Reads it | Rejects it | Rejects it, as specified |
| Text that's labelled as JSON, but isn't | Fails | Not tested | Text |
| Unknown kinds of pages | Rejects them | Rejects them | Skips them, as specified |
| Older fields for the bounds of bytes | Uses them | Uses them | Ignores them, as writers didn't agree on the order |

All three use the newer bounds even if a file doesn't say how they're ordered, although the specification requires that.

Sources: [parquet-java](https://github.com/apache/parquet-java), [Arrow](https://github.com/apache/arrow), [arrow-rs](https://github.com/apache/arrow-rs) (excerpts), and the tests in `crates/runtime/src/parquet/metadata.rs`

## What real Parquet files look like

| | ClickBench | DuckDB | DuckDB, `PARQUET_VERSION v2` | PyArrow |
|---|---|---|---|---|
| Rows in a row group | 102K to 549K | Up to 123K | Up to 123K | About 1M |
| Many different integers | Dictionary, then plain | Plain | Delta-packed | Dictionary, then plain |
| Many different floats | None | Plain | Split bytes | Not checked |
| Many different strings | Dictionary, then plain | Plain | Lengths first | Dictionary, then plain |
| Version of the pages | 1 | 1 | 1 | 2 |

**ClickBench's files,** two of the 100, with 1M rows each:

- **96% of the values are codes, but over 90% of the bytes are plain,** nearly all in `URL`, `Title`, `Referer` and `OriginalURL`.
- **Dictionaries can be large:** up to 124,000 entries for 385,000 rows in `UserID`.
- **Repeated codes come in short runs,** of about 35 values on average in columns such as `RegionID`.
- **Pages can be huge.** Many columns have a single one per row group, with up to 549,000 rows.
- **Text isn't labelled as text.** DuckDB and DataFusion then read it as bytes. `LIKE` is an error in DuckDB, and works in DataFusion. Both have the option `binary_as_string`.
- **`EventDate` is an unsigned number with 16 bits,** and not a date. The benchmark's scripts convert it for [DuckDB](https://github.com/ClickHouse/ClickBench/blob/main/duckdb-parquet/create.sql) and [DataFusion](https://github.com/ClickHouse/ClickBench/blob/main/datafusion/create.sql).

**PyArrow only compresses pages that get smaller.** In TPC-H's `lineitem`, that's 1,340 of 4,862.

Sources: [`hits_0`](https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet) and `hits_50`, and our own files, looked at with DuckDB's `parquet_metadata` and a small parser for page headers. PyArrow's files and the versions were checked on 2026-12-28

### What Snappy pages look like

A Snappy page consists of literals, which are plain bytes, and copies of earlier output:

| Column | Compressed size | Bytes in literals | Average copy |
|---|---|---|---|
| Random 4-byte integers, plain | 100% | 100% | - |
| Random 8-byte integers, plain | 65% | 24% | 6 bytes |
| The same two, delta-packed | 100% | 100% | - |
| ClickBench, `URL` | 22 to 33% | 11 to 17% | 16 to 27 bytes |
| ClickBench, codes of `SearchPhrase` | 58% | 25% | 7 bytes |
| ClickBench, codes of `UserID` | 98% | 94% | 6 bytes |

- **Long literals are all or nothing.** In 39 columns, a page usually had 95 to 100% of its bytes in literals of close to 64 KB, or none over 4 KB.
- **No copy reached back more than 64 KB.** The format allows more, and [says](https://github.com/google/snappy/blob/main/format_description.txt) that readers shouldn't rely on what today's compressors do.

## Parquet files that nobody trusts

[Our rule](../clarifications.md#parquet) is that a broken file must never make us use memory that isn't ours. Before there were checks, one could do that in at least 8 ways for writing and 9 for reading. Nearly all came from numbers that nobody compared with each other.

**Easy to miss,** for whoever changes the reader:

- **A number can be in a file twice.** Snappy has its own length, next to the one in the page header.
- **Sizes wrap around.** A negative one becomes huge, and small again once some room is added.
- **Lengths add up to more than 32 bits,** as in `DELTA_BYTE_ARRAY`.
- **Values that shouldn't exist:** as text, a boolean has `5 - x` characters, so one that's neither 0 nor 1 moved the next text by up to 2 GB.
- **Something is missing:** codes without a dictionary used the one from an earlier row group.
- **Group sizes that aren't a multiple of 8** made a kernel count past 0, so it never stopped writing.
- **Wrong bounds in the footer.** We made room for numbers as text by what the footer said. So a position in memory must only come from values that we've seen.
- **Unused memory isn't empty.** Buffers are used again, so there can be data from another file in them.

### What the checks cost

On one thread of a Graviton5, over 42 queries with all encodings (2026-12-27):

| | On average | The most |
|---|---|---|
| Sizes, pages, dictionaries and strings | 0.4% | 1.3%, `DELTA_BYTE_ARRAY` |
| Also Snappy and zstd | 0.8 to 0.9% | 4 to 5%, sorted numbers with zstd |
| Also Rust's checks for overflow | About 1.4% | 6%, a column with zstd |

- **In our benchmark,** 96 queries over files got 1.5% slower on average. It's 3.9% with zstd, and 5% for short queries that mostly read footers.
- **Checking the length of each plain string costs nothing,** because the CPU has to wait for it anyway.

### How the tests find leaks

Each file is read twice, by a process of its own. Unused memory has a different pattern each time, and all larger buffers are next to a page that nobody may read, first on one side and then on the other. If the results differ, something came from outside of the file. That also works for generated code, which tools that check memory accesses can't look into. (`crates/runtime/tests/broken`)

- **Tried:** 84 files with one wrong number each, 58,000 random ones, and the 65 broken files in DuckDB's source. 10,000 random ones take about 3 minutes, and are worth it after larger changes.
- **Not covered:** the M4 and macOS, broken files on S3 or with several threads, mistakes in buffers under 512 bytes that don't change a result, and structs and maps, which will need the same checks for their levels.

### What others promise

- **The format** has nearly [the same rule](https://parquet.apache.org/docs/asf/security/) as we do.
- **Arrow's C++ library** [is meant for such files](https://arrow.apache.org/docs/cpp/security.html), and is [tested with random ones](https://arrow.apache.org/docs/developers/cpp/fuzzing.html) all the time. That found [writes](https://osv.dev/vulnerability/OSV-2020-42) and [reads](https://osv.dev/vulnerability/OSV-2025-834) outside of its buffers.
- **DuckDB** [says](https://duckdb.org/security) not to open files from people that you don't trust. A bit width that nobody checked caused a [stack overflow](https://red.anthropic.com/2026/cvd/findings/ANT-2026-QRPT15J8).

An agent read these, some only in parts.

## JSON and CSV

What engines make of unusual files belongs to the [note on semantics](../sql-semantics.md).

- **The sample for names and types:** OctoSQL uses the first 100 rows. In a test, DataFusion's ended between 500 and 1,500 rows, and DuckDB's between 1,500 and 30,000.
- **`"size":` can't occur within a JSON string,** because quotes have a backslash there. So a key can be searched for without looking at what's around it. Only nested objects can have the same key.
- **A line break always ends a line in JSON,** but not in CSV, where it can be within quotes. Whether a piece of a file starts within quotes depends on everything before it.
- **OctoSQL's reader** parses lines on all cores, and only converts fields that the query needs. But a single goroutine splits and copies all lines, and another one puts the results back in order. ([`execution.go` and `workers.go`](https://github.com/cube2222/octosql/tree/main/datasources/json))

## Open questions

- What do files from Spark, pandas and Java's library look like? We've never had a real one.
- Should there be a limit for how long a query runs? A valid file of a few KB can have billions of rows.
