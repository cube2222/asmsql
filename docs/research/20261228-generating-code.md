# Generating code

What papers say about compiling queries, what we measured, and what we tried and dropped. How it all works today is in the [overview](../architecture/overview.md), and how fast it is in [Benchmarks](../benchmarks.md).

"M4" is Kuba's MacBook Air, and "Graviton5" the AWS machine, with 8 or 4 cores. Most scripts weren't kept.

## What papers say

**Generating machine code without LLVM saves compile time, and costs little speed:**

- **Umbra on x86:** its own backend compiled TPC-H's queries 108 times faster than LLVM with `-O3`, and they ran 1.2 times slower. ([Kersten et al. 2021](https://doi.org/10.1007/s00778-020-00643-4), table 3)
- **Umbra on ARM:** compiling often takes 1 to 5 ms, and 2.1 times as long on the M1's efficiency cores. ([Gruber et al. 2023](https://www.vldb.org/pvldb/vol16/p1222-gruber.pdf), section 5)
- **TPDE,** a newer framework, does everything in a single pass. On ARM, all of TPC-DS took it 0.067 s to compile, and optimizing LLVM 7.3 s. The queries ran 13% longer. ([Schwarz et al. 2025](https://arxiv.org/abs/2505.22610), section 7.2)

**A simple register allocator is enough for queries.** Keeping values in registers was Umbra's most important optimization, with 32% less execution time. A better allocator (linear scan) only gained 1% more. (Kersten et al., section 5.5) That's not true for all code: ordinary programs from TPDE took 1.8 times as long as with LLVM's `-O1`. (Schwarz et al., section 5.2.3)

**Tables with hundreds of columns need care.** Code that does something for each column gets a few variables for each of them. Ours never shared a place in the stack frame, which has 2,048, so `SUMMARIZE` failed with 40 columns of text, and `COPY` to CSV with 300. (2026-12-30) Now:

- **Variables that are never alive in the same block share a place,** as they already did with registers.
- **Numbers take 8 bytes of the frame,** and not 16 like vectors. So there's room for twice as many.
- **Pointers to more than 100 columns are loaded for each row,** instead of being kept in the frame. They were in memory either way.
- **Lists of more than 8 texts are written by a loop,** instead of code for each text.

With that, 2,000 columns work, which is the most that `UNPIVOT` allows.

**What to look out for on ARM** (Gruber et al., section 4.2):

- **A general IR hides useful instructions.** Umbra's has no multiply-add, so its ARM backend has to search for the pattern. Ours consists of ARM64 instructions.
- **Memory ordering that's too strong is expensive.** With acquire and release for all loads and stores, TPC-H's Q1 took 188 instead of 79 ms on an M1.

**Why we don't use callbacks.** In [LB2](https://doi.org/10.1145/3183713.3196893), operators call each other, and code comes out in a single pass. But that hides the loops of a pipeline in which function calls which. Ours are plain data, so they can be printed, changed, and run by a slow interpreter in tests.

## Where the time goes

**A kernel took 15 to 75 µs to generate,** and up to 300 if it was the first one in a process. Register allocation is most of it: 9 of 15 µs for a filter with two sums. Building the instructions took 2, and encoding them and getting memory the rest. (M4, 2026-12-23)

**For Parquet files, our pipelines are the small part.** For a filter with two sums over 20M rows, all threads together needed 93 ms for decompressing, 2.5 for decoding and 12 for the pipeline. With delta-packed numbers, it was 13, 16 and 4. (M4, 2026-12-23, before Snappy got faster)

<a id="which-share-unpacking-takes"></a>
### Which share unpacking takes

Values could be unpacked and used in the same loop, without writing them to memory in between. That saves at most a part of the time for unpacking. So first, we measured how much that is, in all queries of four benchmarks. Graviton5 with 8 cores, 2027-01-01, Parquet files with Snappy, next to other jobs:

| | TPC-H | ClickBench, 10 files | Join Order Benchmark | TPC-DS | TPC-H, factor 5 | TPC-DS, factor 5 |
|---|---|---|---|---|---|---|
| Queries | 22 | 43 | 113 | 99 | 22 | 99 |
| **Unpacking whole batches,** the median | 2.9% | 4.3% | 2.9% | 9.6% | 2.1% | 10.7% |
| Queries with at least 10% | 3 | 12 | 0 | 48 | 3 | 57 |
| Queries with at least 20% | 1 | 3 | 0 | 4 | 2 | 13 |

And as a share of the CPU time of all queries together:

| | TPC-H | ClickBench | Join Order Benchmark | TPC-DS | TPC-H, factor 5 | TPC-DS, factor 5 |
|---|---|---|---|---|---|---|
| Whole batches: kernels that unpack codes, and look them up | 4.0% | 1.0% | 1.3% | 2.6% | 3.3% | 2.1% |
| Whole batches: moving values to rows that aren't null | 0.0% | 0.0% | 0.4% | 2.8% | 0.0% | 3.3% |
| Whole batches: runs of codes, in Rust | 0.7% | 1.8% | 1.1% | 6.1% | 0.6% | 7.9% |
| Single rows that are left after a filter | 4.0% | 2.7% | 2.5% | 10.3% | 3.8% | 13.3% |
| Finding texts in a page | 0.6% | 6.2% | 6.7% | 0.1% | 0.5% | 0.1% |
| Decompressing | 48% | 35% | 38% | 12% | 57% | 22% |
| All other kernels, such as filters, groups and joins | 20% | 40% | 23% | 19% | 21% | 23% |
| Everything else in Rust, and the system | 22% | 13% | 27% | 47% | 14% | 29% |

- **In 214 of the 277 queries at the usual size, unpacking takes less than 10%,** and only 8 have at least 20%. Merging loops can't make the others 10% faster. So we don't try it.
- **TPC-DS is the exception,** with about half of its queries above 10%. But most of that is in Rust, and not in the kernels: its columns have short runs of equal codes and nulls in between. For kernels alone, it would be 4 queries.
- **The largest shares** are in TPC-DS Q9 and Q28 (53 and 43%), ClickBench Q3, Q4 and Q30 (43, 36 and 32%), which mostly add up one or a few columns, and TPC-H Q1 and Q12 (21 and 20%).
- **If the files weren't compressed,** 79 of the 277 would have at least 10%. That's calculated, by leaving out the time for decompressing.
- **What the numbers show instead:** going through runs (such as `Codes::read`) and picking single rows (`Codes::pick`, `find_present`) are loops in Rust, which take 14% of the CPU time of TPC-DS, and 17% with five times the data. In ClickBench Q4, `Codes::read` alone takes 25%. [Writing 8 values at once](20261228-reading-files.md) already made short runs 15% faster, and [a loop of their own](20261228-reading-files.md#runs-of-codes) has made TPC-DS 5.8% faster.

**How it was measured:** a timer interrupts the process after every 8 ms of CPU time, in whichever thread that is, and the handler writes down the address. Each kernel has a name, and all other addresses are functions of our program or a library. Each query ran for 4 s of CPU time, which gives 360 to 606 samples, so a share of 10% can be off by about 1.5 points. Two functions that take 30 and 70% of the time came out as 28 to 32 and 68 to 72%, with one thread and with eight. With a sample after each millisecond, up to 30% got lost while many threads were busy, because Linux only looks once for each millisecond. The program is in the parked commit `bf51a125`.

## The shape of loops

On the M4, on 2026-12-23, with queries written by hand before there was a compiler. (`jj file show -r 427fb42f poc/README.md`)

- **Rows per step hardly matter.** 4, 8 and 16 were within 3% with two sums. With five, 16 was 5% slower, because it ran out of registers.
- **The size of a batch hardly matters either.** Between 256 and 4,096 rows, it was about 5%. With 16,384, it was up to 9% slower than the best.
- **A simple filter is limited by memory.** It read 110 GB/s with all cores, and a single one already got 73.
- **A second loop only for the rows that pass** pays off if few do, or if much comes after the filter. With two sums, that was up to between 10 and 30% of the rows, and with five, up to between 50 and 90%. If only 1% pass, five sums took 10.6 instead of 34.7 ns per 100 rows.
- **Prefetching only helps with large hash tables.** From 16 MB on, the size of the L2 cache, a group took 3.3 instead of 4.3 ns, and with 64 MB 5.0 instead of 7.4. With 8 MB or less, it was no faster. If all cores share the cache, the limit is probably lower.

**What didn't help** (Graviton5, 2026-12-24):

- **Leaving a step early after every condition,** instead of only after the first and the last one.
- **Always using the code that leaves early.** Where 10% of the rows passed, it was 18% slower, because the CPU can't predict it. So it's only used if fewer than 1 in 64 did in the batch before.

### Wrong guesses cost more than instructions

Measured for the copies of zstd, which have 3 to 300 bytes, on one core of a Graviton5 (2027-01-01). Each one has to be turned into copies of at most one vector, or of two. The time is for each of them, in a small C program:

| | One vector at most | Two vectors at most |
|---|---|---|
| How many are longer, and need another branch | 7 to 42% | 0 to 4% |
| One after the other | 1.9 to 3.5 ns | 1.6 to 2.2 ns |
| Four independent ones at once, in vectors | 2.3 to 4.1 ns | **1.1 to 1.8 ns** |

- **Always doing twice the work was faster,** because nobody can guess which ones are long. Copying a second vector each time takes 0.3 ns, and a wrong guess several times that.
- **Four at once only pays off without such branches.** If each one is long in 7 to 15% of the cases, one of four is in 25 to 50%, and that's the worst case for guessing.
- **Each copy needs something from the one before,** so a plain loop waits for itself. Cutting the list into four parts solves that, if only the first few of each part need to know what came before.
- **Overflow checks prevent vector code.** A simple sum over a list only became vector code with `wrapping_add`, since our release builds check for overflows.

### Ways to group

From the same prototype, with 20M rows in memory and 10 threads, in ms. "Adaptive" is close to what the engine does today:

| Keys | Partition all rows | Own table first | Adaptive | One shared table |
|---|---|---|---|---|
| 1,000 groups | 16 | 4.5 | 4.7 | 110 |
| 2M groups | 22 | 47 | 29 | 38 |
| Half of the rows in one group | 38 | 34 | 34 | 802 |
| All different | 45 | 71 | 53 | 71 |

**The shared table** had its sums inside, changed with atomic instructions, so all threads fight over a common group. The [paper on shared tables](https://www.vldb.org/pvldb/vol19/p523-marcus.pdf) avoids that with "tickets", which we haven't tried.

## What overflow checks cost

- **Sums are free.** The low and high halves of the values are added up separately, so nothing can overflow on the way. That was as fast as adding them up without any check. (M4, 2026-12-23)
- **Products are not.** `sum(p * (1 - q))` took 203 ns per 1,000 rows if the statistics prove that everything fits, and 1,489 if not. SIMD has no instruction for the product of two 64-bit numbers. (One core of a Graviton5, 2026-12-24)

**Open:** JSON and CSV files have no statistics, so nearly everything needs a check. Would it help to try 32 bits first, and to fall back if that fails?

## Lessons from the FNV project

Kuba's `go-performance-experiment` is a hash function for Go, built by agents. FNV-1a goes byte by byte, and each one needs the result of the one before. The numbers are from its `log.md`, for 1 MiB on the M4, and we haven't measured them again.

| Version | GB/s |
|---|---|
| Plain Go, and also assembly written by hand | 1.1 |
| Bit-sliced, which is a new algorithm | 1.05 |
| Two stages interleaved, for two pieces of the input | 2.1 |
| Four stages, with `EOR3` and `PMULL` | 5.0 |
| Its core split into two stages | 7.3 |
| Tuned automatically | 8.2 |

- **Better instructions alone gained nothing,** because each byte still waited 4 cycles for the last one. What helped was other math, where most of the work doesn't wait.
- **Then, overlap mattered most.** The CPU can only look ahead so far, so work from several rounds was interleaved by hand.
- **Special instructions only mattered after that.** Without `PMULL`, it was 40% slower, and without `EOR3` 7%.
- **The order of instructions** changed the speed by up to 15%. A program tried 294 variants.
- **Leaving out a part to see what it costs** was often misleading. Making it artificially independent of the others gave the right answer.

**This only helps where the CPU waits for earlier results, and not for memory.** So Snappy was a good case for us, and a simple filter isn't one.

**Measured on the M4,** in cycles: 1 for simple calculations with whole numbers, 3 for `MUL`, 1 for `MADD` through the number that it adds to, 2 for most of SIMD, and 4 to 5 for a load from the L1 cache. Per cycle, it does about 7.5 simple calculations, or 3.5 to 3.7 with SIMD. The L1 cache has 128 KB on performance cores and 64 on the others, and the L2 cache 16 and 4 MB.

## Long lists of constants

`x IN (...)` used to compare each row with every number. That took more than a second for 5,000 of them, and there was a limit, because the code got too large. Now there are four ways. The choice only depends on the numbers, and on what's known about `x`: (`generate/number_set.rs`)

- **Up to about 10 numbers** are still compared one by one, with SIMD. Several in a row only take two comparisons.
- **If all of them are within 128 of each other,** there's a bit for each number, and all bits fit into one register. That pays off from the fifth number on.
- **If they're close together,** the bits are in memory, for up to 16 KB or 128 bits for each number.
- **Otherwise, they're in a hash table** where each number can only be in two places ("cuckoo hashing"). The code always compares both, so there's no branch that the CPU could get wrong, and it takes equally long if many rows match. If the numbers span less than 32 bits, it stores their distance from the smallest one.

20 million rows, 8 cores of a Graviton5, in ms (2026-12-28). "Before" compared one by one. DuckDB is 2.0.1:

| Numbers | Before | Now | DuckDB |
|---|---|---|---|
| 3 of a million | 4.3 | 4.1 | 17 |
| 30 of a million | 9.0 | 6.4 | 18 |
| 300 of a million | 65 | 6.8 | 20 |
| 5,000 of a million | 1,027 | 11.7 | 49 |
| 100,000 of a million | Error | 130 | 484 |
| 30 of 100, so a third of the rows match | 6.4 | 3.5 | 19 |
| 50 of 100 | 7.7 | 3.5 | 20 |
| 300 with 64 bits, far apart | 96 | 8.6 | 22 |
| 5,000 of these | 1,643 | 15.5 | 53 |

- **It's not a join,** although DuckDB makes one of long lists. This way, it works anywhere in an expression, rows keep their order, and there's nothing to plan.
- **Row groups without any of the numbers are skipped,** and not only those beyond the smallest and largest one.
- **`x = 1 OR x = 2 OR ...`** becomes the same list.
- **With 100,000 numbers, nearly all of the time is for reading the statement.** That could still be faster.

**A `CASE` that only picks constants by a number is a lookup,** too, such as `CASE x WHEN 1 THEN 'one' WHEN 2 THEN 'two' ... END`. (`generate/number_table.rs`) Before, the number was compared with each of them, and that happened for both halves of a text. With 6M rows of `lineitem`, in ms of CPU time on a Graviton5:

| Cases | Numbers, compared | Numbers, lookup | Texts, compared | Texts, lookup |
|---|---|---|---|---|
| 3 | 11.1 | - | 39.3 | About 34 |
| 4 | 11.9 | 11.9 | 43.6 | 34.1 |
| 7 | 13.2 | 12.1 | 52.7 | 34.9 |

- **Names of days and months** are such ones, with 7 and 12 cases. Groups by `dayname(l_shipdate)` took 17.7 ms before, and 7 in DuckDB.
- **Groups by such a name are groups by its number,** if there's a different name for each number that's possible. The names are only needed for the result. With both, it takes 3.7 ms, and 5 in DuckDB.

## Regular expressions

**What others use:**

- **DuckDB and ClickHouse use [RE2](https://github.com/google/re2).** Its automaton follows all ways to match at once. So it never takes exponential time, but can't say what a group matched. For that, RE2 has [other ways](https://github.com/google/re2/blob/main/re2/re2.cc), such as [trying one after the other](https://github.com/google/re2/blob/main/re2/bitstate.cc) with a bitmap of what has failed.
- **DataFusion uses [Rust's `regex`](https://github.com/rust-lang/regex),** which works in a similar way. PostgreSQL has its own engine, and [warns](https://www.postgresql.org/docs/current/functions-matching.html) that some patterns can take very long.

**Ours tries one way after the other,** in code that's made for the pattern. Only patterns that could take very long, such as `(a+)+$`, get a bitmap. Compared with RE2 on one core of a busy Graviton5, in ns per text (2026-12-24, `scripts/regex/compare.py`):

| Texts | Pattern | RE2 | Ours |
|---|---|---|---|
| ClickBench's `Referer`, 86 bytes | ClickBench's, replace | 585 | 15 |
| Lines of a log, 50 bytes | `[0-9]{4}-[0-9]{2}` | 49 | 3.6 |
| | `(\w+)@\w+\.com`, extract | 167 | 42 |
| Book reviews, 2 KB | `character.*plot.*ending` | 1,919 | 1,356 |
| **Where RE2 is faster** | | | |
| Book reviews, 2 KB | `^(\w+\W+)+zebra` | 3,654 | 7,893 |
| | `[a-q][^u-z]{13}x` | 4,040 | 24,105 |
| | `^(.*?,){11}P` | 3,869 | 65,871 |
| | `(\w+) (\w+) (\w+)\W*$`, extract | 143 | 8,504 |

- **We were faster on all 28 patterns that we chose first,** by 1.4 to 39 times. The slow ones come from a search for patterns that are hard for us.
- **An automaton would help with all slow ones but the `extract`,** because they only ask whether there's a match. But it goes character by character, while our code can skip 16 at once in parts like `[^/]+`. For the `extract`, RE2 can start at the end of the text.
- **Clearing the bitmap after every match was quadratic.** Replacing all matches of `(a+b)+` took 1,621 ns per byte in a text of 300 KB. Whatever has failed after the end of a match would fail again, so nearly all of it can stay. Now it's 5.8 for 3 MB, against 30 in RE2. For `a.*x|b`, RE2 is quadratic itself, and ours isn't.
- **Unicode costs ASCII texts 4% on average** in patterns such as `\w+`. They have a version of the code that only knows ASCII, and leaves all other texts to a second one.

**Tried and dropped:** a faster way for Russian, Chinese and Korean, which didn't help French, Greek, Arabic or Hindi. ClickBench's titles are mostly Russian, so that would have been tuning for a benchmark.

## Other functions

**`stddev` of floats adds up distances from a number close to the values,** and their squares. The usual way updates the average with each value. In a small test with a million floats, ours was as fast or faster (2026-12-25). The errors:

| | The usual way | Ours |
|---|---|---|
| Normal values around a billion | 5e-8 | 3e-13 |
| Growing values | 9e-5 | 4e-14 |

Its weak spot is a huge first value: with 1e15 among values around 0, the error was up to 2e-5.

**`corr` and the like do the same with pairs,** and also add up the products of both distances. 10M rows on a Graviton5 with 8 cores, in ms (2026-12-28):

| | Groups | DuckDB | Ours |
|---|---|---|---|
| `corr` of two floats | 1 | 36 | 12 |
| | 1,000 | 35 | 18 |
| | 1M | 117 | 51 |
| Slope, intercept and `regr_r2` | 1 | 62 | 12 |
| | 1,000 | 46 | 17 |
| | 1M | 288 | 50 |
| `stddev` | 1 | 27 | 7 |
| | 1M | 78 | 27 |

**It's also more exact.** In a simulation, we compared the intercept of 2 to 29 pairs with exact fractions, where the values of `x` were close together and far from 0. The largest error was 2e-12, and 7e-10 with the usual way.

**If all values are the same, there's no correlation,** and that has to be certain. So the number that distances start from is exactly that value then. An average of 0.1 is only close to 0.1, but adding the average distance to it once more gives the value itself.

**`median` sorts by the key and the value.** With few groups, a sample shows which rows are close to the middle, and only these are sorted. (More on [quantiles](20261228-grouping-and-sorting.md#quantiles)) The other way is to group by both first, and count. With 8M rows on 4 threads, sorting took 60 to 70 ms of CPU time for whole numbers, and up to 245 for floats. Grouping took 95 before anything was sorted. It only wins with few different pairs, such as 17 ms for 1,000 of them. We don't do that yet. (2026-12-25)

**A `CASE` between texts that are put together is faster as a single text,** with a `CASE` for each of its parts:

```sql
CASE WHEN a THEN 'number ' || x WHEN b THEN 'number ' || y END
'number ' || CASE WHEN a THEN x WHEN b THEN y END
```

As written, each result is a text of its own that's made for all rows. We only change that if something in the results can fail, because those would also repeat all conditions before them. (`plan/choice.rs`) It would probably pay off for all others, too:

| TPC-H at scale factor 1, in ms | A text for each result | A single text |
|---|---|---|
| 3 results with sums, which can fail | 36 | 13 |
| 25 of them | 245 | 28 |
| 100 of them | 6,796 | 114 |
| 3 results with a number | 22 | 11 |
| 5 results with a text, as groups | 22 | 10 |
| 5 results with a text, filtered with `LIKE` | 53 | 18 |
| 5 results with different parts | 35 | 34 |
| 100 results with a text | 226 | 62 |

The queries with 25 and 100 results read `orders`, and all others `lineitem`. (Graviton5 with 8 cores, 2026-12-28)

**The parts of a single date are faster in general purpose registers.** SIMD loops split four dates at once into year, month and day, with an [algorithm by Neri and Schneider](https://doi.org/10.1002/spe.3172) in 45 instructions. Loops over single rows did the same with one lane that counts. With 64 bits, the same algorithm takes 25 instructions, because a product fits without splitting it, and the SIMD units are free for everything else, such as digits. `strftime(time, '%Y-%m-%d')` for 5M timestamps took 117 ms of CPU time before, 59 now, and 207 in DuckDB. A part of that comes from splitting each date only once, and not again for each of its parts. (Graviton5, 2026-12-28)

**Searching a whole page at once** for `LIKE '%google%'` was only about 8% faster than text by text. (M4, 2026-12-23) On Graviton5, it [isn't worth it](20261230-vortex.md#searching-whole-pages-in-parquet) either.

### Math functions

There are no instructions for `sin`, `ln` or `power`. DuckDB and PostgreSQL call the C library for each value. We generate their steps with SIMD, for two values at once and without branches (`math.rs`). TPC-H's `lineitem` with 6M rows, in ms of CPU time, where reading the column takes 25 of ours and 103 of DuckDB's (Graviton5, 2026-12-29):

| | DuckDB | Ours |
|---|---|---|
| `ln(x)` | 124 | 53 |
| `sin(x)` | 187 | 62 |
| `tan(x)` | 200 | 76 |
| `atan2(x, y)` | 227 | 102 |
| `asin(x)` | 139 | 93 |
| `tanh(x)` | 180 | 74 |
| `cbrt(x)` | 168 | 86 |
| The distance between two points on earth, with 2 `sin`, 2 `cos` and an `asin` | 441 | 239 |

- **They're at most 0.78 units of the last digit away from the exact result.** 0.5 is the closest float. Most of them are within 0.5, because the last steps are calculated with the sum of two floats, which has about 106 bits. `scripts/semantics/accuracy.py` compares 20,000 random numbers for each function with results that have 400 digits.
- **Angles from 2^45 on need another way,** or no digit of `sin(1e300)` would be right. At first, both ways were calculated for all values, as elsewhere. That made `sin` more than twice as slow, 14 instead of 6 ns, because the CPU can only look so far ahead. Now a single branch leaves such lanes to plain Rust. That's one instruction for the register allocator (`rare_2d`), which leaves all registers alone, so the loop around it doesn't have to know about it.

### Random numbers

**`random()` has no state.** It's calculated from the number of the row, the number of the call, and a seed for the statement, with seven rounds of AES (`chance.rs`). So it's an expression like any other: the optimizer can move and copy it, some rows can be read twice, and `setseed` returns the same with any number of threads. DuckDB has a generator for each thread instead, so its result after `setseed` changes from run to run with 8 threads.

TPC-H's `lineitem` with 6M rows, in ms of CPU time on Graviton5:

| | DuckDB | Ours |
|---|---|---|
| `count(*) ... WHERE random() < 0.01` | 68 | 11 |
| `max(random())` | 70 | 13 |
| `SELECT * ... ORDER BY random() LIMIT 10` | 575 | 117 |
| `l_orderkey, l_comment ... WHERE random() < 0.01` | 374 | 100 |
| `avg(l_quantity) ... TABLESAMPLE 10% GROUP BY l_returnflag` | 50 | 17 |
| `max(uuid())` | 75 | 62 |
| A join with `orders`, and `WHERE random() < 0.5` | 286 | 67 |

- **Five rounds are enough for all statistical tests,** says the [paper](https://users.cs.utah.edu/~hari/teaching/bigdata/random123sc11.pdf) that this idea is from, and it recommends seven. The two more take 0.2 ns for each row.
- **The comparison is one of whole numbers in the end:** the optimizer turns `random() < 0.01` into `bits < 90071992547410`, so no float is ever made.

### Series

**`generate_series` between two constants never needs memory.** Its rows are `start + number * step`, so a filter or a join turns into a range of row numbers, and all others are never made. With ends that depend on a row, it's like `unnest`, but the values are calculated from three numbers and not stored.

**With months, each value depends on the one before:** 2024-01-31, 02-29, 03-29. But once the day is at most the 28th, every month has it, and then only the number of the month changes. So four values can be made at once, and how many there are is known. One value after the other took 43 ns each. For 6.8 million of them, that and sharing few rows among more threads made it five times as fast (270 to 51 ms).

Graviton5 with 8 cores, TPC-H at scale factor 1, the best of five in turns with DuckDB 2.0.1, while others used the machine (2026-12-28):

| | DuckDB | Ours |
|---|---|---|
| `sum(i)` of a billion values | 996 ms | 85 ms |
| `WHERE i % 7 = 3`, a billion values | 4,585 ms | 177 ms |
| `GROUP BY i % 1000`, a billion values | 9,139 ms | 399 ms |
| `WHERE i BETWEEN 5000 AND 5010`, of a billion | 1,267 ms | 1.0 ms |
| Joined with 25 numbers, of a billion | 1,777 ms | 1.5 ms |
| Which of 6 million numbers aren't in `orders` | 115 ms | 11.5 ms |
| `orders` for each day in 40 years | 34 ms | 18 ms |
| Lines on the way on each day, 99 million values | 510 ms | 90 ms |
| All months between the first and last order of each customer | 114 ms | 51 ms |
| `generate_series(1, l_linenumber)` for 6 million rows | 76 ms | 24 ms |

### Hashes

`hash` runs with SIMD in the pipeline, with the hash that groups use, and `md5` has a kernel of its own. For all lines of TPC-H, measured in the same way: `max(md5(l_comment))` takes 158 ms, and 250 in DuckDB. `max(hash(...))` takes 9.5 against 21 ms for a number, 19 against 42 for three of them, and 24 against 71 for `l_comment`.

## Decimals with 128 bits

Decimals that need more than 64 bits are [stored like a text](../architecture/overview.md#what-a-value-looks-like), and calculated as a pair of registers. At first, plain Rust did that, one row at a time. Now there are kernels (`large/kernel.rs`). What each function costs, in ns of CPU time per row, for the totals of 1.5M groups (Graviton5 with 8 cores, 2026-12-29):

| | Plain Rust | Generated | DuckDB |
|---|---|---|---|
| `total * 2` | 68 | 10 | 5 |
| `total + total` | 73 | 7 | 4 |
| `total / 3`, a float | 22 | 5 | 4 |
| `round(total, 1)` | 255 | 11 | 156 |
| `sum(total)` | 63 | 7 | less than 1 |
| `total::VARCHAR` | 85 | 19 | 177 |

DuckDB is faster for the simple ones, because its vectors have 128 bits. Ours are packed and unpacked for each function. The whole query still takes 0.4 times its CPU time.

A Parquet file with 10M rows, where `a` has up to 23 digits and `b` fits in 64 bits, although its type has 38 digits, in ms of CPU time:

| | DuckDB | Ours |
|---|---|---|
| `sum(a), avg(a)` | 208 | 131 |
| `sum(b)` | 228 | 89 |
| `sum(a), max(a)` for 1,000 groups | 299 | 188 |
| `count(*) WHERE a > 100000000000` | 207 | 89 |
| `max(a * 2 + 1)` | 224 | 219 |
| `max(a / 3)` | 4,824 | 124 |
| `max(round(a, 1))` | 2,873 | 192 |
| `max(length(a::VARCHAR))` | 3,064 | 314 |
| A text to `DECIMAL(38, 2)` | 607 | 256 |
| A float to `DECIMAL(38, 2)` | 205 | 55 |

- **Nearly all numbers have 12 bytes,** so these go through without any branch that depends on the number. Everything else has blocks of its own, which come back to the same calculation.
- **Dividing by a constant** multiplies with its inverse, in [two steps with 64 bits each](https://gmplib.org/~tege/division-paper.pdf). That's also how such a number is printed.
- **The closest float** comes from the same division: it goes on until 61 bits are certain, and a last bit says whether anything is left. So it's only rounded once. Before, larger numbers were printed and read again.
- **Rounding is a single function.** The front end writes `x / 10 + x % 10 * 2 / 10` with whole numbers, which is five of them.
- **Several constants are added up first.** A `UBIGINT` is stored as the number minus 2^63, so `u + 1` adds two of them. `min(u + 0)` for 12M rows took 1.6 s of CPU time in plain Rust, 0.27 with a kernel for each step, and 0.16 with a single one.
- **What fits in 64 bits is as fast as before:** TPC-H takes 0.99 times the CPU time, and TPC-DS 1.00.
- **Sums with 128 bits hardly cost more than those with 64,** also for many groups: 98 instead of 93 ms for 1.5M groups, and 93 instead of 87 for 200,000. A sum gets 128 bits if the whole table could need them, even if each group only has a few rows. Starting with 64 bits there, and running again if one doesn't fit, would save about 6%. So we don't.
- **Always having 128 bits, as DuckDB and DataFusion do,** would cost 0.8% more CPU time in TPC-H and 1.8% in TPC-DS, but Q51 there would take 176 instead of 99 ms, because of its windows. So it's only done where 64 bits aren't proven to be enough. Joins know that before their last step, because the most matches of each key are counted while the other tables are stored. In TPC-H and TPC-DS, that leaves three queries with 128 bits, also at scale factor 5, and the decision costs nothing that we could measure (0.996 and 0.994 times the CPU time of before, 2026-12-30). What it gives is that nothing runs a second time anymore because a sum didn't fit.
- **A product that's only added up is never made.** `sum(p * q)` with 12 digits each could need 128 bits, but only the sum does: with `q = h * 2^22 + l`, it's `sum(p * h) * 2^22 + sum(p * l)`, and all of these products fit in 64 bits. With more digits, both factors are split after 31 bits, which gives three sums. Over a CSV file with 6M rows, `sum(p * q)` takes 235 ms of CPU time like that, and reading both columns alone takes 231. With kernels for numbers of 128 bits, it was 337, because each product was packed like a text and unpacked for the sum (2026-12-30).
- **The check has to be cheap,** because it's made for every part of a query. At first, it built the plan with 128 bits each time to see whether anything had changed. That took 0.6% of the CPU time of TPC-DS at scale factor 1. Now it only works out how large everything can be, and the other plan is made if something doesn't fit.

## Patterns that are calculated

Such as `path NOT LIKE '%,' || id || ',%'`, or `s ~ p` with a pattern from another table. Of the 4,717 SQLStorm queries that we may read, 17 have such a `LIKE`. All of them look for a value of another table anywhere in a text. None uses `~`. We finish 16 of the 17, and the last one isn't supported because of its recursion.

**What others do:**

| | A calculated `LIKE` | A calculated regular expression |
|---|---|---|
| [DuckDB](https://github.com/duckdb/duckdb/blob/main/src/function/scalar/string/like.cpp) | A general matcher for each row | [Compiled again for each row](https://github.com/duckdb/duckdb/blob/main/src/function/scalar/string/regexp.cpp) |
| [PostgreSQL](https://github.com/postgres/postgres/blob/master/src/backend/utils/adt/like_match.c) | A general matcher for each row | [The last 32](https://github.com/postgres/postgres/blob/master/src/backend/utils/adt/regexp.c) are kept |
| DataFusion, with [arrow-rs](https://github.com/apache/arrow-rs/blob/main/arrow-string/src/like.rs) | Looks at the shape again when the pattern changes, and keeps one | [All of a batch](https://github.com/apache/arrow-rs/blob/main/arrow-string/src/regexp.rs) are kept |
| [ClickHouse](https://github.com/ClickHouse/ClickHouse/blob/master/src/Functions/MatchImpl.h) | `%text%` is a search, others are regular expressions | [1,000 are kept](https://github.com/ClickHouse/ClickHouse/blob/master/src/Functions/Regexps.h) while a function runs |

**For `LIKE`, we use what the constants say while planning.** There's one kernel for the shape, and each piece between two `%` is put together as a text. Values with a `%` are split by the same kernel. (`text/calculated_like.rs`) A value that ends with a backslash changes what the constant after it means, as in `x || '\a'` or `x || '%%'`. We got both wrong at first.

**Per text of 15 bytes on one core,** without reading the columns, and the whole query on 8 cores. (Graviton5, 2026-12-28)

| | Ours | DuckDB | 8 cores, in ms |
|---|---|---|---|
| `LIKE '%,' \|\| id \|\| ',%'` | 14.3 ns | 35.6 ns | 21 and 60 |
| `LIKE a \|\| '%'` | 1.2 | 4.4 | 16 and 55 |
| `LIKE '%' \|\| w \|\| '%'`, every tenth value has a `%` | 6.4 | 10.0 | 16 and 43 |
| The same with `'%_'` at the start, which plain Rust does | 21.8 | 21.2 | 27 and 52 |
| The whole pattern is in a column, as `%abc%` | 12.6 | **10.0** | 20 and 43 |
| `ILIKE '%' \|\| w \|\| '%'` | 11.1 | 58.0 | 24 and 71 |
| Join of 1M texts with 25 names | 5.2 | 9.2 | 23 and 40 |
| The same with 1.5M texts of 48 bytes | 7.4 | 36.5 | 60 and 249 |
| Join of 100,000 texts with 1,000 names | 7.0 | 14.4 | 108 and 209 |
| `~` with 10 patterns from a column | 33.4 | 3,819 | 8 and 489 |
| 256 patterns | 63.2 | 2,223 | 16 and 264 |
| 4,096 patterns | 126.4 | 1,853 | 30 and 217 |
| Another pattern for each row | 2,578 | 4,263 | 356 and 621 |
| `regexp_extract` with 10 patterns | 45.8 | 3,353 | 9 and 440 |
| `regexp_replace` with 10 patterns | 53.2 | 3,411 | 10 and 413 |
| Join of 1M texts with 25 patterns | 35.5 | More than 1,500 | 118 and 26,924 |
| Join of 100,000 texts with 1,000 patterns | 105.0 | Not measured | 1,500 |
| For comparison, `~` with a constant | 0.7 | 50.0 | 3 and 17 |

DuckDB's join with 25 patterns ran while the machine was busy with other work.

- **A simple matcher in Rust took 125 ns** for `%abc%`, mostly because it asked for memory for each row.
- **Putting `',' || id || ','` together** takes about 8 of the 14.3 ns. Comparing its parts directly could save some of that.
- **A kernel for each pattern of `LIKE` isn't worth it.** At best, it would be about twice as fast. That's how long the same patterns take as constants in one query: 141 instead of 276 ms for 25 names and texts of 48 bytes, and 356 instead of 690 for 100 names. Generating the kernels comes on top, about 50 µs for each.
- **For regular expressions, it is.** Reading a pattern and running it once takes 2.6 µs, and generating its kernel 40 to 110. So it first runs as it is, and gets a kernel after 10,000 steps, which should take about as long as generating one. (`crates/runtime/src/patterns.rs`) With a limit of 5,000 to 40,000 steps, times differed by less than 25%. With 2,500, 4,096 patterns took twice as long.
- **1,000 kernels that take turns are slow,** 105 ns for each text instead of about 35 with 25. Our guess is that their code doesn't fit into the first cache.
- **Searching for all patterns of another table at once,** such as with Aho-Corasick, would be one pass over each text instead of one for each pattern. With 1,000 names, a text takes 7 µs now. If one pass took 50 to 100 ns, which is a guess, that would be about 100 times as fast. Not tried.

## JSON values of another type

What if a query compares a field with a number, but a row has something else in it? Tried or read on 2026-12-25, and what we do is in the [clarifications](../clarifications.md#json):

- **DuckDB 2.0.1** casts the value, and fails if it can't be a number.
- **DataFusion 56** has no type for JSON. It can't even read a file where a field has objects in some lines and numbers in others.
- **PostgreSQL** has two ways. In its path language, comparing `"foo"` with 0 is `unknown`, so that value is [left out](https://www.postgresql.org/docs/current/functions-json.html). With `jsonb` on both sides, all types have an [order](https://www.postgresql.org/docs/current/datatype-json.html): objects are the largest, then arrays, booleans, numbers, strings, and null.

**Never measured:** how much memory queries over JSON values take, and such values in files on S3.

## Several values in JSON

Paths such as `$.items[*].price`, rows from arrays, and functions that change values. The data is a file with 600,000 events and 150 MB, in `local/experiments/json_arrays/`. All of it was measured on a Graviton5 with 8 cores while other jobs ran. (2026-12-28 and 2026-12-29)

**Rows from arrays,** with `unnest(items)`, in ms of CPU time:

| | DuckDB | With lists | In one walk |
|---|---|---|---|
| Count and sum by a field of the items | 860 | 215 | 165 |
| Count by tag | 286 | 71 | 57 |
| Events with more than 3 items | 621 | 83 | 83 |
| Events whose first item has some name | 670 | 64 | 63 |

- **Everything becomes `unnest`.** `json_to_recordset`, `JSON_TABLE` and `json_each` are subqueries over it, such as `LATERAL (SELECT i->>'a' AS a FROM unnest(t.items) AS u (i))`. (`front_end/json_table.rs`)
- **Such a subquery has to be a part of the join.** It only calculates something for each value, so it's `unnest` itself with other columns. If its rows are made first and then joined with the ones that they came from, it takes three times as long: 201 instead of 64 ms.
- **An array is only read once,** however many fields of its items are needed. (`text/json/items.rs`) Before, a list of all items was made first, then a row for each of them, and then each item was searched for its fields. Without the time for reading the columns, `unnest` takes this much CPU time for 1.8 million items of 40 bytes, from a Parquet file in memory:

  | | DuckDB | With lists | In one walk |
  |---|---|---|---|
  | The items themselves | 155 | 57 | 40 |
  | One field | 259 | 88 | 48 |
  | Two fields | 381 | 119 | 72 |
  | Three fields, with a price as `DOUBLE` | 552 | 150 | 100 |
  | A filter by the price, and another field | 320 | 109 | 67 |
  | `unnest(items->>'$[*].sku')` | 154 | 54 | 36 |

- **With a filter, there are two ways:** at first, only what the first condition needs is made together with the items, and the rest for those that are left. If more than a quarter of them need the rest, everything is made at once.
- **An index of all places doesn't help.** [simdjson](https://arxiv.org/abs/1902.08318) first writes down where all brackets and quotes are, and only then looks at them. For up to 2 kB at a time, that took 15 instead of 16 ns for an item, but 31 instead of 30 with two fields, and 50 instead of 44 with three. The end of each array is all that the CPU can't predict, which costs 3 to 4 ns for each item. The rest is plain work, and an index is more of that.

**Making JSON is putting texts together,** which generated code already does well: `json_object('a', x)` is `'{"a":' || x || '}'`. Only strings need a kernel, for their escapes.

**Conditions in paths,** such as `$[*] ? (@.price > 990)`, are a part of the search. (`text/json/truth.rs`) Each comparison happens as soon as its value is found, and leaves one bit if it's true, and another one if it's false. If both are missing, it's unknown, as in PostgreSQL. At the end of an item, the whole condition is only logic on these bits.

CPU time in ms for 600,000 rows with 1.8 million items, without reading the column. DuckDB has no such paths, so there it's `list_filter` with a lambda:

| | DuckDB | Plain Rust | Kernel |
|---|---|---|---|
| Is there any item with `@.price > 990`? | 321 | 713 | 45 |
| All of these items | 341 | 726 | 49 |
| Is there any with `@.sku == "sku-7"`? | 266 | 630 | 28 |
| One field of an object, `$.n > 990` | 60 | 237 | 12 |

- **The simple version makes a vector** with all values of each item, and turns numbers into floats with the standard library. That's probably what took so long, but nobody has profiled it.
- **`json_path_exists` and `@?` stop at the first item that matches,** and don't make a list anymore.
- **Still in plain Rust:** `like_regex`, because each regular expression is a kernel for whole texts, comparing two paths with each other, `$` in a condition about items, `..`, more than one condition in a path, and any text where an array stands for its values.

**Changing values is copying.** For `json_set`, `-`, `#-`, `||`, `json_merge_patch` and others, a kernel only looks for the places where something changes, and notes which pieces of the texts make up the result. (`text/json/splice.rs`) Then all pieces are copied without the spaces between values, 64 bytes at a time. (`text/json/pieces.rs`)

CPU time in ms for 600,000 objects with 100 bytes each, or as many arrays of items where it says so, without reading the column:

| | DuckDB | Plain Rust | Kernel |
|---|---|---|---|
| `json_set` of a number | 158 | 361 | 45 |
| `json_set` in a nested object | 167 | 408 | 58 |
| `json_set` with a new key | 163 | 401 | 56 |
| `o - 'key'` | 128 | 331 | 58 |
| `o #- '{address,zip}'` | 131 | 400 | 54 |
| `o \|\| p` with another column | 219 | 471 | 79 |
| `json_merge_patch` with a constant | 207 | 536 | 54 |
| `json_merge_patch` with another column | 222 | 584 | 80 |
| `json_strip_nulls` | 151 | 402 | 19 |
| `json_strip_nulls` of all items | 198 | 481 | 23 |
| `json_pretty` | 98 | 410 | - |

- **Paths and keys are read from each row,** also if they are constants. That takes a few instructions more than keys in the code, but there's a single kernel for all of them. It's never compiled again, and works for paths from a column as well.
- **Where two pieces meet,** a comma may be missing or left over. The code that puts them together takes care of that. So whoever looks for the pieces doesn't have to know if a value is the first or the last one.
- **Spaces are rare in JSON from programs, but not in all of it.** If a block has none outside of strings, it's copied as it is. Otherwise, a table with 256 entries closes the gaps for 8 bytes at a time, without a branch.
- **Rare cases stay in plain Rust:** keys that have to be escaped, are longer than 60 bytes or come twice, new objects and arrays around a new value, as in `json_set(j, '$.a.b.c', 1)` without `a`, and objects within the second argument of `json_merge_patch`. A nested patch needs the same again on each level.
- **`json_pretty` has no kernel.** How long its result gets depends on how deep everything is nested, so it would need a second pass only to reserve memory. And it's for people, who look at a few values.

**For `VARCHAR` columns, checking whether they are JSON takes longer than most functions.** `json_array_length` takes 99 ms for a `VARCHAR`, and 20 for the same values as `JSON`, where that's known already. DuckDB takes 76 ms for the first one. The check goes from one value to the next, about 1 ns for each byte. With masks for 64 bytes, as in the kernels for lines of a file, it could be a lot faster. But those only find what matters for reading a line, and not each number or word that's wrong.

## Faster builds

**What helped,** in CPU time for the `compiler` library (2026-12-25): compiling the walk over the syntax tree only once took it from 139 to 109 s. Before, each of our visitors had its own copy, together 63% of the machine code. Less debug info and only 4 parts for each crate took it to 65 s.

**How many parts a crate is compiled in matters most after a small change.** By default, Rust optimizes the parts of a crate together (ThinLTO), and we had 4 of them. So after one changed line, nearly everything was compiled again. CPU time for the `compiler` crate with its unit tests, after one line in `text/blobs.rs` and one in `front_end/expression.rs` (2026-12-31, Graviton5, single runs next to other jobs):

| Parts | Optimized together | From nothing | After a change | Its unit tests |
|---|---|---|---|---|
| 4 | Yes | 140 s | 117 and 135 s | 20 s |
| 16 | Yes | 174 | 101 and 134 | 20 |
| 4 | No | 111 | 97 and 96 | 23 |
| 16 | No | 119 | 10 and 65 | 25 |
| 64 | No | 143 | 27 and 46 | 26 |
| **256, the default** | **No** | 152 | **5 and 21** | 26 |

- **In return, tests get slower,** whole queries by about 8%. Generic functions get a part of their own, so small ones such as `fill` aren't inlined anymore.
- **`opt-level = 1` didn't help.** It saved 15% for this crate alone, but hardly anything for all of them together, and programs got larger.
- **16 parts for `runtime`** could only make its tests faster, and a change there takes 291 s instead of 122.
- **LLD saves up to 52 s for everything together after a change,** and hardly anything for a build from nothing.

**What it adds up to,** for `cargo test --workspace --no-run` with two compilers at once (2027-01-01). The CPU time is more reliable than the clock, because other jobs ran meanwhile:

| | Before | After |
|---|---|---|
| Everything from nothing, CPU time | 1,272 s | 1,026 s |
| On the clock | 648 s | 543 s |
| A line in `compiler`, CPU time | 308 s | 37 to 61 s |
| A line in `runtime` | 465 s | 122 s |
| A line in a test of `compiler` | 10 s | 14 s, because all of them are one program |
| Size of `target` | 11.7 GB | 6.3 GB |

- **The 22 test programs of `compiler` had 2.2 GB.** As a single one, they have 131 MB.
- **Compressing debug information saves another 2.2 GB.** After a line in `compiler`, a build took 77 and 76 s instead of 115 and 88, because much of it was waiting for the disk. It has to be zlib: with zstd, backtraces lose their line numbers.
- **One program each for `postgres` and `vortex`** would save about 0.8 GB more, and up to 25 s of linking after a change. They have 12 and 5 programs.

**Would splitting the `compiler` crate help?** After changing a constant in `joins/`, building it takes 44 s of CPU time with incremental builds, and all tests 60 s. Without them, it's 70 and 378 s. (Quiet Graviton5 with 4 cores, 2026-12-26)

- **Incremental builds gain most,** but need several GB more for each workspace.
- **Splitting off the kernels isn't enough.** They were nearly half of the lines, but only 10% of the machine code.
- **A split that helps needs six crates instead of four:** plans and kernels at the bottom, the front end and the optimizer side by side above them, and the runtime on top.
- **It's an open question for Kuba,** but not an urgent one.
