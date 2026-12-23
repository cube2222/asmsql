# Snappy experiments

Results of the [planned experiments](../current_status.md#plan-snappy-experiments) for making Snappy decompression faster in the engine. The first version of our decompressor, and how it compares with other libraries, is in the [prototype's results](20261223-prototype-results.md#snappy). Everything here was measured on 2026-12-23 on Kuba's MacBook Air (M4, 10 cores).

## 1. A faster loop

**It worked.** A single page now takes about 4 to 5 clock cycles per element for most columns, against 9 for Google's C++ version, and 5 to 7 for our earlier version with three pages at once. Whole queries got 15% faster on average, and none got slower. It's in the engine.

### Why Snappy is slow

Snappy data is a list of elements, and each is either a few bytes to output or a copy of earlier output. Every element starts with a tag that says how long it is, so the next one can only be found after reading this one. We measured the parts separately, in cycles per element on one performance core:

| | Cycles |
|---|---|
| Google's C++, everything | 8.5-10 |
| Only the copying, from a prepared list | 2-4.5, but 7.5 for sorted columns |
| Only going from tag to tag, as in our earlier version | 9 |
| Only going from tag to tag, as in Google's | 7 |

So the time isn't spent moving bytes, but waiting for the next tag. Google's loop has a shorter wait than ours had, because it finds the next tag with one load instead of two. ([snappy.cc](https://github.com/google/snappy/blob/main/snappy.cc), `DecompressBranchless` and `AdvanceToNextTagARMOptimized`)

### How the new version works

1. **Look at 2 KB of input at a time.** For every byte, SIMD works out how large an element would be *if* one started there. Most bytes aren't tags, so most of this is wasted, but it only takes about 0.65 cycles per element.
2. **Add the size of the element after that,** which is a table lookup. Now every position knows how far away the element after the next one is.
3. **Jump two elements at a time.** One load from that table is enough, so the wait is shared by two elements.

This is what the [FNV project](20261223-fast-fnv-lessons.md) did as well: change the calculation so that most of the work doesn't wait for the previous result.

There are four variants, because no single one was best for everything. The runtime picks one for each page, after looking at about 130 elements in its middle. For all columns we tried, its choice was within 6% of the best one.

| Variant | Copies at once | Made for |
|---|---|---|
| Short | 16 bytes | Most integers |
| Medium | 32 bytes | Short strings |
| Long | 64 bytes | URLs and other long strings |
| Near | 16 bytes | Sorted columns |

**The one for sorted columns keeps the last 16 bytes of output in a register.** Such columns mostly repeat bytes from the previous value. Loading those from memory has to wait until they've been stored, and this way they don't have to be loaded.

All of it is generated with our own backend. Source: `crates/compiler/src/snappy.rs`

### Results on one core

Cycles per element, on pages from real and synthetic files. Fewer is better:

| Column | Bytes per element | C++, 1 page | Earlier version, 3 pages | New, 1 page |
|---|---|---|---|---|
| Random 8-byte integers | 4 | 9.1 | 5.6 | 4.3 |
| Sorted 8-byte integers | 4 | 9.1 | 5.7 | 4.9 |
| `l_partkey`, TPC-H from DuckDB | 4 | 9.1 | 5.5 | 4.2 |
| `l_orderkey`, TPC-H from DuckDB | 12 | 11.1 | 6.4 | 8.9 |
| `l_orderkey`, TPC-H from PyArrow | 8 | 10.0 | 6.9 | 6.8 |
| `l_comment`, TPC-H from DuckDB | 6 | 9.1 | 6.8 | 4.4 |
| `URL`, ClickBench `hits_0` | 17 | 10.1 | 6.0 | 6.2 |
| `URL`, ClickBench `hits_50` | 12 | 9.5 | 6.4 | 5.6 |
| `SearchPhrase`, ClickBench `hits_50` | 6 | 9.4 | 6.8 | 5.1 |
| `UserID`, ClickBench `hits_0` | 23 | 10.4 | 11.9 | 7.0 |

Over all 35 columns, it takes about a third less time than C++, including those that don't compress at all, where nobody can be faster than a copy.

**`l_orderkey` from DuckDB is the exception,** where three pages at once were faster. A third of its elements are copies from very close by, and many of those are longer than 16 bytes. So neither trick works well. Whole queries that read it still got faster, as the `lineitem` rows below show.

### Results in whole queries

All cores, best (median) of 42 runs in ms, taking turns with the engine from before both changes in this note:

| Query | Before | After |
|---|---|---|
| Integers, plain, 2 aggregates | 13.0 (13.4) | 10.2 (11.2) |
| Integers, plain, 5 aggregates | 17.9 (18.4) | 14.7 (15.0) |
| Integers, delta-packed, 2 aggregates | 4.9 (5.1) | 4.4 (4.6) |
| Sorted integers, plain | 13.3 (14.1) | 11.6 (12.3) |
| Random integers from PyArrow | 16.7 (18.6) | 13.4 (15.1) |
| TPC-H `lineitem` from DuckDB | 7.2 (7.5) | 5.3 (5.7) |
| TPC-H `lineitem` from PyArrow | 11.4 (12.3) | 9.1 (10.3) |
| TPC-H `orders` from DuckDB | 3.3 (3.3) | 1.7 (1.7) |
| ClickBench, three sums | 11.4 (12.4) | 7.6 (8.2) |

Of the 27 queries in this comparison, the smallest gain was 0-2%, for data that hardly compresses or was already fast. Against the better of DuckDB and DataFusion, the engine is now 1.7 to 3.0x faster on 30 of 33 benchmark queries. It was 1.5 to 2.7x before.

**The kernels take 70-100 µs each to generate,** and up to 200 µs for the first one in a new process. That makes the first query of a new process about 0.05 ms slower if it's very short, and other queries gain more than they lose.

### What didn't help

- **Several pages at once.** With the new method, two pages are only slightly faster than one for some columns, and three are slower. So this is gone, and a morsel is a single row group again.
- **Reordering instructions.** A tuner tried thousands of random orders and found 3%, unlike in the FNV project, where it was up to 15%. We didn't keep it.
- **Copying long literals ourselves.** The system's `memcpy` was 5-8% faster in whole queries on data that doesn't compress, so literals of more than 1 KB are left to it.

**What limits it now** is still the jump from tag to tag. Making that 4 cycles longer costs exactly 4 cycles per jump, while leaving out all copies and checks only saves 7%. But two pages at once hardly help, so the CPU is almost fully busy as well.

The scripts for these measurements weren't kept, apart from the [benchmark](../crates/cli/benches/engines.rs) against the other engines.

### Open questions

- Could columns like `l_orderkey` get a variant of their own?
- How fast are the kernels on efficiency cores at full speed? We only measured them at about 1.1 GHz, where they beat C++ by less, and lose with 64-byte copies.
- Does the same method work for zstd or LZ4?

## How many row groups to take at once

**No longer relevant,** as the new loop above only needs one page. This is why the engine took three row groups at a time for a short while.

Our earlier decompressor was fastest with three pages of the same column at a time, so a worker took three row groups at once. The last 20 were handled one by one instead, to let all threads finish together. We wanted to know what that costs.

Whole queries with a filter and one to three sums, best (median) of 50 runs in ms. All versions took turns in one process:

| Data | Three, then 20 single ones | Always three | Always one |
|---|---|---|---|
| Integers, plain, 163 row groups | 12.8 (13.2) | 12.0 (12.6) | 18.4 (19.0) |
| Same, delta-packed | 4.9 (5.1) | 5.0 (5.1) | 4.4 (4.6) |
| Very wide integers, plain | 8.0 (8.3) | 8.1 (8.3) | 7.2 (7.5) |
| TPC-H `lineitem` from DuckDB, 49 row groups | 7.1 (7.4) | 5.9 (6.1) | 8.6 (8.7) |
| TPC-H `lineitem` from PyArrow, 6 large row groups | 11.3 (11.4) | 25.6 (26.2) | 11.2 (11.4) |
| Random integers from PyArrow, 20 large row groups | 16.6 (16.9) | 30.1 (30.3) | 16.5 (16.9) |

- **Small row groups that compress well** should always go three at a time, even at the end. This also held for small tables: with only 10 row groups, three at a time took 1.33 ms, and one at a time 1.48 ms.
- **Data that doesn't compress** should go one at a time, because decompressing it only copies bytes. Interleaving then gains nothing. Our explanation for why three are slower, which we haven't verified, is that they need three times as much memory for decompressed pages, so less of it stays in cache.
- **Large row groups** should go one at a time as well. They have several pages per column already, and there are too few of them to share between threads otherwise.

**The best rule was to decide from the file's footer:** take up to three row groups with at most 400,000 rows together, if at least one of the columns got at least 10% smaller by compression, and otherwise one. In every case, it was the best or within 2% of it. Compared with before, queries on plain integers got about 6% faster, on `lineitem` from DuckDB 15%, and on delta-packed integers 8%.

We also tried rules that depend on the number of threads, and take fewer row groups when few are left. They were slower or equal nearly everywhere.

The script for this wasn't kept.
