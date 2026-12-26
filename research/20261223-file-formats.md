# File formats: what we know so far

Facts about the files the engine has to read: how Parquet stores values, what real files look like, and first numbers for JSON and CSV. Ideas for scanning them are in the [operators note](20261223-operators-architecture.md).

## How Parquet stores values

- **Layout:** a file has row groups, each with one column chunk per column, and each chunk has pages. A page is compressed as a whole.
- **Dictionary encoding:** a chunk can start with a dictionary page, and its data pages then store codes. The first value byte of each data page is the bit width of its codes. If the dictionary grows too big, the writer switches to plain values partway through the chunk.
- **Codes are a mix of runs and bit-packed groups.** The same encoding is used for definition levels.
- **Plain strings** are a 4-byte length followed by the bytes, so finding row N means walking all lengths before it.
- **Files of the same table can declare a column differently.** DuckDB 2.0.1 marks some columns without nulls as required, and those with nulls as optional. So whether a column can be null has to be checked in every file.
- **Optional often doesn't mean that there are nulls.** In our DuckDB files, only columns copied straight from a table are required. Calculated ones are optional, even without a single null, and so are all columns in the ClickBench files. The null counts in the footer tell the difference, and all files we looked at have them.
- **PyArrow 27 only compresses pages that get smaller.** It writes data pages of version 2, which can say for each page whether it's compressed.
- **Row groups can be empty.** PyArrow writes one for a table without rows, with a data page offset of 0 that doesn't point to anything.
- **Nulls** aren't stored among the values. They only exist in the definition levels, so a nullable column's values don't line up with row numbers.

Sources: [Encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md), [Parquet README](https://github.com/apache/parquet-format/blob/master/README.md)

### Delta-packed integers

`DELTA_BINARY_PACKED` stores differences between neighboring values in as few bits as possible:

| Step | Data |
|---|---|
| Values | 100, 103, 104, 109, 110 |
| Differences | 3, 1, 5, 1 |
| Subtract the smallest (1) | 2, 0, 4, 0 |
| Stored | first value 100, smallest difference 1, then 3 bits per value |

The smallest difference is stored per block, and the bit width per miniblock (a multiple of 32 values), so an outlier only makes its own miniblock wider. Decoding means unpacking bits and keeping a running sum, so you can't jump to row N without summing everything before it in the page.

2M sequential 8-byte IDs took about 9 KB this way. Random values below 10 million took about 25 bits each instead of 64.

Differences of 32-bit columns can take more than 32 bits. The format asks writers to let them wrap around, but DuckDB 2.0.1 calculates them in 64 bits, so a reader has to handle wider miniblocks and keep only the low 32 bits. We ran into this with a column that mixes the smallest and largest 32-bit integers.

Sources: [Encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md#DELTAENC), own files written by DuckDB

### Dates and decimals

- **Dates** are 32-bit integers that count the days since 1970-01-01.
- **Decimals** are whole numbers with a fixed number of digits after the point, which is in the file's schema. They can be stored as 32 or 64-bit integers, or as bytes, with the most significant one first.
- **Writers choose differently.** For TPC-H's `DECIMAL(15, 2)`, DuckDB 2.0.1 writes 64-bit integers, and PyArrow 27 writes 7 bytes per value.
- **ClickBench's `EventDate` isn't marked as a date.** It's an unsigned 16-bit number of days. DuckDB refuses to compare it with a string like `'2013-07-01'`. The benchmark's setup scripts for DuckDB and DataFusion create a view that converts the column.

Sources: [Logical types](https://github.com/apache/parquet-format/blob/master/LogicalTypes.md), `parquet_schema` in DuckDB on our own files, ClickBench's scripts for [DuckDB](https://github.com/ClickHouse/ClickBench/blob/main/duckdb-parquet/create.sql) and [DataFusion](https://github.com/ClickHouse/ClickBench/blob/main/datafusion/create.sql)

### True and false

They take one bit per value, starting with the lowest bit of the first byte. The alternative is the same mix of runs and bit-packed groups as for dictionary codes, after 4 bytes with their size. That's meant for pages of version 2, but DuckDB 2.0.1 writes plain bits there as well.

Sources: [Encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md), and `parquet_metadata` in DuckDB on a file of our own

### Rarer encodings

**`DELTA_BYTE_ARRAY`** stores how many bytes a value shares with the start of the one before, and then only the rest. So each value depends on the previous one.

- Java's library uses it if it writes version 2, for strings and fixed-length bytes whose dictionary gets too large. By default, it writes version 1, which doesn't.
- **We can read it since 2026-12-24,** for strings and for decimals.
- DuckDB 2.0.1 reads it for decimals as well, but rejects `DELTA_LENGTH_BYTE_ARRAY` for them.

**`BYTE_STREAM_SPLIT`** stores the first bytes of all values together, then all second bytes, and so on. That doesn't save space by itself, but similar bytes end up next to each other and compress better.

- DuckDB uses it for doubles with many different values, [if it writes version 2](#what-real-parquet-files-look-like). Java's library only uses it if it's turned on, also for integers.
- **We can read it since 2026-12-24,** with generated code. Only decimals still use a slow loop, because they are rarely stored like this.

Sources: [Encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md), [`DefaultV2ValuesWriterFactory`](https://github.com/apache/parquet-java/blob/master/parquet-column/src/main/java/org/apache/parquet/column/values/factory/DefaultV2ValuesWriterFactory.java) and [`ParquetProperties`](https://github.com/apache/parquet-java/blob/master/parquet-column/src/main/java/org/apache/parquet/column/ParquetProperties.java) in parquet-java

### Smallest and largest values are only bounds

**The format allows values that aren't in the column.** The smallest and largest value in a footer "can also be (more compact) values that do not exist", such as `B` for `Blart Versenwald III`. Only if `is_min_value_exact` or `is_max_value_exact` is set, they are certain. So they're always fine for skipping row groups, but `min(x)` can only be answered from them if they're marked. DuckDB 2.0.1 marks them, and the files of ClickBench don't have these fields. (An agent looked at the files on 2026-12-26)

**Since 2026-12-26, `min`, `max` and `count` without groups come from the footers** if all of this is certain. For every row group, a filter has to be true for all of its rows, or for none, and the values have to be marked as exact. All other row groups are read as usual. It isn't used for floats, because of `NaN`, and for text, which can be cut off. For local files, it's only worth it if at least 500,000 rows don't have to be read.

| 10M rows, in ms | Before | From the footers |
|---|---|---|
| `min` and `max` | 1.7 | 0.7 |
| `min`, `max` and `count` of a column with nulls | 3.5 | 0.8 |
| `count(*)` | 0.9 | 0.6 |
| `count(*)`, with a filter on an ordered column | 1.4 | 0.9 |
| `min` and `max` of others, with a filter on an ordered column | 2.8 | 1.5 |
| A filter on a column that isn't ordered | 2.7 | 2.8 |

Source: [metadata definition](https://github.com/apache/parquet-format/blob/master/src/main/thrift/parquet.thrift), `Statistics`

### Floats in the footer

**PyArrow 27 leaves out `NaN`** when it finds the smallest and largest value of a column. So a file with 1, 2, 3 and `NaN` says that the largest value is 3. DuckDB 2.0.1 writes neither of the two if there's a `NaN`. DuckDB and DataFusion [skip rows](20261223-sql-semantics.md#floats-and-text) because of this, and so do we.

**The format has a field for the number of `NaN`s,** `nan_count`. If it's missing, readers must assume that there could be some, and they shouldn't use the smallest and largest value when looking for `NaN`. DuckDB 2.0.1 writes it, also if it's 0, and PyArrow 27 doesn't. We don't read it yet.

Sources: [metadata definition](https://github.com/apache/parquet-format/blob/master/src/main/thrift/parquet.thrift) (`Statistics` and `ColumnOrder`), and small files on 2026-12-24, whose footers we read with `pyarrow.parquet.read_metadata`, DuckDB's `parquet_metadata`, and a small parser. The scripts weren't kept.

### What writers and readers get wrong

Found while building [random test files](../current_status.md#random-parquet-files), with small hand-made files. What Java's library does comes from its source code and from comments in Arrow's. We had no real files from it.

**Java's Parquet library** (`parquet-java`, used by Spark, for example):

- Its pages of version 1 name the old encoding for levels, even for required columns, which have no levels.
- Its pages of version 2 with only nulls claim to be compressed, but have no bytes after the levels.
- For fixed-length bytes, version 2 can fall back to `DELTA_BYTE_ARRAY`.

**DuckDB** still writes differences of 32-bit columns with more than 32 bits, which the specification now rules out.

**Readers disagree** on files that are unusual or contradict themselves:

| | DuckDB 2.0.1 | DataFusion 56.0.0 | Ours |
|---|---|---|---|
| Only the newer label says that it's a date | Reads an integer | Date | Date |
| Only the newer label says that it's a decimal | Reads an integer | Rejects the file | Decimal |
| The older and the newer label contradict each other | Follows the older one | Rejects the file | Rejects the column |
| Decimal without a scale | Rejects it | Rejects it | Scale 0, as specified |
| Decimal with 12 digits in 32 bits | Reads it | Rejects it | Rejects it, as specified |
| Text that's labelled as JSON, but isn't | Fails | Not tested | Reads it as text |
| Unknown types of pages | Rejects them | Rejects them | Skips them, as specified |
| Index pages with content | Fails | Skips them | Skips them |
| Older fields for `min` and `max`, integers | Uses them | Uses them | Uses them |
| Older fields for `min` and `max`, bytes | Uses them | Uses them | Ignores them, as writers didn't agree on their order |

All three use the newer bounds even if a file doesn't say how they're ordered, although the specification requires that.

Sources: [parquet-java](https://github.com/apache/parquet-java), [Arrow](https://github.com/apache/arrow) and [arrow-rs](https://github.com/apache/arrow-rs) (excerpts), the tests in `crates/runtime/src/parquet/metadata.rs`

## What real Parquet files look like

We inspected ClickBench partitions 0 and 50 (1M rows each) with DuckDB's `parquet_metadata` and a small page-header parser, and compared them with files written by DuckDB 1.5.6. DuckDB 2.0.1 wrote our integer files with the same encodings.

| | ClickBench | DuckDB, default | DuckDB, `parquet_version v2` |
|---|---|---|---|
| Rows per row group | 102K-549K | up to 123K | up to 123K |
| High-cardinality integers | Dictionary, some falling back to plain | Plain | Delta-packed |
| High-cardinality doubles | (no float columns) | Plain | Byte-stream-split |
| High-cardinality strings | Dictionary, then plain | Plain | Delta-length |

More on the ClickBench files:

- **Dictionary codes cover 96% of values, but plain data is 92-95% of the uncompressed data page bytes.** Almost all of that is `URL`, `Title`, `Referer` and `OriginalURL`.
- **Dictionaries can be large.** `UserID` has up to 124K entries for 385K rows, while `RegionID` has 347-1,582.
- **Runs of codes are short.** In `hits_50`, `ResolutionWidth`, `RegionID` and `UserID` switch between repeated and packed values all the time, with about 35 values each. PyArrow's packed runs have up to 504 values.
- **The bit width never changed within a column chunk** in any of the 630 chunks, although the format allows it.
- **Pages can be huge.** Most column chunks are a single page, up to 549K rows. `Title` in one row group is 97 MB uncompressed over 85 pages.
- **Page boundaries mostly line up.** In every row group, at least 90 of the 105 columns share them.
- **All columns are nullable, but there isn't a single null.**
- All data pages are V1 and Snappy-compressed.
- Strings aren't labelled as text. DuckDB 2.0.1 then reads them as `BLOB`, and `LIKE` is an error. DataFusion 56.0.0 reads them as binary too, and prints them as hex, but converts them by itself for `LIKE` and `length`. Both have an option called `binary_as_string` to read them as text, which is off by default.

This is a small sample, and says little about files from Spark, Arrow or pandas.

Sources: `hits_0` and `hits_50` from the [partitioned dataset](https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet), [ClickBench README](https://github.com/ClickHouse/ClickBench/blob/main/README.md)

### What Snappy pages look like

A Snappy page is a sequence of literals (raw bytes) and copies (matches with earlier output). We counted them in the first pages, up to three, of the first row group:

| Column | Compressed size | Raw bytes in literals | Average copy | Farthest match |
|---|---|---|---|---|
| `a`, plain random integers | 100% | 100% | - | - |
| `v`, plain random 8-byte integers | 65% | 24% | 6 bytes | 65,104 |
| `a` and `v`, delta-packed | 100% | 100% | - | - |
| `URL`, `hits_0` and `hits_50` | 22%, 33% | 11%, 17% | 27, 16 bytes | 65,437 |
| `Title`, `hits_0` | 22% | 6% | 18 bytes | 65,335 |
| `SearchPhrase` codes, `hits_0` | 58% | 25% | 7 bytes | 64,065 |
| `UserID` codes, `hits_0` | 98% | 94% | 6 bytes | 61,366 |
| `WatchID`, `hits_0` | 100% | 100% | - | - |

- Incompressible columns are stored as literals of about 55-60 KB each, usually [with nothing in between](20261223-snappy-experiments.md#where-these-stretches-are).
- No match reached back more than 64 KB. The format allows more, and its description says that decompressors shouldn't rely on the limits of current compressors. ([Snappy format](https://github.com/google/snappy/blob/main/format_description.txt))

The script for this wasn't kept.

## JSON and CSV

A first baseline, from before the prototype. One filter plus a 6-group aggregation in DuckDB 1.5.6, synthetic data, warm page cache, 10 threads:

| Source | Rows | From file | Same rows, DuckDB table |
|---|---|---|---|
| JSON lines (733 MB) | 5M | 218 ms | 11 ms |
| CSV (368 MB) | 5M | 264 ms | 11 ms |
| Parquet, zstd (315 MB) | 20M | 87 ms | 41 ms |
| Parquet, Snappy (490 MB) | 20M | 78 ms | 41 ms |

So for JSON and CSV, about 95% of the time was reading the file. DuckDB gets through JSON at about 3.4 GB/s here. The scripts for this weren't kept.

### What skipping fields is worth

Hand-written NEON code on one core of a Graviton5 (`m9g.xlarge`), on 2026-12-24. Times in ms are in the [plan for JSON and CSV](20261224-json-and-csv-plan.md#what-matters-most). For a query over a single field:

- **JSON with long texts:** converting only that field instead of all is 2.5x faster, and going to the next line right after it makes that 3.3 to 9x.
- **CSV with 16 short columns:** converting only that column gains 5%, and going to the next line right after it makes that 2.2 to 5.3x.

The JSON file is the first 1.05 GB of [book reviews from Amazon](https://snap.stanford.edu/data/amazon/productGraph/categoryFiles/reviews_Books_5.json.gz) from 2014. Kuba used this dataset with OctoSQL. The code is in `local/experiments/skipping-fields`, which isn't checked in.

### Unusual files

| | DuckDB 2.0.1 | DataFusion 56.0.0 |
|---|---|---|
| JSON with the same key twice in a line | Fails | Not tested on its own |
| JSON line that's broken after the fields that a query needs | Fails | Fails |
| CSV, an empty field, and `""` | Both are null | Both are null |
| CSV, a line break in quotes | Works | Works |
| CSV with `;` between columns | Finds out | Reads a single column |
| CSV, 1st line has only text | Names of the columns | Names of the columns |
| CSV, 1st line doesn't fit the types of the others, such as `x,2.5` before text | Names of the columns | Names of the columns |
| CSV, 1st line `country,2019,2020`, and then text and numbers | A row | Names of the columns |

Source: small files on 2026-12-24, which weren't kept

**A JSON field with several types,** such as `1`, `"x y"` and `2.5`:

- **DuckDB** gives it the type `JSON`, so strings keep their quotes. `a = 5` and `a = 'x y'` both fail if there's a value that can't be converted. `a->>'$' = 'x y'` works. Nested objects that all look alike become a `STRUCT`, and others `JSON`.
- **DataFusion** makes it text, but then fails at the first number.
- **ClickHouse** makes it text as well, and converts numbers by default. We only read that in its [documentation](https://clickhouse.com/docs/interfaces/schema-inference).
- **OctoSQL** has a real union, where each value keeps its type.

### Column types

Both DuckDB and DataFusion find out the columns and their types from the first rows. OctoSQL uses the first 100, and combines all types that it sees for a field. DataFusion's sample ends somewhere between 500 and 1,500 rows, and DuckDB's between 1,500 and 30,000. DuckDB has the option `sample_size` for this.

We put a single unusual row into a file with 40,000 rows of integers, inside of the sample and after it:

| | DuckDB 2.0.1 | DataFusion 56.0.0 |
|---|---|---|
| Text, in the sample | Column becomes `JSON` | Fails |
| Text, after it | Fails | Fails |
| `1.7`, in the sample | Column becomes `DOUBLE` | Column becomes `Float64` |
| **`1.7`, after it** | **Becomes 2, without an error** | **Becomes 1, without an error** |
| New field, in the sample | Exists, and is null elsewhere | The same |
| New field, after it | "Not found" if a query uses it | The same |

**Plan.** Our parser will be generated for the types in the plan. So if a later value doesn't fit, the query may fail or even crash, if the error message is good, or the result can be anything, as long as it's safe. If it costs nothing, we do the same as the other two. (Kuba, 2026-12-24)

**Loose idea.** If a value doesn't fit, make the column wider instead: generate new code for the larger type, and start the query over. That would take longer, but give the right result. (Claude, and Kuba is fine with it as a loose idea)

Sources: `datasources/json/impl.go` in [OctoSQL](https://github.com/cube2222/octosql), and a test on 2026-12-24 whose script wasn't kept

### OctoSQL's JSON reader

- One goroutine splits the file into lines and copies each one. Batches of 64 lines go to a pool with one parser per core, and a single goroutine then puts the results back in order and passes them on.
- Only fields that are still in the plan are converted from the parsed JSON.

So splitting lines and everything after parsing runs on one core.

Source: `datasources/json/execution.go` and `workers.go` in [OctoSQL](https://github.com/cube2222/octosql)

## Open questions

- What do Parquet files from Spark, Arrow and pandas look like in terms of encodings, page sizes and nulls?
- How does zstd compare to Snappy on the M4?
