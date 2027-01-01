# Runs of codes

**Goal:** go through runs of dictionary codes faster, and pick single rows out of them. [In TPC-DS](../research/20261228-generating-code.md#which-share-unpacking-takes), this takes 10% of the CPU time.

**The bar:** at least 5% less CPU time for all of TPC-DS, clearly more than two builds of the same code differ by, and no other benchmark slower. Otherwise, it becomes a parked commit, and the numbers go to the notes.

## What takes the time

Parquet stores codes as runs: either one code and how often it's repeated, or groups of 8 packed codes. How they look in what the queries read, on 2027-01-01:

| | TPC-DS | ClickBench | TPC-H | Join Order Benchmark |
|---|---|---|---|---|
| Repeated runs that are read | 27.3M, 13 values on average | 4.9M, 42 values | 0.1M, 9 | 1.8M, 64 |
| Packed ones | 1.4M, 224 values | 4.0M, 33 values | 0.7M, 247 | 3.2M, 207 |
| The same for picking | 28.2M and 1.0M | 6.7M and 5.1M | 0.0M and 0.6M | 2.4M and 2.6M |
| Rows that are picked | 10% | 2% | 6% | 3% |

- **TPC-DS has nearly only repeated runs, and 80% of them have 9 to 16 values.** A ticket has about 12 items, all with the same customer, store and date. Six columns of `store_sales` have a run for each ticket.
- **In ClickBench, both kinds take turns,** and 46% of the packed runs only have a single group.
- **When picking, 88% of the runs have nothing that's needed** in TPC-DS, and 94% in ClickBench. Those that do have about 10 rows, because filters are mostly about the customer, the store or the date, and so about whole tickets.
- **A run takes 6.3 ns** in TPC-DS and 9.2 in ClickBench, and 5.3 and 6.9 when picking. That's 20 to 30 cycles for a header and a few equal values.

**Why it takes that long,** going by samples of single instructions:

- **Each run took two rounds of a loop,** one for its header, and one for its values.
- **Waiting for what was just written.** Which rows have a value was written as single bits into a byte in memory. Each row had to wait until the one before had arrived there, which was 40% of the time of that function. Levels did the same with words.
- **Waiting for the header.** If the compiler makes a calculation out of the question which kind a run is, the place of the next header depends on it, and each run takes 11 cycles more.
- **Wrong guesses** about the length of a run are only a smaller part, because 8 values at once already cover most.

## What others do

- **DuckDB** goes through runs in a [loop](https://github.com/duckdb/duckdb/blob/main/extension/parquet/include/parquet_rle_bp_decoder.hpp) with a branch for each kind, and fills repeated ones with `std::fill_n`. To pick rows, it only skips whole runs.
- **Velox** finds out with a [binary search](https://github.com/facebookincubator/velox/blob/main/velox/dwio/parquet/reader/RleBpDataDecoder.h) how many of the wanted rows are in each run, and then handles the run as a whole. There are two or three branches for each run.
- **[BtrBlocks](https://www.cs.cit.tum.de/fileadmin/w00cfj/dis/papers/btrblocks.pdf)** always writes whole vectors, also behind the end of a run, because of wrong guesses about its length. That made blocks with runs 76% faster. It looks up the value of a run before writing it, if runs have more than 3 values on average. We've done both since 2026-12-28, with 8 values at once.
- **[Parquet-Select](https://www.microsoft.com/en-us/research/uploads/prod/2023/06/parquet-select-sigmod23.pdf)** picks packed values with an instruction that only x86 has (`PEXT`), and counts the wanted rows of a repeated run with a bitmap. It's up to 9 times as fast as Arrow for repeated ones, and gets slower if both kinds take turns. SVE2 has the same instruction (`BEXT`), but not on the M4.
- **[ORC](https://arxiv.org/pdf/2304.05028)** needs three times as many wrong guesses as Parquet, because it has four kinds of runs, and more of them.

## Where we go further

**A run takes a single step, in which the CPU hardly has to guess or wait for anything.**

1. **The next header is read in the same step,** and not in one of its own. A repeated run always has the same number of bytes, so the next step can start before anybody knows how long this one is.
2. **16 values are always written.** That's enough for most runs of TPC-DS.
3. **Short packed runs are unpacked right there,** up to 4 groups, with the same instructions for all numbers of bits (`kernels/src/unpack.rs`). Calling a kernel takes longer than that.
4. **Picking skips runs without writing anything.** For those with wanted rows, the value itself is written, and not its code, which was looked up again later. If runs are short and many single rows are wanted, it's faster to read everything and pick from that. 16 of the positions show whether it's like that.
5. **Which of the wanted rows have a value** is found out in words of 64 rows, without a branch, and the result is collected in a register.

**It's in Rust with NEON,** and not a generated kernel: a loop like that only needs a mask and a few tables for each number of bits, which stay in registers. So nothing has to be compiled at runtime, which takes 15 to 75 µs for each kernel. Long packed runs still have theirs.

**Nothing about safety changes.** A code is looked up in a dictionary that has an entry for every number with so many bits, as before. The new loop stops before the end of the data and of the output comes close, and the code from before does the rest. So no buffer needs more room.

## What was tried and left out

In a program with a switch for each of them, so that two builds can't differ. The loops by hand had promised more:

| | TPC-DS without it | |
|---|---|---|
| Writing 24 values with 32 bits if many runs are longer than 16 | +0.1 and -0.5% | Left out |
| Comparing 8 positions at once | +0.4 and -0.6% | Left out |
| A second way of picking, which writes short runs as a whole | +0.4% | Replaced by reading everything, which needs no code of its own |
| Collecting the levels in a register, too | Levels took 91 to 94 ms instead of 95 | Left out |
| **Reading everything if single rows are wanted** | +0.4 and +0.3%, and 2 to 3% for Q75 and Q89 | Stays, 15 lines |
| **Unpacking short packed runs in place** | 0.0%, but 2.9% for 14 queries of ClickBench, each of them | Stays, 80 lines |

The loops by hand also suggested another way of writing levels. They took as long as before, so that isn't in here either.

## What it brings

Measured on 2027-01-01 on a Graviton5 with 8 cores, alone and in turns. The version before was built twice, with its functions in another order, to see what two builds of the same code differ by. CPU time of all queries together, from the medians of each:

| | Before, two builds | After | | Two equal builds differ by |
|---|---|---|---|---|
| **TPC-DS,** five rounds | 4,917 and 4,925 ms | 4,633 ms | **-5.8 and -5.9%** | 0.2% |
| **TPC-DS, factor 5,** one round | 19,474 and 19,527 ms | 18,166 ms | **-6.7 and -7.0%** | 0.3% |
| ClickBench, one round | 5,194 and 5,336 ms | 5,199 ms | +0.1 and -2.6% | 2.7% |
| TPC-H, one round | 1,583 and 1,583 ms | 1,583 ms | 0.0% | 0.0% |
| Join Order Benchmark, two rounds | 14,163 and 14,141 ms | 14,139 ms | -0.2 and 0.0% | 0.2% |

- **77 of the 99 queries of TPC-DS are over 2% faster,** and none is over 2% slower. Q88, Q34 and Q96 take 18 to 19% less, and 24 to 26% less with more data.
- **The gain is there in each of the five rounds,** between 4.8 and 6.3%.
- **In ClickBench, it's lost in the noise** as a whole. Q3 and Q30, which add up columns with short runs, take 6% less.
