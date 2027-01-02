# What makes us fast

Where our lead over DuckDB comes from, and which of our ideas bring something. [Where the time goes](20261230-where-the-time-goes.md) says what each part of a query takes. This note is about why.

Twelve queries in both engines, with the counters of the CPU, and then with one idea left out at a time. Measured on 2027-01-02 on a Graviton5 with 8 cores and nothing else running, with `d915b755` and DuckDB 2.0.1, both compiled for this CPU. TPC-H and TPC-DS are at scale factor 5, and ClickBench has 10 of its 100 files.

## In short

- **The usual lead of 2 to 3x is the same work, done with fewer cycles for each row.** No single trick is behind it: decompressing takes about half as many, decoding a third, groups a quarter to a half.
- **What helps calculations the most is that we know how large the numbers are.** The footers of the files say that, so sums fit in 64 bits, and nothing has to be checked. Without it, TPC-H Q1 takes 4 times as long, which is longer than in DuckDB.
- **The largest leads come from one thing each:** groups that nobody needs (ClickBench Q18), a pattern that's compiled (Q29), or sorting and windows (TPC-DS Q51).
- **Threads aren't a reason. They cost us a part of the lead,** wherever a query has many small steps. In the Join Order Benchmark, we need 2.4 times fewer cycles, but are only 1.6 times as fast.
- **In queries about text, a part of the lead isn't fair:** DuckDB checks that each text is valid UTF-8, which is 14 to 23% of its time in three queries. [We don't](../sql-semantics.md).
- **Snappy is the largest part that's left:** about half of our time in TPC-H Q6 and Q9, and ClickBench Q21.

All 277 queries of the four benchmarks, as geometric means. A lead in cycles is one in instructions, multiplied by how many more of them we do in each cycle:

| | On the clock | Cycles | Instructions | Per cycle, DuckDB and ours | Busy threads, DuckDB and ours |
|---|---|---|---|---|---|
| ClickBench | 3.4x | 3.9x | 3.8x | 3.0, 3.1 | 5.0, 4.7 |
| TPC-H | 1.9x | 2.1x | 1.4x | 2.9, 4.1 | 6.7, 6.4 |
| TPC-DS | 1.9x | 2.5x | 2.0x | 3.0, 3.8 | 5.1, 4.2 |
| Join Order Benchmark | 1.6x | 2.4x | 1.8x | 2.6, 3.4 | 5.1, 3.8 |

**In TPC-H, half of the lead is waiting less,** and not doing less. Snappy shows how: for 8 bytes, both engines need about as many instructions (60 and 51), but DuckDB takes 16.5 cycles for them, and we 9.2. Each element of a compressed page says where the next one starts, and Google's library, which DuckDB uses, goes from one to the next. Ours [jumps over two at a time](20261228-reading-files.md#snappy).

## The twelve queries

The time on the clock with all threads, and everything else for each row of all tables that the query names. With two numbers, the first one is DuckDB's. "Threads" is how the lead changes from one thread to eight, and "waiting" is the share of cycles where nothing could start, because an earlier result or the memory was missing:

| Query | DuckDB | Ours | Lead | One thread | Threads | Cycles | Instructions | Wrong guesses | L2 misses | Waiting |
|---|---|---|---|---|---|---|---|---|---|---|
| ClickBench Q18, any 10 groups | 67 ms | 4.8 ms | **13.9x** | 37x | 0.37x | 134, 6 | 401, 20 | 1.6, 0.04 | 1.8, 0.2 | 35, 36% |
| ClickBench Q29, a pattern | 887 | 73 | **12.1x** | 12.3x | 0.98x | 2,091, 169 | 10,545, 571 | 8.5, 2.5 | 5.4, 2.6 | 31, 28% |
| TPC-DS Q51, windows | 350 | 67 | **5.2x** | 6.1x | 0.86x | 90, 17 | 273, 59 | 0.57, 0.08 | 1.3, 0.4 | 41, 40% |
| ClickBench Q21, `LIKE` | 128 | 37 | 3.5x | 2.9x | 1.21x | 243, 77 | 591, 280 | 4.2, 0.5 | 3.2, 1.6 | 27, 41% |
| TPC-H Q1, 4 groups | 111 | 37 | 3.0x | 3.0x | 1.01x | 89, 28 | 328, 119 | 0.12, 0.04 | 0.9, 0.3 | 45, 41% |
| TPC-H Q6, a filter | 53 | 22 | 2.4x | 2.0x | 1.18x | 39, 17 | 110, 75 | 0.18, 0.03 | 0.8, 0.2 | 48, 38% |
| ClickBench Q17, many groups | 76 | 33 | 2.3x | 2.3x | 1.03x | 160, 64 | 458, 187 | 1.9, 0.6 | 2.8, 1.9 | 36, 40% |
| TPC-H Q9, six tables | 240 | 111 | 2.2x | 2.2x | 0.97x | 133, 56 | 295, 228 | 0.90, 0.11 | 4.8, 1.8 | 49, 41% |
| Join Order Benchmark 17e | 89 | 44 | 2.0x | 2.6x | 0.77x | 30, 11 | 80, 37 | 0.11, 0.04 | 0.8, 0.3 | 49, 37% |
| TPC-DS Q38, `INTERSECT` | 75 | 77 | 1.0x | 1.7x | 0.57x | 47, 29 | 146, 95 | 0.25, 0.19 | 0.8, 0.7 | 41, 37% |
| Join Order Benchmark 33c | 28 | 32 | 0.9x | 1.1x | 0.83x | 11, 9 | 29, 33 | 0.02, 0.03 | 0.2, 0.2 | 53, 35% |
| TPC-DS Q72 | 92 | 109 | 0.8x | 0.45x | 1.89x | 17, 33 | 50, 141 | 0.06, 0.04 | 0.3, 0.4 | 48, 35% |

Percentages below are shares of the cycles that we save, from samples of both programs. What's missing to 100% is mostly the system and handing out work, which we haven't looked into:

- **Q18: less work.** Any 10 groups are right, so we stop once we have them. Decompressing takes us 2.5 cycles for each row, and 8.7 in Q17, which reads the same columns to the end. If all groups are needed (`SELECT count(*) FROM (...)`), it's 77 and 33 ms, which is an ordinary lead of 2.4x.
- **Q29: the pattern, 85%.** DuckDB's library for patterns tries out ways one after the other (`BitState` in RE2) and takes 1,700 cycles for each row. Our function for this pattern takes 64.
- **Q51: sorting and windows, 85%.** For a running maximum, DuckDB builds a tree, and asks it for each row. We sort small numbers within partitions, and keep the largest value so far. Two rules of the optimizer also help: groups go right into the window without being stored in between, and the filter moves into it. Without them, it takes 15 and 17% longer.
- **Q21: searching the text 37%, checking UTF-8 34%,** reading 14%. If DuckDB didn't check, our lead in cycles would be 2.4 instead of 3.2x.
- **Q1: groups and sums 53%, decoding 30%, decompressing 13%.** DuckDB hashes and compares two texts for each row, and then adds up each of eight aggregates in a loop of its own, with sums of 128 bits. For us, the codes of the texts are the place of the group, and a single function does everything.
- **Q6: decoding and filtering 58%, decompressing 36%.** 89% of DuckDB's wrong guesses are in its filter for codes, which has a branch for each row.
- **Q17: groups 55%, UTF-8 23%,** decoding 12%.
- **Q9: joins 52%, decompressing 26%,** decoding 10%. 72% of DuckDB's wrong guesses are in its hash table. Where the keys allow it, ours are [bitmaps](20261228-joins-and-subqueries.md#kinds-of-tables), which need far fewer guesses. With hash tables only, we take 22% longer.
- **17e: reading 57%, joins 38%.** DuckDB also makes 2.8M pairs of rows that `min` doesn't need. That's less important than we thought: if we also have to count them, we take 21% longer.
- **Q38, 33c and Q72** are [below](#where-duckdb-is-better).

## Single pieces of work

One thread, and a query for each piece over the 30M rows of `lineitem`, in cycles for each row. Apart from the first two lines, the file isn't compressed. If a query does more than the piece itself, a simpler one is subtracted. Finding rows by a key is from samples:

| | DuckDB | Ours | |
|---|---|---|---|
| Decompressing numbers with 8 bytes | 16.5 | 9.2 | 1.8x |
| Decompressing texts with 26 bytes | 40 | 23 | 1.7x |
| Reading and adding up plain numbers | 7.8 | 2.1 | 3.7x |
| The same with dictionary codes | 4.5 | 1.6 | 2.8x |
| Reading codes, and a filter | 9.0 | 1.8 | 5.0x |
| Reading texts, and `LIKE '%special%requests%'` | 195 | 30 | 6.5x |
| **A product and its sum** | 4.2 | 0.15 | 28x |
| The same if we don't know how large the numbers are | 4.2 | 3.7 | 1.2x |
| Adding to one of 4 groups, by two texts | 26 | 5.0 | 5.2x |
| Adding to one of 50,000 groups, and 1M groups | 27, 66 | 13, 19 | 2.2x, 3.6x |
| Finding one of 50,000 rows by its key, and adding up a value | 5.2 | 4.0 | 1.3x |
| The same with 1M rows | 8.4 | 7.3 | 1.2x |
| Storing 7.5M rows, and finding them | 68 | 12 | 5.8x |
| Sorting by three columns, everything | 712 | 56 | 13x |

**One loop instead of many is the smaller part of it.** A small C program with four products and their sums shows each idea on its own, in cycles for each of them:

| | A loop for each step | One loop |
|---|---|---|
| Each product is checked, and sums have 128 bits | 2.64 | 2.12 |
| 64 bits, no checks | 0.82 | 0.50 |

So one loop makes it 1.2 to 1.6 times as fast, and leaving out checks and large sums 3 to 4 times. The second one needs exact bounds, and code that's made for them.

## What each idea brings

How much longer these queries take without it. Two runs of the same differ by up to 2%, and only effects of at least 5% are here:

| Without | |
|---|---|
| Known bounds of numbers | Q1 312%, Q51 67%, Q9 33%, 33c 9%, Q6 7% |
| Stopping at a `LIMIT`, so with all groups | Q18 640% |
| [Groups by dictionary code](20261231-dictionary-codes.md) | Q1 50% |
| Bitmaps for joins, only hash tables | Q9 22%, 17e 16%, 33c 14%, Q38 11% |
| The grouping and the window in one step | Q51 15% |
| Conditions as early as possible | Q51 17% |
| SIMD for filters and hashes | Q6 13%, Q18 8% |
| Joins by dictionary code | Q51 6%, Q38 5%, Q72 5% |
| Large regions of memory | Q17 5% |

- **Everything else makes no difference in these twelve:** eleven more rules of the optimizer, Bloom filters, page indexes, and grouping before joins. That only means that they're for other queries.
- **Filtering before other columns are read brings nothing here.** Most of these files are from DuckDB, which writes one page for each column and row group, so all of it has to be decompressed anyway. That's probably the reason, but we haven't tried other files.
- **SIMD is worth more than it looks.** Sums without groups, decoding and decompressing also use it, and there's no version without it that we could compare with.

## Where DuckDB is better

- **It keeps more threads busy in queries with many small steps.** In 33c, both engines need about the same CPU time. After five tiny tables, we read nine more, one after the other, and six of them only have one to four row groups. So 3.1 threads are busy, and 3.5 in DuckDB. In Q38, it's 3.7 and 5.2.
- **It passes filters on through a second table.** In Q72, `d_year = 1999` is about the day of a sale, and the stock has to be from the same week, which a second calendar says. DuckDB joins the two calendars first, so it knows which days of `inventory` can match, and reads 82 of its 402 row groups. We read all of them.
- **It's nearly as good at finding rows by a small, dense key.** It uses an array for that, and we a bitmap. For us, most of the time is for getting the value of the row, and not for finding it.
- **It checks the texts** of a file, as [its reader](https://github.com/duckdb/duckdb/blob/v2.0.1/extension/parquet/reader/string_column_reader.cpp) shows.

## What we could still gain

The most promising first:

1. **Busier threads in queries with many small steps.** If as many were busy as in DuckDB, the Join Order Benchmark would take 23% less time, TPC-DS 18%, and the other two 4%. That's calculated, and [an earlier trial](../workdocs/independent-parts.md#what-the-trial-has-shown) got half to two thirds of such a number. A small first step: each step of a query starts new threads, 506 in Q38 and 146 in 33c. Seven new ones take 74 µs, and seven that wait for work 7. So keeping them would save about 2.4% in both benchmarks, which is calculated from every ninth query, and 6% in Q38.
2. **Passing filters on through a second calendar,** or any small table between two large ones. With the days written by hand, Q72 takes 59 instead of 107 ms. We only know this one query, but sales and stock of the same week or month are common.
3. **Equal rows of a table only once for each statement.** Q38 groups by names of customers three times, and each time finds out which customers have the same name. That's 11.6 of 66 ms. The same goes for reading and storing `customer`, which is [known](../workdocs/similar-subqueries.md).
4. **Snappy.** Without compression, Q6, Q9 and Q21 take 46% less time, Q72 31%, and Q1 28%. So if it got 10% faster, these would by 3 to 5%. But we've [tried a lot](20261228-reading-files.md#snappy) already.
5. **When to group in a thread's own table first.** In Q17, always doing that takes 7% less time than deciding while the query runs, but in Q51, it's 7% more. So the decision could be better.

6. **Starting with the most selective joins.** 33c first stores 360,000 companies, although only 21 links between movies are left after a few joins. Written so that it starts with these links, as DuckDB does, it needs 20% fewer cycles and 9% less time (27.5 ms), although that's three parts instead of one.

**Not a reason for our lead in Q9:** the order of its joins. We know that 1.6M rows are left before we choose, so we store these, and DuckDB stores 7.5M orders. But with our order, it only gets 6% faster.

## How it was measured

- **Both engines ran each query many times in one process,** after a warm-up. So files were in memory, and DuckDB also keeps what it has read. Planning and generating code are a part of each run, but starting the program isn't.
- **All numbers are medians** of three rounds in turns. They differ by 2 to 12% on the clock, with a median of 4%. The table with all 277 queries is from a single round.
- **The CPU can only count three things at once here,** so each group of counters had a run of its own.
- **Files without compression** have the same encodings and row groups.
- **Cycles for each kind of work** are from `perf record`. DuckDB has names for its functions, and the parked commit `56e5be5e` gives `perf` the ones of our kernels. It can also leave out SIMD and bounds. All variants of the twelve queries returned the same results.
- **That's good for DuckDB.** ClickBench Q5 takes it 23 ms here, and 35 in a new process for each run, as in the older note. So the leads on both pages can't be compared.
- The scripts are in `local/experiments/why-fast`.

**Open:** why Q6 and Q21 use eight threads better than DuckDB, and how much of our time the system takes in the Join Order Benchmark, where it's 21% of all cycles. Other files, such as from Spark, can give other answers, and so can the M4.
