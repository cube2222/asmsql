# Writing files

What we found out while building `COPY TO`: how fast it is, which parts of the formats are worth it, and what other programs can read. How ours works is on the page about [writing files](../architecture/writing-files.md), and where engines differ is in the [note on semantics](../sql-semantics.md).

Measured on 2026-12-29 on the Graviton5 with 8 cores, next to other jobs, with DuckDB 2.0.1 and DataFusion 56. All times are for reading `lineitem` at scale factor 1 from a Parquet file (6M rows) and writing it to memory: CPU time, and the time on the clock.

## Against DuckDB and DataFusion

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| CSV | 4.0 s, 1.8 s | - | 1.2 s, 0.65 s |
| JSON, to `/dev/null` | 5.4 s, 2.3 s | - | 1.1 s, 0.45 to 0.7 s |
| CSV with gzip | 50 s, 36 s, 225 MB | - | 4.7 s, 1.6 to 2.8 s, 267 MB |
| CSV with zstd | 7.7 s, 4.1 s, 237 MB | - | 4.4 s, 1.1 to 1.7 s, 240 MB |
| Parquet with Snappy | 2.9 s, 1.1 s, 205 MB | - | 1.6 s, 0.7 s, 204 MB |
| The same with `PARQUET_VERSION v2` | 2.7 s, 1.0 s, 163 MB | - | 1.2 s, 0.5 s, 160 MB |
| Parquet with zstd | 3.6 s, 1.4 s, 149 MB | 3.1 s, 1.8 s, 154 MB | 2.3 s, 1.1 s, 148 MB |
| The same with `PARQUET_VERSION v2` | 3.2 s, 0.9 s, 138 MB | - | 1.7 s, 0.9 s, 137 MB |
| CSV, 10,000 folders by `l_suppkey` | 12.0 s, 6.9 s | - | 2.9 s, 1.9 s |

- **CSV and JSON are texts that the query itself makes,** with the kernel for `concat`. It has names and delimiters as constants, and quotes each entry of a dictionary only once.
- **DuckDB compresses CSV with one thread.** Ours cuts it into parts of 1 MB.
- **Texts that come many times** are found by their address while rows arrive, without looking at them. That saved a fifth of the time for Parquet without compression.
- **Memory:** about 1 GB for ours, and 1.5 GB for DuckDB. Most of it is what waits to be written, and the file that's read.

## Compressing

**A simple version is good enough.** Our zstd and gzip are plain Rust and look for copies like a fast level of zstd. The first million rows as CSV have 128 MB:

| With one thread | Size | CPU time |
|---|---|---|
| `gzip -1`, `-3`, `-6` | 47.2, 42.7 and 37.4 MB | 0.9, 1.7 and 4.3 s |
| Our gzip | 44.5 MB | About 0.6 s |
| `zstd -1`, `-3`, `-6` | 41.3, 39.5 and 36.1 MB | 0.4, 0.6 and 1.6 s |
| Our zstd | 39.9 MB | About 0.6 s |

- **Our times are an estimate:** the total without reading and making lines.
- **Another level isn't worth it.** One like `zstd -1` only saved 5% of the time, for files that were 2% larger.
- **Half of the time for Parquet was Snappy.** Our first kernel for it was slower than plain Rust, because it compared 16 bytes at once. Most copies are short, and nothing can go on before their length is known. So it looks at 8 bytes in a normal register first, which is as fast as Rust. Encodings that leave less to compress help more.

Sources: [zstd](https://www.rfc-editor.org/rfc/rfc8878), [deflate](https://www.rfc-editor.org/rfc/rfc1951) and [gzip](https://www.rfc-editor.org/rfc/rfc1952)

## Parquet

### The newer encodings

They are differences between numbers, texts with their lengths first, and floats split into their bytes.

- **They save space and time.** `lineitem` is 22% smaller with Snappy and 7% with zstd, and takes 28% less CPU time to write, because there's less to compress. A file of ClickBench is 6% smaller.
- **Reading gets faster as well.** A query over nine columns, five of which changed, takes us 0.11 s of CPU time instead of 0.16, and DuckDB 0.35 instead of 0.53. For only the five, DataFusion takes 0.25 s instead of 0.33.
- **Floats hardly gain.** Splitting only wins with zstd, and then saves about a tenth.
- **A sample has to come from several places.** With 4,096 values from only one, a few columns got 2 to 4% larger, because rows next to each other are alike. From eight places, none did.
- **They're still not the default,** as in DuckDB. According to a search, Impala's tests expect an error for `DELTA_BINARY_PACKED`, and Spark's fast reader couldn't read it for a long time (SPARK-36879 and SPARK-40128). A reader without them can't open the column at all, and that's worse than a larger file.

Sources: [encodings](https://github.com/apache/parquet-format/blob/master/Encodings.md), [DuckDB's article about them](https://duckdb.org/2025/01/22/parquet-encodings), and [which programs support what](https://parquet.apache.org/docs/file-format/implementationstatus/)

### Page index and Bloom filters

- **The page index** takes 0.1 to 0.2% of the file, and about 5% more CPU time to write. For 10,000 orders in a row, DataFusion reads one page of six with it, and 68 KB instead of 407.
- **Bloom filters** help to find a single value. Among 5M MD5 hashes, DuckDB takes 30 ms instead of 90, and DataFusion 10 instead of 60. That file gets 2.4% larger, `lineitem` 0.3%, and the one of ClickBench 1.6%.
- **Our own reader uses the filters,** and takes 8 ms for one of 10M hashes, where it took 87 before. It uses the index as well: the last 10 rows by time take 13 ms instead of 173, for a file of PyArrow that isn't in memory.
- **Programs that don't know them ignore them.** DuckDB 0.8.1, 0.10.3 and 1.1.3, Polars 0.19.19 and 2.2.0, PyArrow 11 and fastparquet read the same values with both and without them.

Sources: [page index](https://github.com/apache/parquet-format/blob/master/PageIndex.md) and [Bloom filters](https://github.com/apache/parquet-format/blob/master/BloomFilter.md)

### Readers don't show that a file is right

DuckDB read a `DECIMAL(25, 3)` with 64 bits, although the format allows only 18 digits there. Nobody complained about local timestamps without the old annotation either, which the format wants next to the new one. So a script of the tests, `parquet_rules.py`, checks the bytes of our files against the rules.

Source: [logical types](https://github.com/apache/parquet-format/blob/master/LogicalTypes.md)

## S3

- **An upload in parts** can have 10,000 of them, with 5 MB to 5 GB each, and only the last one can be smaller. Nobody knows the size of the file in advance, so ours start with 8 MB and grow after 16 GB.
- **The request that finishes an upload can fail after a 200.** S3 starts its answer early, and the error is in the body then. If the answer gets lost, S3 may not know the upload anymore when we ask again, although the file is there.
- **Parts of an upload that nobody finishes stay,** and cost money.
- **A connection that's only slow must not count as dead.** The operating system takes megabytes into its buffer at once, and then nothing until most of that has arrived. So we wait up to a minute for large requests, or as long as everything before took.
- **It works with two servers on this machine:** a fake one in our tests, which is slow, fails and loses answers, and by hand with [moto](https://github.com/getmoto/moto) 5.2.7, which imitates AWS. That one also checked the signatures of all requests.
- **At Ctrl-C, the request to cancel leaves after 4 ms.** The process then usually ended within 0.3 s. In about 70 tries, moto took over 3 s to answer twice, which is where we give up. One of these uploads was still there afterwards.

Sources: [limits](https://docs.aws.amazon.com/AmazonS3/latest/userguide/qfacts.html) and [finishing an upload](https://docs.aws.amazon.com/AmazonS3/latest/API/API_CompleteMultipartUpload.html)

### What has to be measured on real S3

- How fast is it compared with DuckDB, and with writing to a disk and then using `s5cmd`? Both for one large file, and for 10,000 small ones.
- Is 8 MB a good size for a part, and is it right to send as many bytes at once as for reading? That formula was measured for downloads.
- Does a slow part need a second try at the same time, as for reading? Today, it's only repeated after a minute without any progress.
- Does finishing a very large file take longer than our patience without a sign of life?
- How long does it take until an upload has started? The query waits for that, probably about 30 ms.
- Does S3 answer `503 Slow Down` for thousands of small files?
- Does it work with a bucket in another region, and with an empty file, which has a single empty part?

## What isn't there

- **Several files for one result,** as with DuckDB's `PER_THREAD_OUTPUT` or a limit for the size of a file. Ours keep the order of the table, which wouldn't fit together with the first one.
- **Copying pages as they are** from one Parquet file to another, if a column stays the same and no row is left out.
- **Partitions with less than 8 MB on S3** stay in memory until the end, so thousands of them can need more than a query may take.
