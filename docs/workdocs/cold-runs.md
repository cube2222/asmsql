# Cold runs

**Goal:** be at least as fast as DuckDB and ClickHouse if no file is in memory yet, as in [ClickBench by its own rules](../clickbench.md). In total, we take 6 to 12% longer there, and we're slower than the fastest engine in nearly all queries. All our other benchmarks only measure with files in memory.

It matters in practice as well: the first query after a start, in a new container, or about files that nobody has read for a while.

## What we know

Measured on 2027-01-02, on a Graviton5 with 8 cores and a disk with about 125 MB/s, with 10 of the 100 files. Two other jobs were running. The scripts are in `local/experiments/cold-runs`.

- **Loading our program takes about 250 ms.** It's read in about 240 pieces of 128 KB, one after the other, because each page is only read once the code gets there. That's 25 to 30 MB, for 36 MB of code.
- **Its debug information isn't the reason.** Without it, the file has 68 instead of 433 MB, and it takes exactly as long.
- **DuckDB needs about as long for that,** but ClickBench starts the time of DuckDB later, when its views are made and most of its code is loaded. Our time starts right away. ClickHouse is a server that's already running.
- **If only the data isn't in memory, we're faster** in 13 of 15 queries, and read as much as DuckDB. Q6 is slower, and so is Q24.
- **Q24 reads too much:** `SELECT * ... WHERE URL LIKE '%google%' ORDER BY EventTime LIMIT 10` reads 807 MB, and DuckDB 690. In the full benchmark, it takes us 8.2 s, DuckDB 5.2 and ClickHouse 2.0. That's faster than reading all of `URL`, which takes 10 s (Q21). So ClickHouse must leave out most of it.
- **These two explain nearly the whole gap** on the machine with 16 cores: of the 11.0 s behind DuckDB, 3.0 are Q24, and 42 times 170 ms are 7.1. That's calculated, not measured.

## Open questions

- Which parts of the program does a simple query need, and why are they all over the file?
- What does ClickHouse do in Q24, and how much would that bring for us, also on S3?
- Does the disk have enough to do all the time, from the first moment on? Are the ends of all files read at the same time?
