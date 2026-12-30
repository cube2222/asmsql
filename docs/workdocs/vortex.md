# Reading Vortex files

The second extension, for step 14 of the [action plan](../current_status.md). It needs [the interface](extensions.md), so nothing can be built before that. What's in these files, what we measured, and where all numbers come from, is in the [notes](../research/20261230-vortex.md).

**Goal:** `FROM 'orders.vortex'` works like a Parquet file, also with many files, folders and S3. It's faster than the library that everybody else uses, and a broken file never makes us use memory that isn't ours.

## What the measurements say

1. **Vortex files are 24 to 34% smaller** than Parquet with Snappy, but not smaller than with zstd. DuckDB and DataFusion answer most queries 1.5 to 8 times as fast from them. In 10 of our 23 test queries, they're even faster than we are over normal Parquet files. Over version 2 of Parquet, with deltas instead of plain numbers, it's 5, and all of them are about texts.
2. **There are hundreds of chains of encodings, but few parts.** Most numbers are packed, and then go through one to three simple steps.
3. **A single loop for a chain is 1.6 to 2.9 times as fast as the library's decoder** for numbers, and saves more if the values aren't stored at all: a price takes 0.14 ns, and 0.10 if only the sum is needed. TPC-H Q6 took 2.7 ms on one core in our test, and 21 in DuckDB and DataFusion.
4. **Texts take as long as in the library** if all of them are decoded. So we have to decode fewer. The library runs `LIKE '%x%'` on the compressed codes. We have to do that as well, and in our test it was 1.1 to 3.6 times as fast as DataFusion. For everything else, such as two parts or `upper(x)`, the others decode all texts, and are slower than we are over Parquet.
5. **A reader can start at any 1,024 rows.** In Parquet, a page has to be decompressed from its start.

## Where we go further than others

- **One kernel for a whole chain,** together with what the query does with it: a sum, a comparison, or a lookup. The library has such loops for two steps, and goes through memory for all others.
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

- **The key of a kernel** is the size and number of bits, the steps, and the result. Numbers such as the reference are arguments. So all pieces and files share the kernels.
- **Whatever isn't a known chain runs step by step,** with a kernel or simple function for each step, over 2,048 rows. So every combination works from the first day, and only common ones have a loop of their own.
- **Patches come after it,** in a small loop. If there are many, they're moved in with a bitmap, as nulls are today.
- **Small arrays** are decoded by plain Rust: zones, dictionaries of a few values, and offsets within dictionaries. It's also what the tests compare kernels with.
- **Batches fit:** 2,048 rows are two blocks, and pieces from the official writer start at multiples of 8,192. If another writer doesn't do that, a batch is put together from two pieces.

**In which order values are written doesn't matter for speed,** so we always write rows in order. For several columns in one loop, eight steps of 128 rows cover a block with all sizes.

### Texts

- **OnPair and FSST** decode into a buffer for each batch, and then become our 16 bytes with the packed lengths. One check for 1,024 codes makes sure that there's room.
- **Only some rows** can be decoded on their own, because the offsets say where each one starts.
- **Shared dictionaries** are passed on as such, and only decoded when something needs the texts.
- **`=`, `<>`, `IN`, `LIKE 'x%'` and `LIKE '%x%'` run on the codes** of OnPair. Everything else, and FSST at first, decodes the batch and uses our normal functions.

### Conditions

In this order, and each one only for the rows that are left:

1. **The file:** its bounds.
2. **Zones:** bounds for each 8,192 rows.
3. **Pieces:** if a constant is outside of what the bits can hold, the answer is the same for all rows without patches. For `constant` and `sequence`, it's one calculation.
4. **Dictionaries and runs:** once for each value. With up to 64 entries, looking up the codes takes 0.07 ns for each row.
5. **Packed numbers:** `=`, `<` and ranges become a bitmap, in 0.04 to 0.34 ns for each row.
6. **Everything else** gets the values.

**Up to 5% of the rows,** the other columns read single values, and otherwise whole batches. That's measured while the query runs, as for Parquet.

**Shared with Parquet:** ranges of rows from bounds, results for each entry of a dictionary, moving values for nulls, sharing work between threads, and picking rows. These should move out of `parquet/` in step 3 of the [interface](extensions.md#steps).

### Types

| Vortex | Ours |
|---|---|
| Integers with and without a sign, `f32`, `f64`, `bool`, `utf8` | The same |
| `f16` | `FLOAT` |
| `binary` | Text, as in Parquet |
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
| Structure | Places outside of the file, the wrong number of children, trees that are endless or use the same node many times | Once: every place, 64 levels, and at most as many nodes as the footer has bytes |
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
5. **Texts:** OnPair and FSST, then patterns on codes.
6. **Lists, structs, maps, and zstd.**
7. **Measuring:** ClickBench, TPC-H and TPC-DS as Vortex files against DuckDB and DataFusion, on 32 cores, the M4 and S3.

After step 1, everything works, but slowly. **The goal for step 7:** faster than both others in every query that reads much, and never slower than ours over Parquet with the same data, also with version 2.

## Choices

What Kuba may want to look at. Nothing of it is built yet, so changing them costs nothing now.

1. **Our own reader without the official library.** I'd do that, because our kernels need the encoded values, and because nobody can check 221 crates for broken files. The price: whenever an edition is frozen, somebody has to add what's new.
2. **Only frozen editions.** I'd refuse everything else, also `preview`, because an encoding could still change under the same name, and then we'd return wrong results without noticing. The error says so.
3. **Statistics are trusted as in Parquet.** So `min`, `max` and `count` can come from the footer, and a file with wrong ones gives wrong results. I'd do the same with sums of whole numbers, which Parquet doesn't have. Sums of floats are left out, because ours would differ in the last digits.
4. **Compact files come second.** I'd do zstd in step 6, and `pco` only if somebody has such files. It's a format of its own, and a lot of work.
5. **`binary` is text,** also if it's labelled as bytes. In Parquet, we do that because files often don't say that it's text. Vortex files do, so this is only about being the same everywhere, and because we have no type for bytes.
6. **No writing at first.** Later, `COPY TO 'x.vortex'` could be worth it, because the files are smaller and faster to read than Parquet. Then we'd also decide how they look.
