# Reading Vortex files

The second extension, for step 14 of the [action plan](../current_status.md). It needs [the interface](extensions.md) before a query can use it. Until then, `crates/vortex` has functions of its own. **Steps 1 to 4 are built:** [the first two](#what-steps-1-and-2-showed), [kernels for numbers](#what-step-3-showed), and [conditions](#what-step-4-showed). What's in these files, what we measured, and where all numbers come from, is in the [notes](../research/20261230-vortex.md). The test programs, with a small reader and the kernels, are in `local/experiments/vortex/`.

**Goal:** `FROM 'orders.vortex'` works like a Parquet file, also with many files, folders and S3. It's faster than the library that everybody else uses, and a broken file never makes us use memory that isn't ours.

## What the measurements say

1. **Vortex files are 24 to 34% smaller** than Parquet with Snappy, but not smaller than with zstd. DuckDB and DataFusion answer most queries 1.5 to 8 times as fast from them. In 10 of our 23 test queries, they're even faster than we are over normal Parquet files. Over version 2 of Parquet, with deltas instead of plain numbers, it's 5, and all of them are about texts.
2. **There are hundreds of chains of encodings, but few parts.** Most numbers are packed, and then go through one to three simple steps.
3. **A single loop for a chain is 1.6 to 2.9 times as fast as the library's decoder** for numbers, and saves more if the values aren't stored at all: a price takes 0.14 ns, and 0.10 if only the sum is needed. TPC-H Q6 took 2.7 ms on one core in our test, and 21 in DuckDB and DataFusion.
4. **Texts take as long as in the library** if all of them are decoded. So we have to decode fewer. The library runs `LIKE '%x%'` on the compressed codes. We have to do that as well, and in our test it was 1.1 to 3.6 times as fast as DataFusion. For everything else, such as two parts or `upper(x)`, the others decode all texts, and are slower than we are over Parquet.
5. **A reader can start at any 1,024 rows.** In Parquet, a page has to be decompressed from its start.

## Where we go further than others

- **Small batches that stay in the cache,** with kernels for exactly these numbers of bits and steps. The library decodes whole pieces into new memory.
- **Steps are merged into unpacking where that's faster,** which is adding a number and doubling its size. We expected that of whole chains, but [measured](../research/20261230-vortex.md#one-kernel-for-a-chain-or-one-for-each-level) that it differs.
- **Conditions on the packed numbers.** The constant is moved into the encoding once for each piece, so `l_shipdate < '1995-01-01'` compares 12 bits.
- **Patterns on codes,** without any promise from the writer about how it split the texts.
- **Any thread can take any 8,192 rows** of a file. So a query over a single file uses all cores from the start, and threads can help each other nearly for free.

## Our own reader, and no crate

| | The library | Our own |
|---|---|---|
| Crates that we don't have yet | 221 | None |
| Kernels for our own chains and conditions | No | Yes |
| Broken files | Panics are fine there, and it's far too much code to check | A few places with checks |
| New encodings | Come with an update | We have to add them |
| Effort | Little | About 5,000 lines, by our estimate |

**The structure needs little code:** our test reads FlatBuffers and Protobuf in 60 lines. The formats of both are fixed, and we only need a few fields.

## How it works

### Opening

1. **The last 256 KB** in one read. In our files, that's everything about the structure, and also all zones. If not, the rest is fetched.
2. **The schema** from the footer, and facts from the statistics of the file: the smallest and largest value, nulls and sums. As in Parquet, they can answer `min`, `max` and `count(*)`, if they're marked as exact.
3. **The layout** becomes a plain list for each column: pieces with their first row, segment, zones and dictionary.

**Zones are only read for columns with a condition,** and give ranges of rows, like the page index of Parquet. After that, `parquet/index.rs` can do the same for both.

### Parts

**A part is a range of 65,536 rows,** or a multiple of 8,192 if few of them are left. All columns have pieces of other sizes, so a part names every segment that it overlaps. A segment is fetched once, and stays until the last part that needs it is done.

**Threads start with parts that are far from each other,** so that they don't wait for the same segments. With a `LIMIT`, they start with the first ones.

### Chains

**When a segment arrives, its tree becomes a chain:**

```
decimal_byte_parts(for(bitpacked, patches))  →  Packed 24 of 32 bits, + 90100, patches, as 64 bits
dict(codes: bitpacked, values: i64)          →  Packed 14 of 16 bits, look up, as 64 bits
runend(ends: bitpacked, values: bitpacked)   →  Runs of two chains
```

- **One or two kernels for each chain:** unpacking also adds a number and can double the size, and a second kernel does the rest. `Chain::split` has the rule for that, and the reasons.
- **The key of a kernel** is the size and number of bits, the steps, and the result. Numbers such as the reference are arguments. So all pieces and files share the kernels. A second kernel doesn't depend on the number of bits.
- **Whatever isn't a known chain** is decoded by plain Rust. That's also what the tests compare kernels with.
- **Patches come after it,** in a small loop.
- **What isn't about single rows is decoded once for each piece:** dictionaries, the ends and values of runs, and patches with their places. All threads share that.
- **Batches fit:** 2,048 rows are two blocks, and pieces from the official writer start at multiples of 8,192. If another writer doesn't do that, a batch is put together from two pieces.

**In which order values are written doesn't matter for speed,** so we always write rows in order. For several columns in one loop, eight steps of 128 rows cover a block with all sizes.

### Texts

- **OnPair and FSST** decode into a buffer for each batch, and then become our 16 bytes with the packed lengths. One check for 1,024 codes makes sure that there's room.
- **Only some rows** can be decoded on their own, because the offsets say where each one starts.
- **Shared dictionaries** are passed on as such, and only decoded when something needs the texts.
- **`LIKE '%x%'` runs on the codes** of OnPair, and `=` and `IN` look at the lengths first. Everything else, and FSST at first, decodes the batch and uses our normal functions.

### Conditions

In this order, and each one only for the rows that are left:

1. **The file:** its bounds.
2. **Zones:** bounds for each 8,192 rows.
3. **Pieces:** whether any value can match, going by what's there once for many rows: the entries of a dictionary, the values of runs, or how large packed numbers can be. If not, nothing is unpacked.
4. **Everything else** gets the values, and the engine's filter looks at them.

**Later, if the engine takes a bit for each row** instead of values: conditions on the codes of a dictionary, in 0.02 to 0.06 ns for each row. For other packed numbers, that [isn't worth it](../research/20261230-vortex.md#conditions-on-packed-numbers).

**Up to 5% of the rows,** the other columns read single values, and otherwise whole batches. That's measured while the query runs, as for Parquet.

**Shared with Parquet:** ranges of rows from bounds, results for each entry of a dictionary, moving values for nulls, sharing work between threads, and picking rows. These should move out of `parquet/` in step 3 of the [interface](extensions.md#steps).

### Types

| Vortex | Ours |
|---|---|
| Integers with and without a sign, `f32`, `f64`, `bool`, `utf8` | The same |
| `f16` | `FLOAT` |
| `binary` | `BLOB` |
| `decimal` with up to 38 digits | A decimal |
| `vortex.date` in days or milliseconds | `DATE` |
| `vortex.time`, `vortex.timestamp` | `TIME`, `TIMESTAMP`, or with nanoseconds `TIME_NS` and `TIMESTAMP_NS`. With a time zone, `TIMESTAMPTZ` |
| `vortex.uuid` | Text |
| Lists, also with a fixed size, structs and maps | The same |
| A file with something other than a struct | One column, called `value` |

## Files that nobody trusts

[Our rule](../clarifications.md#parquet) is the same as for Parquet. **Most checks are only done once for each segment.** What's left are values that become addresses:

| | What could go wrong | Check |
|---|---|---|
| Structure | Places outside of the file, the wrong number of children, trees that are endless or use the same node many times | Once: every place, 64 levels, and at most about as many nodes as there are bytes for |
| Packed numbers | A buffer that's too short, more bits than the type has | Once: its size has to fit exactly |
| Patches | A position outside of the batch | A comparison for each patch |
| Codes of a dictionary | An entry that doesn't exist | None if the dictionary is filled up to all codes that the bits allow. Otherwise, the largest code of a batch |
| Runs | Ends that go back, or beyond the last row | Each end is limited to between the last one and the end of the batch |
| OnPair, FSST | Tokens outside of the dictionary, more bytes than there's room for | Once: all tokens. As codes above. Then the room for 1,024 codes at a time |
| Lengths of texts | More than was decoded | Their sum for each batch |
| Offsets of texts and lists | They go back, or outside of the buffer | For each value, with vectors |
| `varbinview` | Any address | The buffer and end of each long text |
| The end of a buffer | Kernels read whole vectors, so up to 16 bytes further | None for each value. There's room after each buffer, as for pages of Parquet |
| Alignment | A buffer that isn't aligned | None, our kernels don't need it |
| Few bytes for many rows | A query that never ends | Batches bound the memory. The time isn't limited, as with Parquet |

- **Nothing in a file is ever run.** Today, there's nothing that could be. If later files bring decoders in WebAssembly, we don't use them.
- **Wrong bounds and sums give wrong results,** as in Parquet, but sizes of memory never come from them.
- **The tests for broken Parquet files** find leaks in any format. They get Vortex files with wrong numbers in every field.

## What's left out at first

An error is only raised if the query needs that column. It names the column, what's in it, and what helps:

```
column `payload` of events.vortex is stored as `vortex.pco`, which can't be read yet. Files that were written without the
"compact" option don't have it.
```

- **`pco` and `zstd`,** which only compact files have. We have zstd already, so that one follows soon.
- **`variant` and `parquet.variant`,** tensors, geographic types and unions.
- **Everything that isn't frozen,** such as `vortex.patched.integer` or `fastlanes.delta`. The same name could mean something else tomorrow. Deltas are in `preview`, the step before `core`, so they'll probably come, and aren't much work.
- **Files without a schema,** with encryption, or with another version than 1.
- **Writing.**

## Does it fit into the interface?

`FileFormat`, `OpenFile`, `Table` and `TableScan` are enough for the main path. The [seven additions](extensions.md#tried-on-paper) from PostgreSQL help here, too: `estimate`, because the footer has the size of each column, a type for conditions, and `parts` that look at what's known by now. These don't fit yet, the most important ones first:

1. **Several parts need the same bytes.** In the interface, each part says what has to be fetched, and gets it for itself. Here, codes for 500,000 rows are one segment, and a dictionary can belong to the whole file. **Proposal:** a part names pieces of the file by their place. The engine fetches each one once, counts it once, and keeps it until the last part that named it is done.
2. **Conditions are answered for each batch.** `takes` says yes, roughly or no before anything is read. But how a piece is encoded is only known once it's there. **Proposal:** `takes` can also say "I'll try", and then `Columns` has `fn test(&mut self, condition, rows) -> Option<Bits>`. If it returns nothing, the engine gets the values and tests them itself. Parquet could use the same for its dictionaries.
3. **Reading in steps before there are parts:** the footer, then the zones of the columns with conditions, and then data. **Proposal:** `parts` gets the same function for fetching as the engine uses, with its budget, its requests at the same time, and a cache. Parquet needs that for its page index and Bloom filters.
4. **Something that's kept for a piece,** such as the result of `LIKE` for each entry of a shared dictionary, or the kernel's arguments. Several threads need it, and it's calculated once. **Proposal:** each piece has a place for one value of the format's own, which goes away together with the piece.
5. **Dictionaries need an identity.** "These are codes, and here are the values" isn't enough if the next batch has the same ones. **Proposal:** a number that's the same for the same dictionary.
6. **A batch with a single value,** or a few runs. **Proposal:** a constant as another kind of column, next to values and dictionaries. Folders such as `year=2024` need that as well. Runs can wait.
7. **New instructions.** Our `backend` has one table with all of them. We can add the 25 that are missing there, but an extension from somebody else couldn't. **Proposal:** leave it like that, and say so in the documentation.

## Steps

1. **Structure and plain Rust:** opening, schema, statistics, and a simple decoder for all encodings in the frozen editions but those that are left out. Tests read small files from versions 0.36, 0.54 and 0.99 and from DuckDB, which a script writes and which are checked in. The results have to be the same as from Parquet files with the same data.
2. **Broken files,** with the tests that we have for Parquet. This comes early, so that each kernel after it is tested as well.
3. **Kernels for numbers:** chains, dictionaries, runs, nulls and patches, and parts for several threads. Random chains are compared with the simple decoder.
4. **Conditions:** zones, dictionaries, and packed numbers.
5. **Texts:** OnPair and FSST, then patterns on codes. In between, the format is [connected to the engine](#connected).
6. **Lists, structs, maps, and zstd.**
7. **Measuring:** ClickBench, TPC-H and TPC-DS as Vortex files against DuckDB and DataFusion, on 32 cores, the M4 and S3.

After step 1, everything works, but slowly. **The goal for step 7:** faster than both others in every query that reads much, and never slower than ours over Parquet with the same data, also with version 2.

## What steps 1 and 2 showed

**Built:** `crates/vortex` reads every encoding of the frozen editions, apart from those that are left out, with simple decoders. `src/lib.rs` says which file does what. It has no unsafe code, and depends on nothing but `extension`.

- **Writers share equal parts of a tree.** A file without rows has 62 layouts in 288 bytes, because the same one is used again and again. So the limit for the number of nodes can't be strict. For layouts, it's an eighth of the bytes, plus four for each type. For arrays, it's a quarter of them. Both have a few more for tiny files.
- **Limits of texts have two forms.** The smallest text is stored as it is. The largest one is a struct with a second field, because there may be no limit once it's cut off.
- **Older files have more statistics,** such as sums, and their types depend on the column. We only decode those that we use.
- **`decimal` can be stored with any width** in older files, and only with one in newer ones.
- **The parts that a query reads can't be larger than the file.** Otherwise, a small file could name the same bytes many times, and need any amount of memory.
- **Overflows are errors in this crate,** also in release mode. That's a setting in `Cargo.toml` for this crate alone. Kernels aren't affected by it.

**The test files** have 0.98 MB together, and are written by `scripts/vortex_files.py`. They come from versions 0.36, 0.54 and 0.99, and from DuckDB. The official writer never uses some of the encodings on its own, so `scripts/vortex_encodings` writes these with the library. All values are the same as in Parquet files with what the official library reads from them. Only `f16` and a column that's nothing but null are tested on their own, because we can't read these from Parquet. One test checks that each encoding is in one of the files.

**Broken files** are tested as for Parquet, in `tests/broken/`: with memory around all larger buffers that can't be accessed, and twice, with different bytes in new memory.

- **Every number** that says something about a file was changed to up to 19 others: in the schema, the layouts, the statistics, the footer, and the descriptions of arrays with their settings. That's 441,550 files. Usually, the test takes one in 23 of these changes, which misses some mistakes, so `BROKEN_ALL=1` should run after larger changes.
- **It found one bad mistake:** a text in a column of lists was passed on as it was, so generated code would have trusted its bytes as counts and places. The same went for decimals with more than 18 digits. Only the test that looks at everything in a list noticed it.
- **60,000 files with random changes** and 25 that are made by hand are fine as well. Some of these say that they have 2^47 rows, or runs in runs in runs.
- **A wrong file is an error, and never a panic** that gets out of the crate.

## What step 3 showed

**Built:** all chains of numbers that writers make, with nulls, patches, runs and dictionaries, for all rows and only some. `Scan` belongs to all threads that read a file, and each of them gets `Batches` for its rows. The code is in `scan.rs`, `numbers.rs`, `bits.rs` and `kernels/` of `crates/vortex/src/`.

- **All 99 columns with numbers in five tables of TPC-H and in one file of ClickBench have a fast way,** and take 0.07 to 1.8 ns for each value.
- **Timestamps and floats aren't in there,** so we measured them in a file of our own, with 2M rows. Moments in three parts take 0.75 ns, or 0.92 if they're in milliseconds, and those that are only packed 0.28. Prices as doubles take 0.36 ns, and doubles with random digits 0.98.
- **There are few kernels:** at most 31 for our 23 queries, which take 2.1 ms to compile altogether, and 7 for TPC-H Q6. More is in the [notes](../research/20261230-vortex.md#what-our-kernels-reach).
- **Reading in parts of 65,536 rows** takes about 0.005 ns more than all rows at once, because pieces are only opened once.
- **A single row takes 5 to 7 ns** if it's unpacked on its own. That's done for up to a 20th of the rows of a batch. Runs, and dictionaries with other codes, always go through the whole batch.
- **0.03 to 0.05 ns for each value are lost around the kernels,** or about 80 ns for each batch and column. It's spread over many small functions, so we left it.
- **Kernels only get checked numbers:** `kernels/run.rs` is the only module with unsafe code. The largest code that the bits allow has an entry in each dictionary, and other codes are checked. The kernel for runs is safe for any ends.
- **A chain has at most 6 steps,** because kernels are never dropped, and a file could otherwise need any number of them.
- **Broken files with kernels are fine:** all 441,550 files with a wrong number, 20,000 with random changes, and those that are made by hand. The first run found that a dictionary with four billion equal entries needed too much memory.
- **100,000 random chains found another mistake:** a number that no row has could be outside of its type, and a valid file was an error then. A quick test has that case now.
- **Three attempts to make timestamps faster didn't help,** because we only guessed where the time went: other loops for putting the parts together, and fewer rows at a time. What helped was looking at how a writer stores them: the days are a dictionary over runs, so they're multiplied once for each entry.

**What still goes through the simple decoder:** `f16`, booleans with a byte each, decimals that are stored with 128 bits, dictionaries with nulls among the entries of a block, and more steps over a dictionary or runs if the numbers have less than 64 bits. The official writer had none of these in the files that we measured. Texts, lists and structs with nulls come in the next steps.

## What step 4 showed

**Built:** `VortexFile::needed_rows` says which rows can match some `Conditions`, with the rules of the engine. It reads the zones of all columns with a condition at once, so it can run before anybody asks for rows. `Scan::only` takes the same conditions, and then batches from pieces without a match don't come. The code is in `conditions.rs`, `file.rs` and `scan.rs`.

- **Finding `l_orderkey = 3000000` in 6M rows takes 55 µs,** and nearly all of that is for the zones.
- **Texts are included,** if a piece has few different ones: up to an eighth of its rows, and at most 65,536.
- **Comparing packed numbers is left out.** The reasons and numbers are in the [notes](../research/20261230-vortex.md#conditions-on-packed-numbers).
- **Random conditions of all kinds** are tested over each column of all files. Broken files are read with conditions as well, and all 441,550 with a wrong number and 20,000 with random changes are fine.
- **For the interface:** `Statistics::known` gives what the engine's rules want for each zone. So zones can also be [pieces](extensions.md#a-table-says-what-it-knows-and-the-engine-does-the-skipping), once they were read.

<a id="connected"></a>
## What connecting it to the engine showed

**Built, before texts were done, so that people can use it:** `FROM 'x.vortex'` and `read_vortex(...)`. All of it is in `src/format.rs`, which only needs `extension`. `main.rs` of the program is the only other place that names Vortex.

- **The simplest way came first:** a part has up to 65,536 rows, and says which bytes these need. Everything that saves work came after that.
- **Every column of all test files returns the same as over Parquet,** in more than 2,000 queries: as it is, sorted, grouped, joined, filtered in several ways, cast to text, and with a `LIMIT`. If a query is an error, it has to be the same one.
- **Folders, `filename`, row numbers and joins over several files** worked at the first attempt, because all of that is in the engine.
- **Broken files go through the engine as well.** That found that a list of parts, made in advance, is dangerous: a file with a few hundred bytes can say that it has 2^47 rows. Now each part is made when it's needed. And a file with 2^40 rows or more is an error, because the engine can't number them.
- **What was missing in the interface is there now:** a common way to match the columns of several files, how to choose rows for a sample, memory for `prepare`, and parts that fail.

**What saves work:**

- **A piece of a table has 65,536 rows,** or more if a file has over 4 billion. What's known about one comes from its zones, usually eight of them. They are read by `prepare`, for the columns with conditions and those that decide which rows are the best ones. Until then, a piece only knows what the file says about whole columns.
- **The engine leaves out pieces, and the format zones within them.** For that, it only has to skip ranges of rows.
- **If zones can't be read, or if there's no memory for them,** all rows are read. A query never fails because of them. A file with more zones than it could reasonably have loses them as well.
- **Nothing is opened twice.** Dictionaries, and pieces of a column that go beyond a part, belong to all threads. Of each column, the last four are kept, also if nobody uses them at the moment. Without that, sparse values and runs were decoded again for every part, and `sum(AdvEngineID)` took twice as long.
- **If a filter keeps more than a 20th of the rows,** the format says that reading all of them is as fast. Together with a faster check of codes, that took 15% off TPC-H Q1, where nearly all rows pass.
- **Conditions can be about columns that aren't in the file,** such as `filename`. These have numbers after all others, so a format has to look whether it knows a column.
- **Tests:** what's known about any rows of all test files is compared with their values. Queries run with pieces of 960 rows, which is neither a multiple of a batch nor of a zone. And a test plays the engine, and looks at which rows come and what stays in memory.

## What step 5 showed

**Built so far:** kernels for OnPair and FSST, and for finding each text among those that were decoded. The code is in `text_columns.rs` and `kernels/texts.rs`. All other encodings of texts that writers use have a fast way as well: plain ones, views, dictionaries, runs, and a few values that take the place of others. The numbers are in the [notes](../research/20261230-vortex.md#texts).

- **Whatever has few different texts becomes codes with entries,** also runs and sparse columns. So the engine calculates a function such as `LIKE` only once for each of them.
- **Lengths, starts and codes are columns of numbers,** and use the kernels that were there already.
- **Only some rows** are the same as all of them, with more ranges of codes. Blocks of 1,024 codes without any wanted row aren't unpacked.
- **Entries have to own what they refer to,** because they're needed for longer than the bytes of a part. At first, a constant text belonged to a column that was gone. No test noticed what would happen if uncompressed texts stayed in the bytes of the part: the next part got the same buffer, with the same bytes at the same address. So one test looks at every address now, and another one overwrites the buffers of each part that's done. That one needed a file made by hand, because the official writer compresses such texts.
- **Codes aren't compared one by one:** a kernel for OnPair only looks at as many bits as its dictionary has entries for, so any code is fine.
- **A thousand random texts** with random encodings are compared with the simple decoder. Mistakes on purpose, such as leaving out the copies, are all noticed.

**Then, only decoding what a query needs.** The [numbers](../research/20261230-vortex.md#fewer-texts) are in the notes.

- **Comparing with a text,** such as `URL = 'x'` or `IN (...)`: compressed texts say how long they are, so only those with the right length are decoded and compared. If none matches, a dictionary or a batch of rows is left out. That also works for keys from a join.
- **The engine never sees other values because of that.** An empty text in place of one that can't match would be even less work. But then a cast of it could fail, in a query that works as it's written. So only whole batches are left out.
- **Entries stay compressed until somebody needs them.** At first, all 40 dictionaries of `URL` were ruled out, and then decoded anyway. Its pieces only have about 7,000 rows, so nearly every fourth batch lies across two of them, and such a batch was always passed on. Now it's left out as well if none of its pieces can match.
- **Few rows of a shared dictionary** get their entries one by one. After as many rows as a sixteenth of the entries, all of them are decoded. So a query that needs all of them loses little by starting with single ones.
- **Memory** for all entries counts from the start, also as long as they're compressed. So a query can't run out of it later, only because more rows were needed than expected.
- **The tests needed two more files:** one made by hand, with several pieces in a batch, and `many_texts`, whose dictionary is large enough. Without these, two mistakes on purpose weren't noticed.

**Patterns without texts.** How it works and the numbers are in the [notes](../research/20261230-vortex.md#patterns).

- **The engine asks the format which rows match,** with `ReadBatch::matching`. The answer is exact and only for the rows that were asked for, and can be another one for each batch. If there's none, the engine reads the texts and compares them, as for all other formats.
- **Only `LIKE '%x%'` so far.** Patterns with several parts, `ILIKE` and `_` go the usual way.
- **Looking for a pattern is only worth it for enough rows.** For few, the texts are decoded. For a dictionary, that's added up over all threads, so that its entries are searched once it pays off.
- **It showed two things in the engine that other formats have as well:**
  - **The first batch of each part opens the pages,** and that time counted for whichever filter came first. Once `LIKE` was cheap, it went first for 11% of all batches, although another filter was far better. Now that batch isn't measured.
  - **If a filter and the result need the same text,** it was read in whole batches, also if another filter had left out most rows already. Then the whole dictionary was decoded after all. Now only the rows that are left are read, unless something reads the same column again later. With Vortex files, that took another 30% off ClickBench's Q22 and Q23. With Parquet, both take as long as before.
- **Tests:** a format in place of Parquet that answers always, never, for every second batch, or only for some rows, with random queries. Texts and tokens of only two letters, where a token fits in several ways. And queries with `NOT LIKE`, `OR` and `CASE` over the latest row of each key.
- **Whole pages in Parquet** aren't searched that way, because it would save too little, see the [notes](../research/20261230-vortex.md#whole-pages).

**What's next:** joins and groups that look up each entry of a dictionary once, for numbers as well. Then patterns with several parts, and FSST.

## Choices

They're in the [choices to review](choices-to-review.md#reading-vortex-files), under "Reading Vortex files".
