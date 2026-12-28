# Parquet files that nobody trusts: detailed plan

Kuba asked for this on 2026-12-26, as one of three things that start after the optimizer.

**Status:** the reader is safe since 2026-12-27, [as built](#as-built). A longer hunt with random files is still running. Kuba agreed to this on 2026-12-26, with the [choices](#choices) below. The rule is his, and the design is from Claude. An agent read the reader and everything that uses its values, about 7,000 lines, and found the places below. Claude checked the first three writes, booleans and bit widths in the code as well. Since 2026-12-27, there are [files that show them](#what-the-first-tests-showed), and nearly all are real.

## In short

- **The rule:** a bad file may return wrong results or crash the query, though a clear error is better. But it must [never make us read or write memory that isn't ours](../clarifications.md#parquet), or run foreign code.
- **Today, a bad file can do both,** in at least 7 ways for writing and 9 for reading. Nearly all of them come from sizes and counts that nobody compares with each other.
- **Nearly all of them only need one check for each page or batch,** and none needs a branch for each value. So this should cost hardly any speed.
- **Wrong statistics are mostly harmless for memory,** but [not everywhere](#whats-harmless), as this plan had claimed at first.
- **The tests come first:** files that are broken on purpose, in a process of their own, with protected memory around each buffer.

## Where we trust a file

### Writes

| | What happens | What prevents it |
|---|---|---|
| **Snappy's own length** | The buffer gets the size from the page header, but Snappy writes as much as its data says. Both the length and the bytes are up to the file, so this is the worst one | One comparison for each page |
| **Sizes that wrap around** | A negative size becomes a huge one, and with the usual extra room added, a small one again. The buffer is too small then | Sizes and counts have to fit into 31 bits, as the format says anyway |
| **`DELTA_BYTE_ARRAY`** | Lengths are added up with 32 bits. If they reach 4 GB, the buffer is too small | Add them up with 64 bits, and compare with what's left of the page, once for each batch |
| **zstd with 1, 2 or 5 literals in four streams** | The last stream starts after its end, and up to 2 KB are written behind the buffer | Require at least 6, as the C library does |
| **Booleans that aren't 0 or 1** | As text, `true` takes 4 bytes and `false` 5, which is calculated as `5 - x`. With other values, the next text is written up to 2 GB away | Only allow the encodings that can't have others, and cut runs to one bit |
| **A dictionary with 2^61 values** | The size of its buffer wraps around | The same as for sizes |
| **Bit widths over 32** | They select the kernel from a table, so a too large one selects a kernel for something else. One of these reads from any address | One comparison for each page or miniblock |

### Reads that can end up in a result

| | What happens | What prevents it |
|---|---|---|
| **Codes of a dictionary** | They're never compared with its size. For texts, what's there is then used as an address | Numbers: fill the dictionary up to the next power of two, so that every possible code is valid. Texts: find the largest code of each batch with SIMD |
| **Codes without a dictionary** | They use the texts of an earlier row group, whose memory may be gone | Clear it |
| **Lengths of strings,** plain or `DELTA_LENGTH` | A too large one moves everything after it | One comparison for each batch, at its end. Before that, plain strings can still crash the process |
| **Distances in Snappy** | A copy can start up to 64 KB before the output | 64 KB of zeros in front of it, which only costs memory |
| **Distances in zstd** | The same, up to 4 GB | [To be measured](#the-one-real-tradeoff) |
| **Streams in zstd** | They can go on before their start, for up to 90 KB | Compare where each one ended |
| **`BYTE_STREAM_SPLIT`** with too few values | Reads behind the page | One comparison for each batch |
| **Where a column starts and ends** | With a position close to 2^64, it's in front of the file | Compare with the size of the file when it's opened |

Some others can only crash the process: too many sequences or literals in zstd, for example, which are noticed right afterwards. And one also happens with good files: old timestamps (`INT96`) are read up to 20 bytes too far, though these bytes are never used.

**One more write** came up in the tests: miniblocks of delta-packed numbers whose size isn't a multiple of 8. The kernel gets 0 groups, counts down from there, and never stops writing. The list had it as an endless loop.

**Endless loops** aren't about memory, but they'd be the most common result of a broken file. They come from checks that only exist in debug builds. The same goes for lists and counts that ask for huge amounts of memory.

### What's harmless

- **Wrong smallest and largest values, and wrong counts of nulls, with one exception.** If a footer says that a column is between 5 and 2,000,000,000, but it has -1, `CAST(a AS VARCHAR)` writes 16 digits where there's only room for 11. So memory must never be sized by what a value can be according to a file. (Corrected on 2026-12-27, after a test had shown it) Everything else only gives wrong results. We use these values to pack rows into fewer bits, to choose between 32 and 64 bits, and to leave out checks. If they're wrong, bits end up in the wrong place, but texts and positions of rows have a number of their own. Joins only use the smallest and largest values that they've stored themselves. So there's no need to compare the values with the footer.
- **Text that isn't valid UTF-8.** The kernels for text are made for that already, and are tested with it.
- **One open point:** window functions leave out a check for frames that contain the current row. If a value wraps around, a frame might start one row after the last one. A file that was made for that returned rows and didn't crash, in four queries. Random files keep trying it.

**So there's a rule for everything that's built from now on:** a position in memory never comes from what a footer says, but only from values that we've seen or checked. That matters for the [optimizer](20261225-optimizer-plan.md) as well, because it collects such facts.

### What the first tests showed

An agent built 59 files on 2026-12-27, with one wrong number each, and read them with a release build, each in a process of its own:

- **All seven kinds of writes** crash the process, never end, or need more than 3 GB.
- **Reads do end up in results.** One file returned numbers from another file that was mapped in front of it, and another one text from another table of the same engine.
- **66 of 600 random broken files** went wrong as well. Files without a change never did.

**How the tests find leaks:** each file is read twice, with a different pattern in unused memory, and with a protected page on the other side of each buffer. If the results differ, something came from outside of the file.

## What others do

- **The Parquet format** has nearly the same rule as we do. Errors and unexpected data are fine, but memory must not be damaged, no code may run, and nothing from outside of the file may be disclosed. ([security model](https://parquet.apache.org/docs/asf/security/))
- **Google's Snappy** promises not to crash with corrupted or malicious input ([README](https://github.com/google/snappy/blob/1.2.2/README.md)), and compares each copy with the start of the output ([its code](https://github.com/google/snappy/blob/1.2.2/snappy.cc)). We don't use it, but [our own](20261223-snappy-experiments.md).
- **zstd's C library** checks the literals, the output and the distance of each sequence, and where each stream ends. (version 1.6.0, `zstd_decompress_block.c` and `huf_decompress.c`)
- **DuckDB** finds the largest code of each batch and compares Snappy's length with the header. Still, it [says](https://duckdb.org/security) not to open files from people that you don't trust. It had a [stack overflow](https://red.anthropic.com/2026/cvd/findings/ANT-2026-QRPT15J8) from a bit width that nobody checked, just as in our list.
- **Arrow's C++ library** lists its Parquet reader among the parts that are [made for untrusted data](https://arrow.apache.org/docs/cpp/security.html), and [tests it with random files](https://arrow.apache.org/docs/developers/cpp/fuzzing.html) all the time. That has found [writes](https://osv.dev/vulnerability/OSV-2020-42) and [reads](https://osv.dev/vulnerability/OSV-2025-834) outside of its buffers.
- **Rust's `parquet` crate** finds the largest of 16 codes at a time, and checks each plain string. (version 60.1.0)

An agent read all of this, the code only in the relevant parts, and some of the web pages only through a tool that quotes them.

## Design

1. **Everything about sizes is checked where a page or column is opened,** and nowhere else. After that, code may rely on it. This alone removes most of the writes.
2. **Everything about values is checked once for each batch,** after it's decoded and before anybody uses it.
3. **A panic in a worker becomes an error of the query,** which says that the file is broken, and in which column. The process goes on.
4. **Rust's checks for overflow stay on in release builds** for the `runtime` crate. Then a size that we forgot ends in a panic, and not in a small buffer. The hot loops are in generated code, so this should cost little. If it does cost something, only the reader gets them.
5. **There's no option to turn the checks off,** because nobody would know when it's safe to.

### The one real tradeoff

**Distances in zstd** can reach far back, so some zeros in front of the output aren't enough. Two ways will be measured:

- **Check each sequence in the kernel.** That's exact, and takes about 3 instructions. The agent guesses 2 to 3% of the time for decompression.
- **Use the table of each block,** which says how large its distances can be at most. If that's less than what's in front of the output, there's nothing to check. Only other blocks need to go through their sequences.

## As built

**In `runtime`, everything that a file says is checked with one of two small functions** (`broken.rs`). If a check fails, reading stops, and the query gets an error with the file and the column. A panic that nobody thought of ends in such an error as well.

**What it was tested with:** 84 files that show a known place, 58,000 random broken ones, and the 65 broken files that DuckDB's source contains. None of them crashes or reads other memory. In the last 50,000, two of 173,649 queries hit the limit of 10 seconds, because their footers claim millions of rows. About 0.8% of the queries end with a technical message, such as "range end index 9 out of range", which still names the file and the column.

| What it costs, over 42 queries with all encodings | On average | The most |
|---|---|---|
| Sizes, pages, dictionaries and strings | 0.4% | `DELTA_BYTE_ARRAY` 5%, and 1.3% after its check moved into the kernel |
| Plus Snappy and zstd | 0.8 to 0.9% | zstd on sorted numbers, 4 to 5% |
| Plus Rust's checks for overflow in release builds | about 1.4% | one zstd column, 6% |

Measured by the agent that built it, on one thread of a Graviton5, 12 processes for each version in turns. The last line comes from 25 of the queries. In our own benchmark, 96 queries over files got 1.5% slower on average: ClickBench 1.1%, zstd 3.9%, and short queries that mostly read footers 5%. Columns that are almost entirely null were up to 16% slower at first, and are as fast as before since the levels of nulls have a loop of their own for each kind of run.

**Both open tradeoffs are decided:**

- **The length of each plain string is checked exactly, and it costs nothing.** The CPU has to wait for the next length anyway.
- **Distances in zstd are compared in the kernel.** That's exact as well, and takes 0.8% of a query over zstd.

**Zeros instead of a check** are in front of Snappy's output (64 KB), and of zstd's Huffman streams (90 KB, only if they are close to the start of their column). So each thread needs a bit more memory for each column.

**Kernels may read up to 128 bytes past the end of a page,** on purpose. What's there is always 0, so nothing from another file can end up in a result.

**Text that functions make counts towards the memory limit** of a query, such as in `repeat('ab', n)`. That has nothing to do with files, but came up here: it could end the whole process before.

**Not everything that looks broken is:** some writers leave out the end of the last group of differences in a page. A check for that would have rejected valid files, so there isn't one.

**Memory of our own isn't enough to be safe.** Buffers are reused, so what's left in them can be from another file. It's cleared wherever a broken file could reach it.

**What it takes in memory:**

- **The memory that the reader itself takes** counts towards the limit of a query since 2026-12-28, as Kuba decided. That's pages, dictionaries, texts that share their beginnings, and lists. A file made for it could ask for up to 2 GB for a page, and 4 GB for a batch of strings that share their beginnings.
  - **It's fairly exact:** the smallest limit that works is within about 10% of what's really on the heap. For all 105 columns of ClickBench, that's 146 MB with one thread, and 552 with four.
  - **If memory is scarce, fewer threads read.** Otherwise, a query over all of these columns would fail with a limit of 500 MB, which used to work. How much each one needs is a guess from the footer, which is within a factor of 2 for 12 of 13 files. `sqlasm --record` says when that happens. (Claude)
  - **Not counted:** footers, the buffers for JSON and CSV, and short-lived copies while dictionaries and some decimals are decoded.

**What isn't covered,** from the last report of the agent that built it (2026-12-27):

- **The M4 and macOS,** where nothing was tested or measured yet.
- **How long a query takes.** The number of rows is only a claim, and a valid file of a few KB can have billions of them. Only cancelling helps.
- **Several threads and S3,** where no broken file was tried. The reader is the same.
- **Buffers under 512 bytes** aren't next to protected memory in the tests, so a mistake there only shows if it changes a result.
- **Structs and maps,** which aren't supported yet. Their levels need the same checks. [Lists](20261225-lists-plan.md#as-built) are supported since 2026-12-27, and were tested with 6,300 random broken files.

**For a longer hunt** after larger changes to the reader: `BROKEN_SEED=... BROKEN_FILES=10000` with the test `random_files` in `tests/broken`. 10,000 files take about 3 minutes.

**Some files are an error now** that could be read before: those with more nulls than rows, with pages that have fewer rows than their row group, or with columns outside of the file. There are also limits that no real file should reach, such as 2^48 rows.

## Testing

**Our tests hide the worst cases today:** debug builds stop when a number wraps around, and release builds don't. So these tests need a build without such checks.

1. **Files that are broken on purpose.** Our [writer for random files](../current_status.md#random-parquet-files) already creates nearly everything that the format allows. It gets a way to replace a single number: a size, a count, a width, a code, a length, a distance, or a bound. Changing random bytes comes on top, but mostly breaks the footer only.
2. **Protected memory around each large buffer.** Tools that check memory accesses can't look into generated code, but a page that nobody may read works for it as well. That exists for a few tests already.
3. **Each file in a process of its own,** with a time limit. A result, an error or a panic is fine. A crash with a signal, or no end, is a failure. New memory is filled with a pattern that must never appear in a result.
4. **Kernels in the interpreter,** which checks every access, now with bad input too.
5. **65 broken files** that DuckDB and Arrow collected. DuckDB's source, which we have, contains them.

The queries use everything that depends on bounds: text from numbers and booleans, groups, sorting, medians, windows and joins.

## Steps

| | What |
|---|---|
| 1 | The tests. Each place in the lists above gets a file that shows it, and fails |
| 2 | Checks when pages and columns are opened, and for booleans |
| 3 | Strings and dictionaries, and errors instead of endless loops |
| 4 | Snappy and zstd |
| 5 | Panics become errors, and random broken files run for a few hours |

**One agent** builds it, next to `WITH RECURSIVE` and [lists](20261225-lists-plan.md). Lists change the reader too, because they add nested columns, so the two agents have to know about each other. The reader for nested columns follows the same rule from the start.

## Goals

- **No broken file causes a crash with a signal, an endless loop, or bytes from outside of the file in a result,** in at least a million random ones.
- **Queries over good files get as little slower as possible.** Kuba would accept up to 10%. Claude expects about 1% on average, because nearly all checks are for a whole page or batch. What each check costs is measured, so that we know where the time goes.
- **The error names the file and the column.**

## Choices

Kuba decided on 2026-12-26:

1. **Up to 10% slower is acceptable,** but we try to do much better, as long as it stays safe.
2. **There's no option to turn the checks off.**
3. **Files that another program changes while we read them** are left out.

## Not included

- **Files that change while we read them.** If another program shortens a file, the process crashes, which the rule allows. Files from S3 are read into our own memory, so it can't happen there.
- **Files that only take long, or need much memory.** The [limits of a query](../clarifications.md#execution-and-io) are for that.
- **JSON and CSV.** They have [the same rule](../clarifications.md#json-and-csv) since the beginning, and are tested with broken files.
