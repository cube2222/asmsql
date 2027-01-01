# Several threads for one frame of zstd

For step 13 of the [action plan](../current_status.md). Designed on 2027-01-01. [Step 1](#step-1-built) is built, but no query uses it yet.

**Goal:** a large `.csv.zst` or `.json.zst` at least twice as fast. `zstd` writes a single frame unless it's asked for something else, so nearly all such files have only one. A single thread decompresses it today, and all others wait for that.

**In short:**

- **Nobody else does this well.** `zstd`, `pzstd`, DuckDB and ClickHouse take one thread for a frame. A library for Go has a thread for each step, and says that this keeps two to three cores busy.
- **Half of the work can be done for each block on its own:** reading tables, literals and sequences. Only copying has to go in order, and that's 45% of the time today.
- **Copying itself can't be split.** 99% of all copies in a piece of 512 KB need something from before it, mostly through other copies.
- **But it can be made twice as fast,** if the other threads also prepare it. One thread copies 2.7 GB per second today, and 5.5 to 6.5 in the experiment.
- **So 690 ms could become about 200** for a CSV file with 773 MB, on 8 cores, with about the same CPU time.

## What others do

| | One frame |
|---|---|
| `zstd -d`, `zstd -T0` | One thread. `-T` is only about compressing |
| [`pzstd`](https://github.com/facebook/zstd/blob/dev/contrib/pzstd/README.md) | Writes many frames, and only decompresses its own files with several threads. For others, it reads in one thread and decompresses in another |
| [rapidgzip](https://github.com/mxmlnkn/rapidgzip) | Only gzip and bzip2. Its notes say that files from the normal `zstd` tool can't be decompressed in parallel |
| DuckDB 2.0.1 | One thread. In [our measurements](../research/20261228-reading-files.md#compressed-csv-and-json), many frames didn't help it either |
| [ClickHouse](https://raw.githubusercontent.com/ClickHouse/ClickHouse/master/src/IO/ZstdInflatingReadBuffer.cpp) | One thread, which calls `ZSTD_decompressStream` in a loop |
| [zstd for Go](https://pkg.go.dev/github.com/klauspost/compress/zstd) | Four steps, each in a thread: blocks, literals, sequences, output. "Concurrency is often limited to utilizing about 3 cores effectively" |
| [Gompresso](https://arxiv.org/abs/1606.00519) | For GPUs. Copies that wait for others run in several rounds, or the writer avoids them, for files that are up to 10% larger |

**Where we'd go further:** several threads decode blocks at the same time, and not one for each step. And they turn what they find into something that's faster to copy.

## Where the time goes

`lineitem` as CSV and book reviews as JSON, one thread, on a Graviton5 that others used as well. The best of three:

| | Level 1 | Level 3, the default | Level 9 | Level 19 | Reviews, level 3 |
|---|---|---|---|---|---|
| GB per second of output | 1.68 | 1.21 | 1.22 | 1.06 | 1.27 |
| Tables | 6% | 6% | 5% | 5% | 7% |
| Literals | 13% | 3% | 3% | 2% | 4% |
| Sequences | 35% | 32% | 24% | 17% | 32% |
| **Copying** | **30%** | **45%** | **56%** | **64%** | **44%** |
| The checksum of the output | 9% | 9% | 6% | 5% | 6% |
| Passing it on, and the rest | 6% | 6% | 6% | 6% | 7% |

- **If only the copying stays in one thread,** and is as fast as today, level 3 gets 2.2 times as fast, and level 19 only 1.6 times.
- **Most copies are short:** 9 to 16 bytes, together with the literals before them. At level 3, a third of them come from more than 128 KB before, and at level 19 three quarters.
- **Blocks also use the codes of earlier ones:** 15 to 80% of them, and up to 52 in a row. But it's always clear which block these come from, without decoding anything.

**Copying in several threads doesn't work.** That was the most interesting question, so it was calculated from real files:

| Pieces of | 128 KB | 512 KB | 2 MB | 8 MB |
|---|---|---|---|---|
| Copies that need nothing from before their piece, level 3 | 0% | 1% | 4% | 15% |
| Level 1 | 6% | 8% | 12% | 24% |

- **Waiting until it's there** gives exactly the speed of one thread, also with 1,000 of them. The first copies of each block need the last bytes of the one before.
- **Two passes, as we do for gzip,** would work, but cost too much. There, copies reach back 32 KB, so a place in there has 16 bits. Here, they reach back 2 to 8 MB, so each byte of output would need 4 bytes that say where it's from. That's 8 to 32 MB for each thread, which doesn't fit into its cache. By our numbers, it would take at least 60% more CPU time.

## Faster copies

**Today, each copy has to decide a lot:** which of the last three distances it is, whether it's longer than 16 bytes, whether it overlaps with itself, and whether it stays within the output. A wrong guess about the length costs more than the copy itself.

**The threads that decode can decide all of that.** They turn sequences into **small copies**: up to 16 bytes of literals, and up to 16 bytes from a known distance. Longer ones become several. If one overlaps with itself, as in `aaaa...`, the first copies double it until the distance is at least 16. How much output a block has, and how far it reaches back at most, is then checked once for each block.

```
sequence     literals 3, length 40, the distance before the last one
small ones   [3, 16, distance 812] [0, 16, distance 812] [0, 8, distance 812]      8 bytes each

loop         load a small copy · copy 16 bytes of literals · copy 16 bytes of output · add up where it goes on
```

**In ns for each sequence,** in a small C program with the first 150 MB of each file:

| | Level 1 | Level 3 | Level 9 | Level 19 | Reviews |
|---|---|---|---|---|---|
| Today, in our decoder | 2.1 | 3.6 | 5.7 | 10 | 3.5 |
| Small copies | 1.3 | 1.7 | 2.5 | 5.5 | 1.7 |
| And fetching what comes 64 copies later | 1.4 | **1.7** | **2.2** | **3.9** | **1.7** |
| Making them, in the other threads | 1.8 | 1.5 | 2.0 | 2.9 | 1.6 |

- **There are 5 to 13% more of them than sequences,** and 45% more at level 19.
- **Both together take about as long as today,** or less. So several threads hardly cost anything, where gzip takes 40% more CPU time. Only level 1 takes longer, by about 1 ns for each sequence, which is 15% of its time.
- **Getting the data from other cores costs little.** With one or two threads that write it, and others that take the output away, copying ran at 6.0 to 6.9 GB per second, and at 6.6 on its own. With more of them, it was slower, but other programs ran at the same time, and these threads were waiting in loops.

<a id="step-1-built"></a>
## Step 1, as it's built

The numbers above were for copies of up to 16 bytes, and there, the threads that decode already knew all distances. The real kernels showed that two things matter more:

- **What nobody can guess is what costs the most.** If 5 to 15% of the sequences are longer than a copy, making small copies takes 2.7 to 3.1 ns for each. With up to 32 bytes, hardly any is longer, except at level 19. Copying two vectors each time takes 0.3 ns more.
- **Each sequence depends on the last three distances,** so a single thread waits for itself. That's why the sequences of a block are cut into four parts, which go on at the same time in vectors. At the start of a part, nobody knows these distances. But after three to four sequences, all of them are its own, and the few before that are done once the part before is.

**In ns for each sequence,** on one thread of a Graviton5 that others used as well, in the whole decoder:

| | Level 1 | Level 3 | Level 9 | Level 19 | Reviews |
|---|---|---|---|---|---|
| Making small copies | 1.7 | 1.7 | 1.9 | 2.4 | 1.9 |
| **Copying them** | 1.5 | **1.8** | 2.0 | 3.6 | 1.8 |
| All of decompressing, compared with today | +17% | **+3%** | -11% | -9% | +8% |
| In frames of 1 MB, like Parquet's pages | | +15% | +16% | +16% | |

- **Both bars are reached:** at most 2.2 ns for copying at level 3, and at most 10% more CPU time.
- **For Parquet, it isn't worth it.** Within 1 MB, everything is in the cache, so today's way only takes about 2 ns for each sequence, and both halves together take 3. That's also the case at levels 9 and 19.
- **With large windows, one thread gets faster as well,** because copies are fetched 64 ahead. That's 5 to 11% at levels 9 and 19.
- **How far ahead to fetch** is an argument of `small_copies` in `generate/zstd/small.rs`, and `AHEAD` is what we use. It has to be measured again on the M4.

**What's where:** `kernels/src/zstd/prepared.rs` has both halves, `generate/zstd/split.rs` the kernel that makes small copies, and `small.rs` the one that copies them. `Earlier` knows which tables the next blocks need.

## The design

```
thread 1    decode 0–3 ──────┤ decode 12–15 ────┤
thread 2        decode 4–7 ──────┤ decode 16–19 ────┤          literals and small copies, each with its own tables
thread 3            decode 8–11 ─────┤ decode 20–23 ───┤
                             ↓ in order
one thread              copy 0–3 │ copy 4–7 │ copy 8–11 │ ...      into a ring with the last 2 to 8 MB
                             ↓ also in order, but any thread
lines                        checksum · take the bytes out · lines and rows
```

1. **Who decodes what:** four blocks at once, because our kernels are fastest with that many. Whoever takes the next ones looks at the headers of their blocks under a lock, which takes well below 1 µs. That also says which earlier block has the codes that they use. Its bytes are still there, so a thread reads these tables again.
2. **The last three distances** of the block before aren't known yet. After three to four sequences, all of them are its own. So the first few stay as they are, and our kernel of today copies them. A block that never gets there, as with sorted numbers, stays like that as a whole.
3. **Copying** is always the same thread, so that the last few MB stay in its cache. What it writes stays in the ring until somebody has taken it.
4. **Lines:** whoever gets the next chunk takes it out of the ring. The checksum has to go in order, and takes 50 ms for 773 MB, so it's never what the others wait for.

**How many threads decode** follows from who waits: if it's the one that copies, one more starts, up to three. At level 3, decoding and making small copies takes three times as long as copying them. As with gzip, this is only for a file that others would have to wait for. With as many large files as threads, each keeps its own.

**A `LIMIT`** starts with a single thread, as today, and nothing is decoded ahead before the first chunk is through.

**Memory:** about 1 MB for each group of four blocks, and two groups for each thread. That counts towards the limit of the query, as the ring does.

**Files that nobody trusts:** small copies are made by us from numbers that were checked. What's left to check is whether a block has at most 128 KB of output, and whether it reaches back further than there is. Both are checked before its first copy. Errors come in the order of the file, so rows before a broken block are still there.

## Steps

1. **Done: decoding and copying apart, in `kernels`.** A group of blocks is decoded without knowing the output before it, and a kernel copies the small copies. All tests of zstd also run this way, with random frames and with broken ones. No query uses it yet.
   **The bar:** copying takes at most 2.2 ns for each sequence at level 3, and everything together at most 10% more CPU time than today.
2. **Threads for it, in `lines`** (`compressed.rs`), always three.
   **The bar: `lineitem.csv.zst` takes at most 300 ms on 8 cores instead of 590 to 690,** and CPU time grows by at most 10%. If it isn't twice as fast, all of it stays out of `main`.
3. **When it's worth it:** how many threads, `LIMIT`, several files, slow storage, little memory. The bar: no query over compressed files gets more than 5% slower, above all those with many files or frames.
4. **Measure levels 1, 9 and 19,** book reviews, and 2, 4 and 8 threads.

**What we expect** for `lineitem.csv.zst`: decoding takes 290 ms of CPU time, making small copies 125, copying them 140, the checksum and taking bytes out 65, and lines and groups 240. That's 860 ms, as today. So 4 threads could do it in 220 ms, and with 8, copying alone is the limit. Nothing ever fits together perfectly, so about 200 ms are realistic. `pzstd`'s files take 240 ms.

## Not planned

- **Parquet:** its pages are decompressed by many threads already, one page each, and [for that, small copies are slower](#step-1-built).
- **Windows of more than 128 MB,** which only `--long` makes. They stay an error, as today.
- **Two threads that copy:** not possible, as above.
- **Our own files** from `COPY ... TO 'x.csv.zst'` don't need any of this. They already have a frame for each MB, and our reader uses that.
