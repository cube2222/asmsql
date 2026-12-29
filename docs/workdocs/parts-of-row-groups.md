# Reading less of a row group, and with several threads

Designed on 2026-12-29, and looked at again on the same day, once we wrote [page indexes and Bloom filters](../research/20261229-writing-files.md#page-index-and-bloom-filters) ourselves. The third step comes from ClickBench Q40 on 32 cores, where we take 39 ms and ClickHouse 31. (Kuba)

**Goal:** a query that needs few rows only reads what it has to, and all cores work on that.

| Step | What | Helps with files from |
|---|---|---|
| 1 | Leave out row groups that don't have a value: with Bloom filters, or with the dictionary | DuckDB, PyArrow and us |
| 2 | Leave out pages, with the page index | DataFusion, Spark and us, and PyArrow if somebody asked for it |
| 3 | Several threads for one row group | Everybody |

**What the design got wrong before:** neither an index nor filters are common. DuckDB writes filters, but no index. PyArrow writes neither by default, and ClickBench's files have neither. So whatever only works with these isn't enough.

## Step 1: looking for single values (done)

It's for `x = 5`, `x IN (...)`, and joins where the other table has few keys. The planner already passes on these values, except for lists of texts, which are only a range so far.

- **A Bloom filter** says for sure if a value isn't there. It's a separate part of the file, so on S3, that's another request. It's only read if the statistics haven't ruled out the row group, and if the needed columns are much larger. For few values, only their blocks of 32 bytes are read, and not the whole filter.
- **A dictionary says the same, and is never wrong,** if all pages of the column have codes. DuckDB and PyArrow start with one wherever it helps, and it's the first page that we read anyway. So for local files, it's checked before anything else is decompressed. That's where we go further: it also works for files without filters.
- **It stops if it doesn't help.** If none of the first row groups can be left out, the others aren't asked anymore.
- **Filters of many row groups are read at the same time,** ahead of the data, so S3 only takes one round trip longer.

**Results:** 10M rows with random users and MD5 hashes, written by three programs. The first number is without filters and dictionaries, the second with them, in ms of CPU time for the whole process. Other jobs ran at the same time, so the clock says less: one hash in our own file took 87 ms before and 8 now, and 9 in DuckDB.

| | DuckDB's file | PyArrow's file | Ours |
|---|---|---|---|
| One user | 13 → 4 | 13 → 6 | 12 → 6 |
| One hash | 268 → 263 | 259 → 258 | 252 → 13 |
| 10 users | 26 → 12 | 22 → 23 | 20 → 10 |
| Join with 5 users | 39 → 11 | 39 → 31 | 37 → 11 |
| 1% or 50% of all rows | 55 → 55, 65 → 66 | 23 → 24, 43 → 43 | 56 → 55, 67 → 66 |

- **One hash in DuckDB's file takes as long as before,** because DuckDB only writes filters for columns with a dictionary.
- **ClickBench and TPC-H** need as much CPU time as before, apart from ClickBench Q20, which looks for one user: 11.9 ms before, and 5.1 now. Its files have no filters, so that's only because of the dictionaries.
- **Limits:** up to 100 values. After 16 row groups, at least one in 16 has to be left out. On S3, only for row groups that need 1 MB or more.
- **Filters without a length** in the footer, as in older files, aren't used.

## Step 2: only some pages (done)

- **The index has the bounds of each page.** With all conditions of the scan, that gives ranges of rows. All columns only need the pages with these rows, so only those bytes are fetched. A range that nothing needs is skipped like the rows between two samples today.
- **For `ORDER BY x LIMIT 10`,** the bounds of the pages give a better limit from the start, and pages that are behind it are skipped.
- **Lists** are read as a whole at first, because a page doesn't say how many values its rows have.
- **It's only read if a condition is about a column with an index,** and on S3, only if the row group is large.
- **If a file is in memory,** the thread that processes the row group asks the index and skips the pages, because then there's nothing to fetch. Otherwise, the IO task asks it first.
- **On S3,** the index is usually read together with the footer, as it comes right before it. Then it's kept, so it doesn't take another request.
- **Rows that are known already** also only need their pages, such as the latest one of each customer, or a sample.

**Results:** the same 10M rows, sorted by time, from programs that write an index. In ms, without and with it. Other jobs ran at the same time.

| | Not in memory, on the clock: ours | PyArrow | DataFusion | In memory, CPU time: ours | PyArrow | DataFusion |
|---|---|---|---|---|---|---|
| One time | 9 → 7 | 32 → 11 | 28 → 10 | 4 → 3 | 10 → 4 | 13 → 4 |
| One minute | 20 → 10 | 114 → 17 | 198 → 14 | 4 → 4 | 10 → 5 | 14 → 6 |
| 1% of the time | 84 → 46 | 337 → 66 | 200 → 37 | 8 → 7 | 12 → 8 | 16 → 9 |
| 50% of the time | 1,731 → 1,724 | 1,649 → 1,589 | 970 → 933 | 185 → 186 | 146 → 144 | 186 → 184 |
| `ORDER BY t DESC LIMIT 10` | 12 → 10 | 173 → 13 | 128 → 13 | 6 → 5 | 27 → 6 | 32 → 7 |
| 1% of the users, who are everywhere | 617 → 644 | 281 → 263 | 249 → 237 | 56 → 55 | 20 → 20 | 26 → 27 |

- **Our own files gain less,** because their row groups have 122,880 rows, and those of the others 1,048,576. So the footer already leaves out more.
- **`WHERE country = ... ORDER BY t DESC LIMIT 10` isn't faster yet.** The index says that the last page is the best one, but a thread only reads forwards, and starts with the worst one. That belongs to step 3: parts of a row group could be taken in any order, the best ones first.
- **Two ranges with `OR`** are only known as the range around both.

## Step 3: several threads for one row group

**What happens today:** a row group is processed by a single thread. That's right as long as there are more row groups than threads. But statistics often leave only a few, for one customer, one day, or one website. ClickBench Q40 reads 4 of 325 row groups on 32 cores, and never uses more than 2.4 of them. In the first 10 files, it's a single row group with 549,440 rows, which takes one thread about 50 ms.

This also goes for small tables, for the last row groups of every query, and for files with very large row groups. DataFusion writes [a million rows](https://datafusion.apache.org/user-guide/configs.html) into each by default.

### What others do

- **DuckDB** says that a file with a single giant row group [can only be processed by a single thread](https://duckdb.org/docs/current/guides/performance/how_to_tune_workloads.html), and recommends [as many row groups as threads](https://duckdb.org/docs/2.0/guides/performance/file_formats).
- **ClickHouse** can [read several columns of a row group at the same time](https://clickhouse.com/blog/clickhouse-release-25-08) since 25.8. Whether it also splits the rows isn't described there. Look into its code before building this.
- **DataFusion** shares work between threads by files, and [a change that shares single row groups](https://github.com/apache/datafusion/pull/21766) was proposed in 2026.

Only titles and summaries of these pages were read so far.

### Where we go further

**We split a row group by its rows, and only once a thread has nothing else to do.** Splitting by columns can't use more threads than there are columns, and one large text column takes most of the time anyway.

1. **A row group is a list of ranges,** each with some batches. The thread that starts with it takes one range after the other from the front. Nothing changes for it: it keeps its decoders, and goes on where it was.
2. **A thread without work joins the row group with the most rows left,** and takes ranges from the end. So the two only meet once, however many ranges there are. A third one starts in the middle of the largest gap.
3. **If nobody joins, it costs nothing** but one atomic number for each range.

### What has to be shared, and what doesn't

- **Pages:** a range can start in the middle of a page, and each column has its pages at other rows. The headers aren't compressed, so all of them can be read first, which gives the rows of each page. A thread that joins decompresses the page that its range starts in, even if another one has done that already. That's at most one page for each column, so ranges should be larger than most pages.
- **Dictionaries** are only decoded once for a row group. So are results for each of their entries, such as those of `LIKE`.
- **Delta-packed pages** can only be decoded from their start. That's the same as above.
- **Lists** have several values for each row, and older pages don't say how many rows they have. Such row groups are only split if all of their pages do.
- **The order of the rows** has to stay the one of the file, also for `LIMIT`. Results are put together by the number of their morsel, which needs a second number for the range.
- **The bytes:** one task gets all columns of a row group from the file today. With 30 MB, that already takes a few ms from memory. So several tasks should do that, and the first ranges can start once their pages are there.

**CSV and JSON files** are split already.

## Files that nobody trusts

An index that doesn't fit its pages, or a wrong filter, may give wrong results, but never an access outside of our memory. So nothing about sizes comes from there without a check:

- **Places of pages** have to be in order, within their column, and not overlap. Each page still has its own header, and that has to have as many rows as the index says.
- **The filter** is only used if its size is a multiple of a block, and all of it is within the file.

## Tests

- **Each query runs with and without all of this,** on random files that have correct filters and indexes. The random writer of the tests writes these as well, also with empty pages, cut texts and unknown bounds.
- **Broken files** with a wrong index or filter: places, sizes, numbers of rows, and bits.
- **An option for the size of a range,** and one that lets threads join right away, so that small files get there. All tests of random files run in that mode as well: all encodings and codecs, nulls, lists, page sizes from one row to everything, with and without a page index.
- **The order of the rows,** with and without a `LIMIT`.
- **Broken files** in the same mode.

## Measure

- Files from DuckDB, PyArrow and us, for one row, 1% and 50% of all rows, in CPU time and on the clock.
- ClickBench and TPC-H, where nothing may get slower.
- ClickBench Q37 to Q43, which all read few row groups, with 1 to 8 cores here, and with 32 on Kuba's machine.
- TPC-H with a single file that has one row group.
- Our own benchmark, where nothing should get slower.
