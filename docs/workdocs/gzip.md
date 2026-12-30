# Faster gzip

A part of step 13 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-30.

**Goal:** gzip takes less than half of the CPU time that it takes now, and a single large file is decompressed by all threads. Today, that's 70% of the CPU time of a query over CSV with gzip, and a file with 773 MB takes 0.9 s, whatever the rest of the machine does. Parquet files with gzip get faster as well.

## What others do

On one core of our Graviton5, with 40 pieces of `lineitem.csv` of 386 KB each, without checksums:

| | MB/s | How |
|---|---|---|
| [libdeflate](https://github.com/ebiggers/libdeflate) 1.25 | 1,200 | Looks up the next code while the last one is still being written. Up to 3 single literals before it reads more bits |
| Ours today | 870 | Similar, in plain Rust |
| [ISA-L](https://github.com/intel/isa-l) 2.31.1, with ARM's kernel | 510 | Up to 3 literals from a single lookup |

**ISA-L's idea doesn't help with our files,** because they hardly have literals. In CSV, JSON and even in the texts of book reviews, 92 to 97% of all bytes come from copies of 8 to 22 bytes, and two thirds of these come right after another copy. What takes time is that nobody can predict what comes next: a literal, or a copy, and how long it is. Each wrong guess costs about 13 cycles.

**With several threads,** [rapidgzip](https://arxiv.org/abs/2308.08955) is the best. Each thread searches for the start of a block in its part of the file, which takes 43 MB/s, and starts there. Bytes from before are unknown, so it writes 16 bits for each byte: either the byte, or where it is in the 32 KB before. Later, these are replaced. A single thread only makes 170 MB/s like that, half as much as others, but 128 of them make 5.6 GB/s.

## What we do differently

**1. Codes and copies are separate steps.** The first one only decodes, and never touches the output. Each of its steps makes 8 bytes: up to three literals, and then maybe a copy.

```
bits      ...  →  one lookup for literals and the length, one for the distance  →  "ab", then 12 bytes from 340 before
```

The second one goes through these and copies.

- **The first step has no branch.** It always looks up a distance, also if there's no copy, and then leaves it out. So there's nothing to predict.
- **Then most of the time is waiting for lookups.** A core can do several other things meanwhile, so it decodes five places of the file at once, one step of each in turns. zstd and our kernels for it do the same, but its format was made for that.
- **Decoding never needs to know what comes before.** That's what makes several threads simple: only the second step needs the last 32 KB.

**2. The places are in the middle of a block, and nobody has to search for them.** Codes fall into step on their own: whoever starts at any bit decodes nonsense first, but sooner or later gets to a place where a code really starts, and from there on everything is right. So each part goes on until it's at a place that the next one also got to:

```
block   ├───────── a ─────────┼───────── b ─────────┼───────── c ─────────┤
        ├──┴─┴───┴─┴──┴─┴─┴───┴──┴─┴─┤
                              ├─┴──┴─┴─┴───┴─┴──┴───┴─┴─┴─┤
                                     ↑ from here on, both are the same
```

- **That takes 5 to 7 steps in most cases,** and about 50 at most, for CSV, JSON and texts. For base64, it's 29 and 153.
- **It can't be wrong.** At the same place in the same block, both would do the same from there on.
- **It works for everything:** small files, pages, and a single huge block. And there's only one table that has to stay in the L1 cache.
- The first design searched for the start of other blocks, as for several threads. That was a third slower for large files, and no help for small ones, which only have one to three blocks.

**A part can overtake the ones after it,** and then it's the first at the end of the input. All of them decode the same number of tokens, but these can have between 3 and 48 bits. Usually, a fast part falls into step with the next one and gets as slow. But a prepared file can prevent that: there are patterns of 48 bits that are one token from their start on, and 8 from nearly everywhere else, forever. So before each call of the kernel, every part has to have enough input for all tokens. The first version only looked at the last part, and read behind the input. Now the tests have such a file, and memory that can't be accessed around all buffers.

GPUs decode JPEG images [like that](https://arxiv.org/abs/2111.09219). We haven't found anybody who does it for gzip, or within a single thread.

**3. Several threads start at blocks that they search for,** because the codes of a block have to be known. If a place only looks like a start, that's noticed: whoever decodes the part before it has to end exactly there. Otherwise, it's decoded again.

**4. Nobody writes 16 bits for unknown bytes.** The first step doesn't need them, and before the second one, a thread waits for the 32 KB before its piece. For that not to take long, each piece finds out right after decoding where its own last 32 KB come from: it goes back through its tokens, and only 7% of them have anything to do with it. Then the next thread can go on without waiting until all of it is copied.

## Measurements

On one core, in MB per second of output. Ours have the checksum in it, libdeflate's don't:

| | libdeflate | Ours before | Ours now |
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
| CSV, only with literals (`Z_HUFFMAN_ONLY`) | 503 | 441 | 469 |
| CSV with the fixed codes (`Z_FIXED`) | 1,331 | 942 | 1,229 |
| Copies from 1 to 7 bytes before | 1,474 | 1,048 | 2,334 |
| Zeros | 29,700 | 16,900 | 13,000 |
| Random bytes, not compressed | 37,100 | 33,300 | 9,750 |
| Blocks with 100 tokens | 374 | 241 | 308 |
| Blocks with a single line | 1,146 | 50 | 549 |

For zeros and random bytes, the difference is only the checksum, which takes 25 GB/s. With it, the ones before would have made about 10,000 and 14,000.

- **A step takes 5.8 cycles,** and stands for 7.8 bytes in CSV. One lookup for the symbol, one for the distance, and everything around them are 25 instructions.
- **The next symbol is looked up before more bits are loaded.** What's left of the ones before is always enough, unless a code isn't in the first table. That's 8% faster.
- **4 and 5 places are equally fast here,** and 6 are slower. It's 5, because the M4 can do more at the same time.
- **Tables** have 2,048 entries, or 4,096 if there are many literals. Small blocks get smaller ones.
- **Codes for the end of a block can be short.** In base64 it only has 7 bits, so a part that isn't in step yet often finds one by accident. It goes on after that, and only stops there if it turns out to be real. That alone made base64 40% faster.

## Steps

1. **One thread:** kernels for decoding and copying, and the decoder around them, also for pages of Parquet files. Done.
2. **Several threads for a large file.** Each piece of a file is the blocks that start in it, like the frames of zstd today. A thread decodes its piece, waits until it's known what comes before, and then goes through its lines. Files with several members, such as from `bgzip` or `pigz`, are the easy case, because nothing before a member matters.
3. **Broken files, and false starts:** the random tests that change bytes, for all of it. Files with stored blocks that have another gzip file in them have places that look exactly like the start of a block, so there's a test with these. Every checksum is checked, also if several threads have made parts of it.
4. **Measure:** CPU time and clock time, for CSV and JSON, small files and one of 1 GB, and pages in Parquet files. Then files that aren't like ours, because none of them may get slower than today: mostly literals (random digits, base64), one repeated byte, copies from 1 to 7 bytes before, stored blocks, tiny blocks, and a single huge block without any start to find.
