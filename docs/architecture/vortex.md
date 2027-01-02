# Vortex files

How `FROM 'orders.vortex'` is read. What's in these files, and all measurements, are in the [notes](../research/20261230-vortex.md).

**It's a reader of our own,** because our kernels need the encoded values. And the official library would bring 221 more crates, which nobody can check for broken files. When new encodings are frozen, somebody has to add them.

**It's an extension:** `crates/vortex` only uses the crates `extension` and `kernels`, and `crates/cli/src/main.rs` is the only place that names it. Finding files, skipping pieces, fetching bytes, casts and `filename` come from the [engine](reading-files.md#what-formats-do-and-what-the-engine-does).

## The main idea

- **Nothing is unpacked before a batch needs it.** A file has no blocks that have to be decompressed first, as Parquet's pages do. Numbers are packed in blocks of 1,024, so any of them can be read alone.
- **Texts stay compressed for as long as possible.** Each one says how long it is, and where its codes are. So most questions about them can be answered without decoding all.
- **Everything is a few simple steps.** Writers nest their encodings, such as "packed, plus a reference, then looked up in a dictionary". A tree like that becomes one or two kernels.

## From a file to a batch

```
file     the last 256 KB: the schema, and for each column a layout that says which segments have its rows
table    pieces of 65,536 rows. Zones of 8,192 rows say how small and large the values are
part     the rows of a piece that can match, and the bytes of all segments that they overlap
batch    2,048 rows. A column is only read once something asks for it
```

1. **Opening** (`file.rs`, `layout.rs`, `statistics.rs`). The facts of the footer can answer `min`, `max` and `count(*)`.
2. **Zones** are only read for columns with a condition, and for those that decide which rows are the best ones, in `prepare`. Then the engine leaves out pieces, and the format zones within them (`conditions.rs`). If they can't be read, or if there's no memory, all rows come.
3. **Parts** (`format.rs`) are made one after the other, because a small file can say that it has billions of rows. All columns have segments of other sizes, so several parts can need the same one.
4. **Opening a piece of a column** (`layout.rs`): the tree of a segment (`array.rs`) becomes a `Column` of numbers (`numbers.rs`), a `TextColumn` (`text_columns.rs`), or a `ListColumn` with one of these for its values (`list_columns.rs`). That's where dictionaries, ends of runs and tokens are decoded, once. Floats that are stored as whole numbers (`alp`) are scaled there as well, if these have a dictionary or runs. Lengths, starts and codes of texts are `Column`s again.
5. **Leaving out batches** (`scan.rs`): none of the entries of a dictionary can match, or no text has the right length. A batch can have rows of several pieces, and then that has to be true for all of them.
6. **Reading** (`batch.rs`): a kernel writes the values of a batch. Then come the few that are stored apart, the patches, and a bit for each row that isn't null.

**What the engine can ask for instead of values:**

| | |
|---|---|
| Only some rows | Up to a 20th of them are unpacked one by one. For more, reading all is as fast |
| Texts with a dictionary, runs, or few different values | Codes with entries, so a function only runs once for each entry. For a few rows, only their entries are decoded |
| Which texts match `LIKE '%x%'` | A search in the codes, see [the notes](../research/20261230-vortex.md#patterns) (`patterns.rs`) |
| Only the numbers of lists with floats, also of those with a fixed length, for distances between vectors | They're unpacked one after the other, and no list is made of them |
| Only how many values each list has, or the first or last ones | For the count, no value is read at all |
| A number for each entry, in joins and groups by code | The number takes the place of the value, once for each run |

## What threads share

**Dictionaries, and pieces that go beyond a part, belong to all threads** (`SharedPieces` in `scan.rs`). The first thread that needs one opens it, and the others wait or do something else. The last four of each column are kept, also if nobody uses them at the moment.

- **They own everything that they refer to,** because the bytes of a part go away with it.
- **Entries of texts** are decoded when somebody needs them, and searched for a pattern once. Their memory counts from the start.
- **The engine gets addresses of entries.** So a part keeps its dictionaries until it has called `end_dictionaries`.
- **Each thread has its own buffers** (`Spaces`), which are used again for the next part.

## What's compiled at runtime

All kernels are in `src/kernels/`. They don't depend on the values of a file, so all pieces, files and queries share them: references, dictionaries and tokens are arguments.

| Kernels for | One for each |
|---|---|
| A chain of steps over packed or plain numbers (`generate.rs`) | Size and number of bits, steps, and size of the result. `Chain::split` says when it's two |
| Runs, and moments in three parts | Size of the result |
| OnPair: decoding, and searching | Number of bits of a code |
| FSST, and finding each text after decoding | One for all |
| Lists of numbers, the same kernel as for Parquet | Type of the values, and whether they can be null |

**Everything else goes through a simple decoder** in plain Rust (`array.rs`). Tests compare all kernels with it.

## Files that nobody trusts

[The rule](../clarifications.md#parquet) is the same as for Parquet: a bad file can be an error or return something wrong, but never makes us use memory that isn't ours.

- **Unsafe code is only in `kernels/run.rs`,** and in the one call in `format.rs` that passes a batch on. Each kernel has a safe function around it, which checks sizes.
- **Checked once, when a piece is opened:** the structure, sizes of buffers, all tokens, and that ends and places are in order. A tree can have at most 64 levels, and about as many nodes as there are bytes for them. Writers use the same node many times, so a few hundred bytes could describe billions of them otherwise.
- **Checked for each batch:** codes, if the bits allow more than there are entries, lengths against what was decoded, and values if their type allows less than its bits, such as a time of day.
- **Overflows are errors** in this crate, also in release mode. That's set in `Cargo.toml`.
- **Nothing in a file is ever run,** also if later ones bring decoders along.

**How that's tested** (`tests/broken/`): every number that says something about a file is changed to up to 19 others, and files get random changes. Each one is read twice in another process, with memory around all larger buffers that can't be accessed, and with different bytes in new memory. Usually, that's one in 23 of these files. After larger changes, all of them should run, with `BROKEN_ALL=1`.

## What can't be read

Only a query that needs such a column fails, with an error that says what's in it and what helps.

- **Encodings that aren't frozen,** because they could still change under the same name.
- **`pco` and `zstd`,** which only files have that are made to be compact, `variant`, tensors, geographic types and unions.
- **Without a fast way,** so through the simple decoder: structs with nulls, `f16`, UUIDs, decimals that are stored with 128 bits, `FLOAT`s whose numbers are a sequence, and lists of any of these. That's far slower: before lists had a fast way, a query over them took about 75 times as long as over Parquet.
