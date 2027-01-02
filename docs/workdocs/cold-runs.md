# Cold runs

**Goal:** be at least as fast as DuckDB and ClickHouse if no file is in memory yet, as in [ClickBench by its own rules](../clickbench.md). In total, we take 6 to 12% longer there, and we're slower than the fastest engine in nearly all queries. All our other benchmarks only measure with files in memory.

It matters in practice as well: the first query after a start, in a new container, or about files that nobody has read for a while.

## What we know

Measured on 2027-01-02, on a Graviton5 with 8 cores and a disk with about 125 MB/s, with 10 of the 100 files. Other jobs were running. The scripts are in `local/experiments/cold-runs`.

- **If only the data isn't in memory, we're faster than DuckDB** in 13 of 15 queries, and read as much. Q6 is slower, and so is Q24.
- **Two things explain nearly the whole gap** on the machine with 16 cores: of the 11.0 s behind DuckDB, 3.0 are Q24, and 42 times 170 ms for loading our own program are 7.1. That's calculated, not measured.

## Loading the program

`SELECT 1` calls 1,360 functions with 1.3 MB, and a query of ClickBench 2,500 to 3,500 with 2 to 3 MB. They're spread over 35 MB of code: of its 273 blocks with 128 KB, which is what Linux reads at once, `SELECT 1` needs 190. So it waits 237 times, and reads 25.5 MB. Relocations are 1.3 MB of that, and what they change is 1.1 MB.

| | `SELECT 1`, cold | | |
|---|---|---|---|
| Today | 227 ms | 237 page faults | 25.5 MB |
| With the functions of `SELECT 1` and ClickBench next to each other | 46 ms | 32 | 5.8 MB |
| And with packed relocations | 35 ms | 25 | 4.3 MB |
| **The same with functions of more queries** | 36 ms | 29 | 4.8 MB |

**Ways out:**

- **Asking the system for everything at the start:** 35 MB take 280 ms here, and 140 with the disk of ClickBench. That's no gain.
- **A smaller program:** even with half of the code, most blocks would have something that's needed.
- **The functions that queries need next to each other.** That needs a list of them for the linker. [Chrome does the same](https://chromium.googlesource.com/chromium/src/+/main/docs/orderfile.md).

**The list** is made by a script that runs typical queries, and notes which functions they call. It's only a hint: what isn't in it is read later, as today. Names of functions change from build to build, because they have hashes of crates in them. So the list has names without these. Of the functions in it, 6% were gone after a day with very many changes, and they only cost a page fault each.

## `ORDER BY` with `LIMIT`

What each engine reads for Q24, from 10 files with 1,408 MB. `URL` has 248 MB of that, and `EventTime` 42:

| | Time | All columns | Only `EventTime` and `URL` |
|---|---|---|---|
| ClickHouse 27.1 | 2.2 s | 261 MB | 136 MB |
| DuckDB 2.0.1 | 5.8 s | 691 MB | 292 MB |
| We | 8.1 s | 800 to 950 MB | 219 MB |

**ClickHouse does two things,** which can be turned off one by one (`system.settings`):

- **All other columns are only read for the ten rows** (`query_plan_optimize_lazy_materialization_for_file`). Without that, it reads 479 MB.
- **`EventTime` is read first,** and `URL` only where a row comes before the worst of the best ten so far (`use_top_k_dynamic_filtering`). Without that, it's 417 MB, and without both 1,321. These files have no page index, so it goes from one page header to the next to find out where pages are.

**What we do today:** row groups come in the order of their smallest `EventTime`, and those that can't beat the bound are left out. But all columns of a row group are fetched at once.

**What we'll do:**

1. **Two parts,** as for the best row of each group: the first one finds the places of the ten rows, and only reads what the filter and the order need. The second one reads everything else there. That's a rule of the optimizer, so it also works for Vortex and on S3. It's only worth it if the other columns are large enough.
2. **The key first,** for Parquet files that aren't in memory and have no index for it. The reader makes an index of its own from the key: the smallest value of each 2,048 rows. From there on, everything is as with an index from the file.
3. **Headers of pages say where these are,** if there's no index for that either. Dictionaries are only fetched if one of the needed pages has codes.
4. **A slow start:** as long as there's no bound, only twice as many row groups are on their way as are done. Otherwise, the first ones would be read as a whole, because nothing is known yet.

**Where we go further:** ClickHouse reads `EventTime` of all row groups that it can't rule out at the start, in the order of the files. We start with the best ones, so many of the others aren't needed at all. And it only skips dictionaries together with their columns.

## Steps

1. The list of functions, and linking with it
2. Two parts for `ORDER BY` with `LIMIT`
3. The key first, and headers of pages
4. Whether the disk has enough to do all the time
