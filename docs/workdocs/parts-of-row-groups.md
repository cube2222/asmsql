# Several threads for one row group

Designed on 2026-12-29, and not built yet. It comes from ClickBench Q40 on 32 cores, where we take 39 ms and ClickHouse 31. (Kuba)

**Goal:** if a query only needs a few row groups, all cores work on them.

**What happens today:** a row group is processed by a single thread. That's right as long as there are more row groups than threads. But statistics often leave only a few, for one customer, one day, or one website. ClickBench Q40 reads 4 of 325 row groups on 32 cores, and never uses more than 2.4 of them. In the first 10 files, it's a single row group with 549,440 rows, which takes one thread about 50 ms.

This also goes for small tables, for the last row groups of every query, and for files with very large row groups. DataFusion writes [a million rows](https://datafusion.apache.org/user-guide/configs.html) into each by default.

## What others do

- **DuckDB** says that a file with a single giant row group [can only be processed by a single thread](https://duckdb.org/docs/current/guides/performance/how_to_tune_workloads.html), and recommends [as many row groups as threads](https://duckdb.org/docs/2.0/guides/performance/file_formats).
- **ClickHouse** can [read several columns of a row group at the same time](https://clickhouse.com/blog/clickhouse-release-25-08) since 25.8. Whether it also splits the rows isn't described there. Look into its code before building this.
- **DataFusion** shares work between threads by files, and [a change that shares single row groups](https://github.com/apache/datafusion/pull/21766) was proposed in 2026.

Only titles and summaries of these pages were read so far.

## Where we go further

**We split a row group by its rows, and only once a thread has nothing else to do.** Splitting by columns can't use more threads than there are columns, and one large text column takes most of the time anyway.

1. **A row group is a list of ranges,** each with some batches. The thread that starts with it takes one range after the other from the front. Nothing changes for it: it keeps its decoders, and goes on where it was.
2. **A thread without work joins the row group with the most rows left,** and takes ranges from the end. So the two only meet once, however many ranges there are. A third one starts in the middle of the largest gap.
3. **If nobody joins, it costs nothing** but one atomic number for each range.

## What has to be shared, and what doesn't

- **Pages:** a range can start in the middle of a page, and each column has its pages at other rows. The headers aren't compressed, so all of them can be read first, which gives the rows of each page. A thread that joins decompresses the page that its range starts in, even if another one has done that already. That's at most one page for each column, so ranges should be larger than most pages.
- **Dictionaries** are only decoded once for a row group. So are results for each of their entries, such as those of `LIKE`.
- **Delta-packed pages** can only be decoded from their start. That's the same as above.
- **Lists** have several values for each row, and older pages don't say how many rows they have. Such row groups are only split if all of their pages do.
- **The order of the rows** has to stay the one of the file, also for `LIMIT`. Results are put together by the number of their morsel, which needs a second number for the range.
- **The bytes:** one task gets all columns of a row group from the file today. With 30 MB, that already takes a few ms from memory. So several tasks should do that, and the first ranges can start once their pages are there.

**CSV and JSON files** are split already.

## Tests

- **An option for the size of a range,** and one that lets threads join right away, so that small files get there. All tests of random files run in that mode as well: all encodings and codecs, nulls, lists, page sizes from one row to everything, with and without a page index.
- **The order of the rows,** with and without a `LIMIT`.
- **Broken files** in the same mode.

## Measure

- ClickBench Q37 to Q43, which all read few row groups, with 1 to 8 cores here, and with 32 on Kuba's machine.
- TPC-H with a single file that has one row group.
- Our own benchmark, where nothing should get slower.
