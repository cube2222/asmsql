# What makes reading files fast

What we measured while building the reader, and what we tried and dropped. How it works now is on the page about [reading files](../architecture/reading-files.md). What's in the files is in the note on [file formats](20261228-file-formats.md), and S3 has [its own](20261228-s3.md).

Two machines come up: Kuba's MacBook Air with an M4 (10 cores), and a Graviton5 with 4 cores on AWS (`m9g.xlarge`). The scripts weren't kept, unless there's a link.

## Local files: mapped or read

This is about files that are in the page cache already.

**On its own, reading is faster.** Going through 344 MB in pieces of 1 MB, on the M4 (2026-12-23):

| | 1 thread | 4 threads | 10 threads |
|---|---|---|---|
| Mapped (`mmap`) | 5.4 GB/s | 18.7 GB/s | 28.5 GB/s |
| Read into buffers that are used again | 19.8 GB/s | 44.6 GB/s | 49.4 GB/s |

**Within a query, mapping is faster.** Median in ms:

| | Mapped | Read into buffers |
|---|---|---|
| M4, a filter over plain integers | 14.7 | 17.1 |
| M4, delta-packed | 7.7 | 9.7 |
| Graviton5, plain integers | 18.1 | 19.9 |
| Graviton5, delta-packed | 7.1 | 8.5 |
| Graviton5, `count(*)` of 1 GB of JSON | 18.3 | 33.5 |
| Graviton5, `count(*)` of 0.8 GB of CSV | 24.4 | 35.7 |

Our guess is that copying takes memory bandwidth that the query needs as well, while a page fault mostly costs CPU time.

- **So cached files are mapped, and all others are read by an IO thread.** `mincore` says which is the case. It takes about 0.6 µs per page, so we only ask for one in every 256 KB. A wrong answer only means a slow page fault.
- **On Linux, `mincore` always says yes for files that the user can't write to.** They're always mapped, so threads may have to wait for the disk.
- **Each thread gives back the pages of what it has read,** with `MADV_DONTNEED` ([details](#who-unmaps-a-file)). Otherwise, a single thread has to unmap everything at the end.
- **Reading far ahead makes local queries up to 10% slower,** so they start with two row groups per thread, or 32 MB. For [files on S3](20261228-s3.md#what-made-it-faster), it's the other way around.

### Who unmaps a file

Unmapping takes about 20 µs for each MB that was read. When a single thread did it at the end, that was [4 to 12% of the time](20261230-where-the-time-goes.md#closing-files) of whole benchmarks. Now each thread gives back what it has read once nobody needs it anymore. Graviton5 with 8 cores, 2026-12-31, a new process for each query:

| | Clock | Most memory |
|---|---|---|
| Join Order Benchmark | -6.8% | -29% |
| TPC-H | -4.0% | -23% |
| TPC-H, scale factor 5 | -8.3% | -47% |
| TPC-DS | -1.0% | -8% |
| TPC-DS, scale factor 10, without Q22 | -5.2% | -31% |
| `count(*)` over a CSV file with 0.8 GB | -33% | 66 MB instead of 800 |

The CPU time stays within 1%. Q22 of TPC-DS is left out, because it took 85 to 240 ms from one run to the next at that time, with and without this. That was [something else](20261228-planning.md#when-it-pays-off).

- **Only from 128 KB on.** With 64 KB, the clock was at most 0.4% faster, and with 256 KB, 1% slower. In a small C program, giving back 16 KB at a time took twice as long as unmapping everything at the end.
- **If another part of the statement reads the same table, its pages stay.** Without that, queries that read a table many times, such as Q9 and Q28 of TPC-DS, took 4 to 5% longer.
- **After the second time, the same bytes stay as well.** A program that runs one query after the other over the same files would otherwise map them again each time, which cost up to 7%.
- **Not on macOS.** There, the same call also says that the page cache doesn't have to keep the pages.

### How a file got into the page cache

**On Linux, it can make a query 2.5 times slower,** also in other engines, but less. `count(*)` on 1 GB of JSON, on the Graviton5 (2026-12-24), after the file was dropped from the page cache and then read by:

| | Repeated queries afterwards |
|---|---|
| `cat` | 16 ms |
| Written as a new file by `cp` | 20 ms |
| DuckDB | 23 ms |
| Our engine | 27 to 30 ms |
| Whatever happened on that day before | 41 ms |

- **Our guess:** Linux keeps a file in larger parts if it's read from start to end, and these are faster to map. We read pieces of 1 MB with several threads.
- **What didn't help:** opening the file again for each piece, so that Linux sees each one as a separate reader.
- **For measuring,** read files from start to end before. [Our benchmark](../../crates/cli/benches/engines.rs) does that.

## Opening many local files

Until 2026-12-30, opening 100 files of ClickBench took 15 to 18 ms, for only about 8 ms of CPU time. Each has 105 columns, 3 row groups, and a footer of 34 KB. Most of that was waiting, and not for the disk:

**On Linux, a process with several threads waits for all cores when its table of open files gets too small.** That's at 64, 128, 256 and 512 files, and it's a few milliseconds each time. Opening `/etc/passwd` 1,000 times, on the Graviton5 with 8 cores:

| | |
|---|---|
| One thread | 0.7 ms |
| Next to 8 others that do nothing | 24.6 ms, with four waits of 2 to 12 ms |
| The same, if there was room for more files before these started | 0.7 ms |

So `asmsql` makes room for 16,384 files at its start, which takes 8 µs. Connections to S3 count as open files, too.

**The rest was many small steps.** Best times of `EXPLAIN` in ms, for whole processes in turns, with nothing else on the 8 cores:

| Files | 1 | 10 | 100 | 1,000 |
|---|---|---|---|---|
| Before, `41163dcf` | 1.9 | 2.4 | 11.5 | 98 |
| Now | 1.8 | 2.0 | 3.2 | 14 |

- **All threads open, read and parse files,** each of them one after the other. Before, every step of every file went to another thread and back, and only two threads parsed.
- **The last 64 KB are read at once,** instead of first the length of the footer, and then the footer.
- **Files with the same schema share it.** It's only parsed once, and only compared as bytes for all others. Finding 105 columns by name in 100 files took 1 ms, and now 0.04.
- **A file is only mapped once something reads its data,** so not for `EXPLAIN`, or if the footer rules it out.
- **Listing a folder is enough** if only the last part of a path has wildcards. In general, there's a question to the system for each file.

Source: the first table comes from a small C program that wasn't kept

### The second query of a session

In a session, footers and generated kernels are still there for the next query, and [files are opened while somebody types](../architecture/reading-files.md). Best of 5 sessions in ms, as each tool says it, for a file of ClickBench with a million rows, and for the same rows in 500 files with 105 columns each:

| | First, entered at once | First, typed | Again | DuckDB, first | Again | DataFusion, first | Again |
|---|---|---|---|---|---|---|---|
| **One file:** three sums | 1.5 | 1.3 | 0.9 | 4 | 3 | 4 | 3 |
| The 10 most frequent phrases | 3.0 | 3.1 | 2.4 | 7 | 5 | 8 | 6 |
| One user | 0.7 | 0.7 | 0.4 | 2 | 1 | 4 | 2 |
| **500 files:** three sums | 7.0 | 4.8 | 4.2 | 37 | 28 | 85 | 68 |
| The 10 most frequent phrases | 6.3 | 5.5 | 4.1 | 40 | 30 | 97 | 79 |
| One user | 4.3 | 2.3 | 1.8 | 38 | 29 | 79 | 83 |

- **With many files, opening them is a large part of the first query,** and most of that is gone if the enter key comes 0.3 seconds after the name of the files. With a single file, there's hardly anything to save.
- **Generated code is a part of the rest.** For the three sums over one file, it's 6 kernels in 0.3 ms the first time, and 2 in 0.1 ms after that (`.timing`). The query for one user generates none, and we haven't looked at what else gets faster there.
- DuckDB and DataFusion only show whole milliseconds.

Source: measured on 2027-01-02 with `89250c84`, DuckDB 2.0.1 and DataFusion 56.0.0, on the Graviton5 with 8 cores and nothing else running. Our sessions ran in a pseudo terminal, and the others got the same queries from a pipe. The script wasn't kept

## Snappy

### Why it's slow

Snappy data is a list of elements, which are either new bytes or a copy of earlier output. Where the next one starts is only known after reading this one. **So the time isn't spent moving bytes, but waiting for the next element.** In cycles per element, on one core of the M4 (2026-12-23):

| | Cycles |
|---|---|
| [Google's C++](https://github.com/google/snappy/blob/main/snappy.cc), everything | 8.5 to 10 |
| Only the copying, from a prepared list | 2 to 4.5, but 7.5 for sorted numbers |
| Only going from element to element, as Google does | 7 |
| **Ours, everything** | 4 to 7, and 8.9 for one column |

### What helped

1. **Jumping two elements at a time.** For 2 KB of input, SIMD calculates how large an element would be if one started at each byte. That's mostly wasted, but only takes 0.65 cycles per element. Then a single load is enough to skip two elements.
2. **Four variants,** for short, medium and long elements, and for sorted numbers. About 130 elements from the middle of a page decide which one runs, and that was within 6% of the best one for all columns.
3. **For sorted numbers, the last 16 bytes stay in a register.** They repeat bytes from just before, and loading these has to wait until they've been stored.
4. **Using long literals in place** made queries on data that doesn't compress 5 to 14% faster on the M4. Anything between 2 and 16 KB as the shortest one was the same.

The first three together made whole queries 15% faster on average, and none slower. The exception is `l_orderkey` from DuckDB, where a third of the elements are copies from close by, and many of them longer than 16 bytes.

### What didn't help

- **Several pages at once on one core.** It made our first version faster than Google's, but with the new loop, two are hardly faster, and three are slower.
- **Decompressing in pieces that fit into the cache.** Pieces of 32 KB made queries 5% slower, and from 128 KB on, they were as fast as whole pages. It would still save memory: about 350 KB instead of several MB for each column and thread in ClickBench.
- **Reordering instructions.** Thousands of random orders gained 3%.
- **Copying literals of more than 1 KB ourselves.** The system's `memcpy` was 5 to 8% faster in whole queries.
- **Long literals of plain strings in place.** There are still a few copies between them, and each of those needs up to 64 KB of earlier output. For hexadecimal digits, that made queries 5 to 18% slower.

## zstd

**The C library mostly waits as well.** It takes 25 to 30 cycles for a sequence, which is some new bytes and a copy. Its three numbers are decoded with tables, where each step depends on the one before. Ours takes about 20 with a single block, and 12 to 13 with four at once. (Graviton5, 2026-12-25)

**What helped:** whole queries take 1.34 times less CPU time than with the library, from 1.05 to 1.92 times, and that's about the same for levels 1, 3 and 19.

- **Up to four blocks at once on one core,** also from different pages, because many pages only have one. Whole queries were 1.06 times as fast as with the library with one block at a time, 1.26 with two, 1.27 with three, and 1.32 with four.
- **Decoding and copying in separate loops.**
- **For sorted numbers, the last 8 bytes stay in a register.** Copying went from 17 to 9 cycles.
- **Two literals with one lookup,** where that pays off.

**What didn't help:** fetching the input ahead of time, one kernel for both kinds of tables, storing to eight streams in turns, and keeping the last distances in a vector register.

**Limits:**

- **Pages under about 1 KB** take up to 1.4 times as long as with the library, because building the tables takes 5,000 to 12,000 cycles per block. It didn't show in whole queries.
- **Not supported:** pages with a zstd dictionary of their own, or with more than 512 MB.

## Decoding

- **Short runs of dictionary codes** took almost half of the time of a simple query on ClickBench, where they have about 35 values. The CPU can't predict how many are left at the end of each. Now we always write 8 at once, which made such columns 15% faster. [Since 2027-01-01](#runs-of-codes), it's 16, in a loop of their own.
- **Small functions can stop being inlined** once they're used in one more place. That happened twice, to the choice of a kernel and to the header of a run, which made columns with short runs 6 to 12% slower. It's easy to find by sampling which functions run, and hard to see in the code.
- **Plain strings gain nothing if few rows are left,** because finding one means going through all lengths before it.
- **A hash with the CPU's AES instructions** takes 2.4 ns for a string of 13 to 64 bytes, instead of 3.8 for our first one.
- **Sharing the copies of equal strings** in a result halved the memory for ClickBench's `Title` (230 instead of 458 MB for 1M rows), but took 23% more CPU time. So we don't.

### Pages that end within a batch

We process 2,048 rows at once. In files from DuckDB and in our own, pages always end at a multiple of that. PyArrow starts a new page after 20,000 rows, so some batches need two pages, and then all of their values are read, also if only a few rows are left.

That costs next to nothing. The same `lineitem` with 6M rows from PyArrow 27, once with its defaults, and once with pages of 20,480 rows (2026-12-31, Graviton5, the best of 20 runs): eight queries take between 0.5% less and 3.1% more CPU time, apart from one of 10 ms that was 8% faster. The two with only numbers take 3% more, and those with texts at most 0.6%. PyArrow's page size comes from [`max_rows_per_page`](https://arrow.apache.org/docs/python/generated/pyarrow.parquet.write_table.html).

### Bytes with a fixed length

Such as a hash or a UUID that the file doesn't call one. The values stay in the page, and each of them only gets an address and a length. For 5M rows with 16 random bytes each, on Graviton5 with 8 cores, with the start of the process (2026-12-31):

| | DuckDB | Ours |
|---|---|---|
| `max(b), min(b)` | 49 ms | 3 ms |
| `count(*) ... GROUP BY few`, with 1,000 different ones | 32 | 6.5 |
| `count(DISTINCT b)` | 104 | 21 |
| `WHERE b > 'f'` | 47 | 5.6 |
| `max(md5(b))` | 176 | 77 |

UUIDs take the same time as before, because they become texts.

<a id="runs-of-codes"></a>
### Runs of codes

Parquet stores codes as runs: either one code and how often it's repeated, or groups of 8 packed codes. What our benchmarks read, and the rows that are picked after a filter, on 2027-01-01:

| | TPC-DS | ClickBench | TPC-H | Join Order Benchmark |
|---|---|---|---|---|
| Repeated runs that are read | 27.3M, 13 values on average | 4.9M, 42 values | 0.1M, 9 | 1.8M, 64 |
| Packed ones | 1.4M, 224 values | 4.0M, 33 values | 0.7M, 247 | 3.2M, 207 |
| The same for picking | 28.2M and 1.0M | 6.7M and 5.1M | 0.0M and 0.6M | 2.4M and 2.6M |

- **In TPC-DS, 80% of the repeated runs have 9 to 16 values.** A ticket has about 12 items, all with the same customer, store and date. When picking, 88% of the runs have nothing that's wanted, and the others mostly as a whole.
- **In ClickBench, both kinds take turns,** and 46% of the packed ones only have a single group.

**A run took 20 to 30 cycles,** and wrong guesses about its length were only a smaller part of that. Samples of single instructions showed three other reasons:

- **Two rounds of a loop for each run,** one for its header and one for its values. Now it's one. A repeated run always has the same number of bytes, so the next one can start before anybody knows how long this one is.
- **Waiting for what was just written.** Which rows have a value was written as single bits into a byte in memory, and each row had to wait for the one before. That was 40% of the time of this function. Now 64 of them are collected in a register.
- **Waiting for the header.** If the compiler makes a calculation out of the question which kind a run is, the place of the next header depends on it, and each run takes about 11 cycles more. So both kinds have a branch and a loop of their own.

**TPC-DS takes 5.8% less CPU time in five rounds,** with Q88, Q34 and Q96 at 18 to 19% less, and 6.8% less with five times the data. Two builds of the version before differ by 0.2%. TPC-H and the Join Order Benchmark don't change, and in ClickBench, only single queries such as Q3 and Q30 do, by 6%.

**What didn't help,** in a program with a switch for each: writing 24 values if many runs are longer, comparing 8 positions at once when picking, and collecting levels in a register as well. Unpacking short packed runs right there, without calling a kernel, is nothing in TPC-DS, but 3% in ClickBench. And if many single rows of short runs are wanted, reading everything is faster than going from one to the next, by 2 to 3% in Q75 and Q89.

**Others** have branches for each run: [DuckDB](https://github.com/duckdb/duckdb/blob/main/extension/parquet/include/parquet_rle_bp_decoder.hpp) fills each one with its value, and [Velox](https://github.com/facebookincubator/velox/blob/main/velox/dwio/parquet/reader/RleBpDataDecoder.h) searches how many of the wanted rows are in it. [BtrBlocks](https://www.cs.cit.tum.de/fileadmin/w00cfj/dis/papers/btrblocks.pdf) always writes whole vectors, which made blocks with runs 76% faster. [Parquet-Select](https://www.microsoft.com/en-us/research/uploads/prod/2023/06/parquet-select-sigmod23.pdf) gets slower if both kinds take turns.

## Fields that a query doesn't use, in JSON and CSV

Hand-written code on one core of the Graviton5, in ms (2026-12-24). The JSON file has 852,000 [book reviews](https://snap.stanford.edu/data/amazon/productGraph/categoryFiles/reviews_Books_5.json.gz) with 1.2 KB each, and the CSV file is TPC-H's `lineitem` with 6M rows:

| | JSON, 1st field | JSON, 6th, after a long text | CSV, 1st of 16 | CSV, 6th |
|---|---|---|---|---|
| Convert everything | 439 | 439 | 760 | 760 |
| Look at all fields, but convert only one | 174 | 174 | 717 | 719 |
| Go to the next line after that one | 48 | 134 | 145 | 342 |
| Only find the lines | 35 | 35 | 111 | 111 |

- **Going to the next line early matters most,** in both formats.
- **In CSV, converting hardly costs anything here.** Finding the commas does, because the CPU can't predict where short fields end. So a kernel now marks all of them with a bit, and counts these. The last of 16 columns went from 1,005 to 232 ms of CPU time.
- **In our engine,** the first column takes 21% of the CPU time of all 16 in CSV. In JSON with short lines, it's 36% of all 8 fields, and was 30% before the [check for broken lines](#broken-lines-in-json).

**What didn't help in CSV:** prefetching values, mapping the file in larger steps, and loading the marks again every few columns. **In JSON:** looking for any quote before comparing keys, and learning a new order of keys while reading. Pieces from 256 KB to 4 MB were equally fast, and 128 KB took up to 20% more CPU time.

### Broken lines in JSON

**Checking that commas, colons and values are where they should be isn't free.** It takes about 80 instead of 40 SIMD instructions for 64 bytes. CPU time on a busy Graviton5 (2026-12-25):

| | Slower by |
|---|---|
| Short lines, one field | 31 to 70% |
| 200 fields, only the last one | 45% |
| A field after a long text | 30% |
| Nested values | 22% |
| All or nearly all fields | 3 to 11% |
| `count(*)` | Nothing |

Kuba agreed to that, because broken lines should be noticed. **Still missed:** wrong words such as `tru` in fields that aren't needed. And within nested values, brackets of the wrong kind, a colon in a list, and a comma in place of a colon.

## JSON without an object in each line

The same query as [below](#compressed-csv-and-json) over 2M rows of `lineitem`, and one over 300,000 [book reviews](https://snap.stanford.edu/data/amazon/productGraph/categoryFiles/reviews_Books_5.json.gz), on 8 cores of a very busy Graviton5 (2026-12-29). So the CPU time says more than the time:

| | Size | DuckDB, time | CPU time | Ours, time | CPU time |
|---|---|---|---|---|---|
| `lineitem`, an object in each line | 791 MB | 480 ms | 990 ms | 110 ms | 240 ms |
| An array with an object in each line | 733 MB | 1,390 | 1,290 | 180 | 350 |
| An array in a single line | 793 MB | 1,460 | 1,390 | 170 | 370 |
| An array, pretty-printed | 933 MB | 1,690 | 1,490 | 130 | 430 |
| Reviews, one in each line | 357 MB | 290 | 350 | 60 | 70 |
| An array, pretty-printed | 375 MB | 640 | 550 | 110 | 160 |

- **Finding out where objects end takes 100 to 190 ms here,** which is less than everything else if a query needs several fields, and more if it only needs one. The kernel that marks brackets and strings goes through 9 GB per second, so that's 100 of the 430 ms for the pretty-printed file.
- **DuckDB hardly uses more than one thread for arrays.** Ours can all work at the same time, because a piece only has to know how many brackets are open before it.
- **Many spaces cost little.** The pretty-printed file with each object in a single line, but all of its spaces, takes about a tenth longer than the one without them.
- **Files with an object in each line take as long as before.**

## Compressed CSV and JSON

`SELECT l_shipmode, count(*), sum(l_extendedprice) ... GROUP BY l_shipmode` over TPC-H's `lineitem`, on 8 cores of a busy Graviton5 (2026-12-29). The CSV file has 773 MB, or 225 to 237 MB once it's compressed. The JSON file has 2M rows and 729 MB, or 97 MB with gzip:

| | DuckDB, time | CPU time | Ours, time | CPU time |
|---|---|---|---|---|
| CSV, not compressed | 450 ms | 1,520 ms | 80 ms | 270 ms |
| gzip, one file | 2,170 | 3,190 | 910 | 1,100 |
| gzip, 2,003 files | 3,580 | 13,720 | 340 | 1,150 |
| zstd, one frame | 1,150 | 2,240 | 690 | 890 |
| zstd, frames of 8 MB from `pzstd` | 1,130 | 2,210 | 240 | 910 |
| JSON with gzip | 1,080 | 1,730 | 410 | 580 |

- **Decompressing took 70 to 75% of the CPU time then.** `gzip -d` takes 2.1 s for this file, zlib 1.7, and `zstd -d` 0.87 s. For zstd, it's the kernels that Parquet files use as well, with about 1.2 GB per second.
- **In CSV, frames have to be decompressed as a whole.** A piece only knows whether it starts within quotes once the one before it has been searched to its end. While frames of 8 MB came in chunks of 2 MB, all threads waited for each other.

### gzip with kernels and several threads

On 2026-12-30, gzip got kernels, and several threads for a large file. The same query on the same files, now on a quiet machine, before and after, in ms:

| | Time before | After | CPU time before | After |
|---|---|---|---|---|
| CSV, one file, 8 threads | 900 | 120 | 1,100 | 840 |
| With 4 threads | | 190 | | 730 |
| With 2 threads | | 400 | | 590 |
| JSON, one file, 8 threads | 420 | 83 | 590 | 560 |
| CSV, 2 files | | 120 | | 810 |
| CSV, 8 files | | 90 | | 590 |
| CSV, 2,003 files | 310 | 110 | 1,160 | 690 |
| Like from `bgzip`, half as large | | 66 | | 430 |
| Parquet, 149 MB | 39 | 15 | 104 | 73 |

The times before are from a busy machine, apart from CPU time.

**What makes gzip slow is that nobody can guess what comes next.** In our files, 92 to 97% of all bytes come from copies of 8 to 22 bytes, also in the texts of book reviews. Two thirds of these come right after another copy, and the others after one to three literals. Each wrong guess costs about 13 cycles. So [ISA-L's](https://github.com/intel/isa-l) way of looking up several literals at once doesn't help: with its kernel for ARM, it's half as fast as [libdeflate](https://github.com/ebiggers/libdeflate).

**One core,** in MB per second of output. Ours have the checksum in it, libdeflate's don't:

| | libdeflate 1.25 | Ours before | Ours now |
|---|---|---|---|
| **Files like ours** | | | |
| CSV, 40 files with 386 KB | 1,255 | 884 | 1,857 |
| CSV, one file with 32 MB | 1,307 | 941 | 2,108 |
| CSV with a hash in each line | 576 | 427 | 1,155 |
| JSON | 2,848 | 1,972 | 3,221 |
| Book reviews | 1,090 | 802 | 1,504 |
| **Unusual ones** | | | |
| Random letters (base64) | 502 | 429 | 562 |
| Random digits (hex) | 606 | 450 | 1,256 |
| CSV, only with literals | 503 | 441 | 469 |
| CSV with the fixed codes | 1,331 | 942 | 1,229 |
| Copies from 1 to 7 bytes before | 1,474 | 1,048 | 2,334 |
| Zeros | 29,700 | 16,900 | 13,000 |
| Random bytes, not compressed | 37,100 | 33,300 | 9,750 |
| Blocks with 100 tokens | 374 | 241 | 308 |
| Blocks with a single line | 1,146 | 50 | 549 |

For zeros and random bytes, the difference is only the checksum, which takes 25 GB/s.

- **Decoding without branches takes 5.8 cycles for each token,** which stands for 7.8 bytes in CSV. It's 25 instructions, so it hardly waits anymore. A single place at once takes about three times as long, because every lookup needs the result of the one before.
- **Codes fall into step after 5 to 7 tokens** if someone starts anywhere in a block, and after about 50 at most. For base64, it's 29 and 153. So starting in the middle costs hardly anything. The first design searched for other blocks instead, which was a third slower.
- **In base64, the code for the end of a block only has 7 bits.** A part that isn't in step yet often finds one by accident, so it has to go on after it.
- **4 and 5 places at once are equally fast** on Graviton5, and 6 are slower. We take 5, because the M4 can do more at the same time. That isn't measured.
- **Looking up the next symbol before loading more bits** makes it 8% faster. What's left of the bits before is always enough.
- **A part can overtake the ones after it.** A search has found 48 bits that are one token from their start on, but 8 from nearly everywhere else, forever. So each part needs its own check for the end of the input. Without that, a prepared file made it read behind it.

**Several threads:**

- **A thread needs the last 32 KB before its piece.** [rapidgzip](https://arxiv.org/abs/2308.08955) writes 16 bits for each byte as long as these are missing, and replaces them later. We go through the tokens once with 16 bits in a small buffer, only to find out where the last 32 KB come from, and then once more for the real bytes. Both take about as long.
- **Going back from the end sounded better, but was 5 times slower.** Only 7% of a piece's tokens have anything to do with its last 32 KB. But these have to be followed byte by byte, which took 1.7 ms for each MB.
- **Searching for a block** goes through about 260 MB per second, and needs about 25 KB. In these files, no place was wrong.
- **It takes 40% more CPU time,** so it isn't always worth it:

  | | Before, time | CPU time | Now, time | CPU time |
  |---|---|---|---|---|
  | `md5`, `sha1` and `sha256` for each row, 8 threads | 420 | 2,780 | 380 | 2,870 |
  | The same with 4 threads: no help needed | 713 | 2,800 | 714 | 2,790 |
  | 4.5M groups, 8 threads | 411 | 790 | 148 | 1,050 |
  | 8 files, 8 threads: each has its own | 92 | 595 | 90 | 591 |
  | A filter that finds few rows, with `LIMIT 500` | 26 | 36 | 16 | 73 |

- **Larger pieces of 4 MB** only help if threads share a file. One zstd file with a single frame takes 590 instead of 690 ms with them.

**What's left:** in files with many tiny blocks, making the tables takes half of the time.

### One frame of zstd in several threads

On 2027-01-01, several threads can share a large frame. `lineitem` as CSV, 773 MB once it's decompressed, with the query from above. Before and after, the best of 7, on a quiet machine with 8 cores. With fewer threads, the process only had that many cores:

| | 8 threads | CPU time | 4 threads | 2 threads | 1 thread |
|---|---|---|---|---|---|
| Level 1 | 461 → **134 ms** | 668 → 744 ms | 461 → 225 | 464 → 402 | 662 → 663 |
| Level 3, the default | 595 → **171** | 804 → 839 | 596 → 256 | 690 → 475 | 888 → 892 |
| Level 9 | 579 → **168** | 789 → 774 | 582 → 243 | 643 → 432 | 843 → 767 |
| Level 19 | 642 → **228** | 849 → 826 | 643 → 249 | 586 → 424 | 782 → 740 |

2,000 small files take 114 ms and 741 ms of CPU time, as before. Other queries over the file with level 3, while other programs ran:

| | Time before | After | CPU time before | After |
|---|---|---|---|---|
| About 6M groups | 624 ms | 242 | 837 ms | 879 |
| `md5` of each row | 607 | 338 | 1,437 | 1,494 |
| `md5`, `sha1` and `sha256` | 617 | 389 | 2,233 | 2,294 |
| Four of each: one thread is enough | 1,454 | 1,525 | 6,710 | 6,716 |
| A filter that finds few rows, with `LIMIT 500` | 56 | 41 | 66 | 77 |
| The first 10 rows by price | 619 | 193 | 759 | 791 |
| Book reviews in JSON, 396 MB | 317 | 187 | 397 | 433 |

- **It takes more memory,** 233 instead of 103 MB for level 3, because more pieces are on their way at the same time.
- **How many groups of blocks are on their way** makes a difference. With 8 instead of 14, threads wait for each other more often, and a query takes about 10% longer.
- **Moving the output within one buffer made everybody wait,** because nobody may still read it then. Two buffers that take turns solve that.

**What others do:**

| | One frame |
|---|---|
| `zstd -d`, `zstd -T0` | One thread. `-T` is only about compressing |
| [`pzstd`](https://github.com/facebook/zstd/blob/dev/contrib/pzstd/README.md) | Writes many frames, and only decompresses its own files with several threads. For others, it reads in one thread and decompresses in another |
| [rapidgzip](https://github.com/mxmlnkn/rapidgzip) | Only gzip and bzip2. Its notes say that files from the normal `zstd` tool can't be decompressed in parallel |
| DuckDB 2.0.1 | One thread. In [our measurements](#compressed-csv-and-json), many frames didn't help it either |
| [ClickHouse](https://raw.githubusercontent.com/ClickHouse/ClickHouse/master/src/IO/ZstdInflatingReadBuffer.cpp) | One thread, which calls `ZSTD_decompressStream` in a loop |
| [zstd for Go](https://pkg.go.dev/github.com/klauspost/compress/zstd) | Four steps, each in a thread: blocks, literals, sequences, output. "Concurrency is often limited to utilizing about 3 cores effectively" |
| [Gompresso](https://arxiv.org/abs/1606.00519) | For GPUs. Copies that wait for others run in several rounds, or the writer avoids them, for files that are up to 10% larger |

**Where the time goes** with one thread, for the same file and for book reviews:

| | Level 1 | Level 3, the default | Level 9 | Level 19 | Reviews, level 3 |
|---|---|---|---|---|---|
| GB per second of output | 1.68 | 1.21 | 1.22 | 1.06 | 1.27 |
| Tables | 6% | 6% | 5% | 5% | 7% |
| Literals | 13% | 3% | 3% | 2% | 4% |
| Sequences | 35% | 32% | 24% | 17% | 32% |
| **Copying** | **30%** | **45%** | **56%** | **64%** | **44%** |
| The checksum of the output | 9% | 9% | 6% | 5% | 6% |
| Passing it on, and the rest | 6% | 6% | 6% | 6% | 7% |

**Copying in several threads doesn't work.** That's calculated from the same files:

| Pieces of | 128 KB | 512 KB | 2 MB | 8 MB |
|---|---|---|---|---|
| Copies that need nothing from before their piece, level 3 | 0% | 1% | 4% | 15% |
| Level 1 | 6% | 8% | 12% | 24% |

- **Waiting until it's there** gives exactly the speed of one thread, also with 1,000 of them. The first copies of each block need the last bytes of the one before.
- **Two passes, as we do for gzip,** would work, but cost too much. There, copies reach back 32 KB, so a place in there has 16 bits. Here, they reach back 2 to 8 MB, so each byte of output would need 4 bytes that say where it's from. That's 8 to 32 MB for each thread, which doesn't fit into its cache. We estimate that it would take at least 60% more CPU time.

**What helped instead: preparing copies in other threads.** A copy has to find out which distance it has, whether it's longer than a vector, whether it overlaps with itself, and whether it stays within the output. If others do all of that, copying takes 1.8 ns for each sequence at level 3 instead of 3.6, and preparing 1.7. Why that's so is in the notes about [wrong guesses](20261228-generating-code.md#wrong-guesses-cost-more-than-instructions).

- **For Parquet, that isn't worth it.** In frames of 1 MB, like its pages, everything is in the cache. Then one thread takes 15 to 16% longer if it does both, at levels 3, 9 and 19.
- **With windows of 4 and 8 MB, it's also faster with one thread,** and the whole query takes 5 to 9% less, because whatever is far away is fetched 64 copies before it's needed. So that's always done for windows of more than 2 MB.

## Filters about the names of files

**Finding out which files are needed is worth a separate round of planning.** With a filter about `filename`, we open one file, plan the query with only its names and types, and look at which filters end up next to the table. That also finds a filter outside of a view, where DuckDB opens all files.

2,000 Parquet files with 10,000 rows each, on a local disk with everything cached, on Graviton5 with 8 cores, the best of four in turns, while others used the machine (2026-12-28):

| | DuckDB 2.0.1 | Ours |
|---|---|---|
| Sum of a column in all files | 129 ms | 58 ms |
| `WHERE filename LIKE '%/part=77/%'` | 34 ms | 14 ms |
| The same from outside of a subquery, about a part of the name | 137 ms | 14 ms |
| `WHERE filename = (SELECT max(filename) FROM ...)` | 207 ms | 54 ms |
| `GROUP BY filename` | 177 ms | 104 ms |
| `GROUP BY` a number in the name | 472 ms | 98 ms |

In the fourth one, all files are opened, but only one is read. On S3, opening the first file before all others costs a round trip more, which wasn't measured.

## When memory runs out: other engines

For [spilling to disk](../workdocs/spilling.md) later. DuckDB 2.0.1 and DataFusion 56.0.0 had 300 MB of memory for 20M rows with two columns:

| | DuckDB | DataFusion |
|---|---|---|
| Group by 20M different keys | Works, 538 MB on disk | Works, about 235 MB on disk |
| Sort by two columns | Works, 103 MB on disk | Only with `--mem-pool-type fair`, which isn't the default |
| Hash join with itself | Works, 643 MB on disk | Fails. A sort-merge join works, but has to be turned on |

DuckDB has a limit of 80% of the machine's memory by default, so it spills without any settings. DataFusion's command line tool has none.

**How fast the disk of the Linux machine is** (measured on 2026-12-29, with 2 GB): 132 MB/s for writing directly, and 98 for reading, also with four threads at once. Through the page cache, writing 1 GB took 0.2 s, but 2 GB with `fsync` took 22 s.

## Leaving out parts of Parquet files

Measured on a Graviton5 with 8 cores, next to other jobs (2026-12-29). The table has 10M rows, sorted by time, with random users and MD5 hashes.

**What's in the files depends on who wrote them.** We looked at the footers of files from the newest versions:

| | Bloom filters | Page index |
|---|---|---|
| DuckDB 2.0.1 | For columns with a dictionary | No |
| PyArrow 27 | No | Only with `write_page_index=True` |
| DataFusion 56 | No | Yes |
| ClickBench's files | No | No |
| Ours | Where they pay off | Yes |

- **A dictionary is as good as a Bloom filter, and never wrong.** If all pages of a column have codes, a value that isn't in the dictionary isn't in the row group. That needs the first page of the column, and nothing else is decompressed. So it helps for ClickBench Q20 as well, where a single user takes 5.1 ms of CPU time instead of 11.9.
- **With both,** one hash takes 8 ms instead of 87 in our own file, and one user 4 ms of CPU time instead of 13 in DuckDB's. DuckDB has no filter for the hashes, so nothing changes there.
- **The page index** helps the most if row groups are large, and if the file isn't in memory. The last 10 rows by time take 13 ms instead of 173 for PyArrow's file, and one minute 17 instead of 114. With our row groups of 122,880 rows, the footer alone already leaves out most.
- **If the rows are everywhere, nothing helps,** and nothing gets slower either. That's why we stop asking if the first 16 row groups had no success.
- **DataFusion's `COPY` mixes the rows** if it writes with several threads, so its page index can't rule out anything then. With `target_partitions = 1`, they stay in their order.

## Several threads for one row group

If only few row groups are left, there's nothing to do for most threads. How we split them is on the page about [reading files](../architecture/reading-files.md#how-a-parquet-file-is-read).

**What others do:** ClickHouse reads several columns of a row group at the same time, but its rows one part after the other. DuckDB recommends as many row groups as threads.

**What it brings,** in ms before and after, with 8 cores. The 10M rows are in a single row group here:

| | PyArrow's file, many pages: clock | CPU time | DuckDB's file, one page per column: clock | CPU time |
|---|---|---|---|---|
| `WHERE id LIKE '%abc%'` | 200 → 46 | 206 → 214 | 211 → 166 | 218 → 283 |
| Totals for 30 countries | 39 → 12 | 40 → 47 | 39 → 22 | 41 → 46 |
| Totals for each user | 41 → 15 | 45 → 56 | 38 → 23 | 42 → 48 |
| The last 10 rows of a country | 226 → 25 | 234 → 89 | 234 → 232 | 240 → 240 |
| `sum` of two columns | 14 → 7 | 15 → 20 | 12 → 13 | 13 → 14 |

ClickBench's Q37 to Q40 only read one of our 28 row groups, and take about half the time: 20 → 10, 13 → 7, 11 → 5, and 38 → 21 ms, for up to a third more CPU time. ClickBench as a whole takes 6% less on the clock and 1.3% more CPU time. TPC-H stays the same.

**What it took to get there:**

- **Splitting by time, and not in advance.** The thread that has a row group only gives something away if others have nothing to do. If nobody needs it, it costs nothing.
- **Looking at the pages first.** DuckDB writes one page per column and row group, and whoever starts in the middle has to decompress everything before it. Without looking at that, `LIKE` over 10M rows in one row group went from 210 to 535 ms, with 8 times the CPU time. Now a helper has to have twice as much to do as what that takes, for which we assume 2 GB/s.
- **Time of the thread instead of the clock.** On a busy machine, everything seems to take longer, and then more was given away than was worth it.
- **Two looks in a row have to agree.** All rows of ClickBench Q40 are in one place, so an average over everything says that hardly anything is left to do. But the latest few batches alone can be wrong as well: in one query, a page of 360 MB was only opened after 29% of the rows. That took 200 ms within a single batch, and looked as if everything had become 100 times slower. So a thread looks every 4 batches, and takes the faster one of the last two.
- **Letting idle threads end.** At first, all of them waited until the last row group was done, because it could still give something away. Then they were all woken up and ended at the same moment, in each step of a query. Now they end as soon as everything is handed out, and are started again if somebody needs them. On 8 cores, that took 1.4% off the Join Order Benchmark and 4% off ClickBench, by the clock (2026-12-30). With 32 cores, it should be more, but that isn't measured.
- **The best rows first.** For `WHERE country = ... ORDER BY t DESC LIMIT 10`, the page index says that the last part of a row group is the best one. If it's read first, that takes 10 ms of CPU time instead of 30, for PyArrow's file with 10 row groups.

**Not done:** passing on decompressed pages, which would help with DuckDB's files. And for tables on S3, the latest row of each customer could be found first, and then only its page read, as for local files.

Sources: ClickHouse's [`ReadManager.cpp`](https://github.com/ClickHouse/ClickHouse/blob/master/src/Processors/Formats/Impl/Parquet/ReadManager.cpp), and DuckDB on [tuning](https://duckdb.org/docs/current/guides/performance/how_to_tune_workloads.html)

## Open questions

- How fast are our kernels for zstd, JSON and CSV on the M4? They were only measured on Graviton5.
- How far ahead should copies of zstd be fetched on the M4, and from which size of the window on? `AHEAD` in `generate/zstd/small.rs` and `FAR` in `decompress/stream.rs` are from Graviton5.
- How fast are they on the M4's efficiency cores? At about 1.1 GHz, our Snappy beat C++ by less there, and lost with copies of 64 bytes.
- Could a variant for columns like `l_orderkey` make Snappy faster there?
- How much do the page index and Bloom filters save on real S3? Our limit of 1 MB for a row group is a guess.
- Is 200 µs also the right limit for giving parts of a row group away on the M4, and with 32 cores?
- Can zstd's tables be built faster? And can the second half of a stream be decoded early, because Huffman codes get back in step by themselves?
