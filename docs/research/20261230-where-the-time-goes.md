# Where the time goes

Sixteen queries in DuckDB, DataFusion and ours, and how often our threads have nothing to do. Measured on 2026-12-30, on a Graviton5 with 8 cores and nothing else running, with DuckDB 2.0.1 and DataFusion 56.0.0. Everything is at scale factor 1, unless it says something else. Why each part is faster, and which of our ideas bring it, is in [what makes us fast](20270102-what-makes-us-fast.md).

## In short

- **We lead because each row takes us less time,** not because we use more cores. Our lead in CPU time is about as large as on the clock, or larger: in TPC-DS and the Join Order Benchmark, [threads cost us a part of it](20270102-what-makes-us-fast.md#in-short). Reading takes 0.3 to 0.6 times the CPU time of the others, and grouping about as little. Only some of that is less work, and the rest is waiting less.
- **Our largest leads come from work that we leave out,** such as pairs of rows that only get counted, or groups behind a `LIMIT`.
- **With little data, half of our time has at most one busy thread.** On average, 4 of 8 are busy in TPC-H and the Join Order Benchmark, and 2.8 in TPC-DS.
- **Two simple things take 14 to 19% of the time on the clock:** closing the files, and a list of other names for functions that each new process parses. With five to ten times as much data, it's still 11 to 15%.
- **Running independent parts of a statement at the same time** would save about 12% in TPC-DS, 6% at scale factor 10, and nothing in TPC-H and the Join Order Benchmark.

## Three engines, sixteen queries

The clock in ms, without starting the program, and the CPU time in brackets:

| Query | DuckDB | DataFusion | Ours |
|---|---|---|---|
| Sessions in each minute | 1,084 (7,181) | 22,689 (155,979) | 35 (204) |
| ClickBench Q5, `count(DISTINCT UserID)` | 35 (181) | 35 (180) | 14 (74) |
| ClickBench Q18, groups with a `LIMIT` | 90 (500) | 92 (485) | 6 (19) |
| ClickBench Q21, `LIKE '%google%'` | 151 (813) | 112 (554) | 41 (244) |
| TPC-H Q1 | 40 (204) | 54 (287) | 18 (87) |
| TPC-H Q5 | 45 (196) | 49 (203) | 30 (103) |
| TPC-H Q21 | 64 (291) | 74 (416) | 33 (158) |
| TPC-DS Q38 | 32 (118) | 36 (101) | 34 (87) |
| TPC-DS Q59 | 35 (152) | 61 (261) | 21 (76) |
| TPC-DS Q72 | 54 (133) | 485 (3,583) | 37 (138) |
| Join Order Benchmark 2c | 26 (78) | 14 (32) | 10 (19) |
| Join Order Benchmark 17e | 112 (668) | 3,107 (14,238) | 45 (200) |
| SQLStorm `tpcds/34955` | 63 (287) | Fails | 18 (32) |
| SQLStorm `tpch/30216` | 39 (150) | 471 (3,187) | 55 (263) |
| SQLStorm `tpch/34176` | 51 (163) | 48 (107) | 64 (192), or 37 without printing |
| SQLStorm `job/34468` | 281 (1,839) | 221 (1,310) | 111 (591) |

Ours also prints the result, and the others hardly do. That only matters for `tpch/34176`, with 88,720 rows. The first query is in `local/experiments/asof/queries.sql`, and those of SQLStorm are from its open part. DataFusion doesn't know `FETCH FIRST`, so it got `tpch/30216` with a `LIMIT`.

### Why we're faster

- **Reading.** CPU time in ms for reading and filtering the tables, as each engine counts it:

  | | DuckDB | DataFusion | Ours |
  |---|---|---|---|
  | ClickBench Q21 | 720 | 521 | 230 |
  | TPC-H Q1 | 116 | 107 | 54 |
  | TPC-H Q5 | 144 | 112 | 63 |
  | TPC-H Q21 | 221 | 195 | 96 |

  Of ours, 40 to 80% is Snappy. In ClickBench Q21, DuckDB also [checks that texts are valid UTF-8](20270102-what-makes-us-fast.md#the-twelve-queries), and we don't.
- **Grouping.** In TPC-H Q1, it takes 28 ms, and 73 and 139 in the others. In ClickBench Q5, it's 55, 144 and 134.
- **No pairs of rows.** For the sessions, DuckDB makes 50M pairs with its join for inequalities, which takes 6.5 s of CPU time. DataFusion compares each session with each minute. We only [add and subtract at both ends](20261228-joins-and-subqueries.md) of a session.
- **No groups that nobody needs.** ClickBench Q18 wants any 10 groups. We stop after 15 of 28 row groups, and only make those 10. The others make all 2.3M.
- **Orders of joins.** In 17e, DataFusion makes 916M rows in between, because the filter for a single keyword only comes after these joins. In Q72, its joins take 3.4 s of CPU time.
- **Subqueries.** In `tpcds/34955`, a `LIMIT 1` depends on the state around it. DuckDB numbers 696,430 rows with a window for that. We make one group for each state, so the first row is enough.

### Where we aren't, and why

- **`tpch/30216`: a condition runs too late.** `WHERE s.s_comment LIKE '%urgent%' OR n.n_comment IS NULL` is about `supplier` and a table with a `LEFT JOIN`. No supplier passes it. DuckDB joins these two first, so nothing is left for the other tables, and half of its CPU time goes into storing `orders`, which nobody needs then. We only check the condition at the end, after 6M rows went through all joins, and so does DataFusion. In a shorter version of the query with an inner join in place of the `LEFT JOIN`, we check it while `supplier` is stored, and are done after 2 ms instead of 69.
- **`tpch/34176`: too many groups.** It joins 150,000 customers with the sums of 1.5M orders, by keys that have nothing to do with each other. DuckDB passes the keys of the customers on, so it only reads 180,224 of 6M rows. We do the same if the other table [has a filter](../architecture/optimizer.md), but here it has none. Without a filter, nearly all keys usually have a match, so it's a rare loss.
- **TPC-DS Q38: one part after the other.** It has three groupings of the same shape, which each read and store `customer` and `date_dim` again. Each takes 7 to 9 ms. Our CPU time is the lowest of all three, but 21 of 33 ms have only one busy thread. The first one filters the other two, so running these two at the same time would save about 7 ms.
- **TPC-H Q5: half of the time with one thread.** 6.5 of 28 ms are for samples of tables, which say what the joins should start with. 5.6 are for opening and closing files, and parsing.
- **`job/34468`: groupings that hardly make anything smaller.** The first one has 3,288,384 groups for 3,289,924 rows, and the second one still 987,524. We need half as long as DataFusion, but 220 of 591 ms of our CPU time are for merging the groups of all threads.

## How many threads are busy

How long that many of the 8 threads were busy, as a share of the time on the clock, for whole benchmarks. "One" also has the few moments without any:

| | One | 2 to 7 | All 8 | On average |
|---|---|---|---|---|
| TPC-H | 45% | 21% | 33% | 4.1 |
| TPC-H, scale factor 5 | 24% | 12% | 64% | 6.0 |
| TPC-DS | 62% | 21% | 17% | 2.8 |
| TPC-DS, scale factor 10 | 30% | 13% | 57% | 5.4 |
| Join Order Benchmark | 41% | 30% | 28% | 4.0 |

What that one thread does, as a share of the whole time:

| | TPC-H | Scale factor 5 | TPC-DS | Scale factor 10 | Join Order Benchmark |
|---|---|---|---|---|---|
| Closing files | 8.7% | 11.5% | 3.6% | 7.8% | 12.2% |
| Parsing the statement | 9.4% | 3.0% | 10.2% | 2.8% | 6.3% |
| Opening files | 1.7% | 0.6% | 2.3% | 0.7% | 1.5% |
| Samples of tables | 3.2% | 1.6% | 2.3% | 1.4% | 6.2% |
| Planning, preparing each part, and generating code | 8.4% | 3.0% | 19.6% | 5.7% | 2.8% |
| Storing the result of a part | - | - | 2.3% | 2.2% | - |
| Everything else | 14% | 5% | 22% | 9% | 12% |

"Everything else" is mostly small tables that only have one row group, starting and ending each step, and the last thread that's still busy.

### Closing files

Files are mapped into memory. At the end, the thread that asked for the result unmaps them, which takes 20 to 30 µs for each MB that was read: 8.5 of 45 ms in 17e. A comment in `run_statement` says that it happens in the background, but the list of opened files still has them, so it's the last one that lets go.

In the background, it would still hold up the end of the process. **If each thread gives back its own pages** (`MADV_DONTNEED`) once it's done with them, the kernel does that on all cores. A small C program that goes through a file with 233 MB, best of 8:

| | 1 thread | 8 threads | CPU time with 8 |
|---|---|---|---|
| Unmapped at the end, as now | 17.5 ms | 6.6 ms | 20 ms |
| **Each thread gives back its pages** | 16.2 ms | **3.0 ms** | 22 ms |
| The same, but also maps 1 MB at once (`MADV_POPULATE_READ`) | 16.8 ms | 3.8 ms | 28 ms |
| Read into a buffer instead | 27.6 ms | 4.6 ms | 35 ms |

The last row also says that mapping is still the better choice here, as we [found before](20261228-reading-files.md#local-files-mapped-or-read).

### Parsing the statement

Other names for functions, such as `nvl`, are written as SQL in `front_end/other_names.rs`. The first function in a statement parses all of them, to find out whether it's one of these. That takes 1.6 ms, once for each process: `SELECT sum(x)` spends 1.8 ms in the front end, and `SELECT x` 0.2. A long-running program doesn't notice.

### Independent parts at the same time

The planner can hand out several parts at once, but `run_program` only runs one. We let it hand out all that were possible, noted when each became possible and how many threads it kept busy, and calculated what would happen if they shared the 8 cores:

| | Saved in total | On average | Most |
|---|---|---|---|
| TPC-H, both scale factors | 0% | 0% | - |
| TPC-DS | 11.8% | 9.3% | Q77 (11.6 of 25 ms), Q83, Q78 (24 of 64 ms), Q4 (27 of 78 ms) |
| TPC-DS, scale factor 10 | 5.6% | 4.7% | Q83 (13 of 32 ms), Q66 (10 of 41 ms), Q56 (20 of 84 ms), Q60 (21 of 95 ms) |
| Join Order Benchmark | 0% | 0% | - |

- **Many queries only have one part,** because joins, filters and one grouping are a single one: all of the Join Order Benchmark, 15 of 22 in TPC-H, and 34 of 99 in TPC-DS. In the other seven of TPC-H, each part needs the one before. In TPC-DS, 33 queries would get at least 5% faster.
- **It's an estimate.** Parts that share the cache and the memory are slower than on their own, which isn't in there. And parts that run early can't be planned with the exact results of others. That seems to cost little: handing out all of them early, but still running one after the other, took 1% longer in TPC-DS, at both scale factors.
- **They also need more memory,** because several results exist at once.
- **Measured again on 2027-01-01,** after several changes that made other things faster: 11.8% in TPC-DS, and 5.4% at scale factor 10. Storing tables of a join at the same time could save 8% in the Join Order Benchmark by now.
- **A trial only got about half to two thirds of that:** 7.8% in TPC-DS, and 2.4% at scale factor 10. So we left it out. It isn't the cache, because the same parts need only 3 to 3.5% more CPU time next to others. Large groupings at the same time get slower, because they can't use each other's memory again. All of it is in the [design](../workdocs/independent-parts.md#what-the-trial-has-shown).

### More tables of a join at the same time

Within a join, small tables that don't need each other are [stored at the same time](../architecture/joins-and-subqueries.md) already, and larger ones one after the other. If all of them ran as soon as the tables that they look into are there, it would save 1.1% in TPC-H, 1.9% in TPC-DS and 6.2% in the Join Order Benchmark, where 11a to 11d save a third. But the order also comes from what the earlier tables turned out to have, so some of that can't be had.

## What we suggest

In the order of how much it would help, compared with the work. The first two and the sixth are done since 2026-12-31, and all numbers above are from before that:

1. **Give pages back in all threads.** Done, which made whole benchmarks [1 to 8% faster](20261228-reading-files.md#who-unmaps-a-file), and queries that read much of large files up to 15%.
2. **Only parse the other name that a statement uses.** Done, and it's 9% in TPC-H and 8% in TPC-DS. There were more lists like that: the first `lower` or `upper` in a process took 9 ms, to find out which characters have another case.
3. **Independent parts at the same time.** Tried, and left out: 7.8% in TPC-DS, and 2.4% with ten times as much data. We had calculated 12%. It's the largest piece of work here, because memory, errors and cancelling have to work for several parts. It would also help for statements with many small subqueries, as people write them for dashboards.
4. **Samples with several threads, or while the first tables are stored.** 1 to 6%.
5. **Larger tables of a join at the same time.** 1 to 6%, and up to a third. The same scheduler as for parts could do both.
6. **Conditions about a table with a `LEFT JOIN` as soon as all of their tables are there.** Done: `tpch/30216` stops after 3 ms, before it reads any of the large tables. It's rare in benchmarks, but `LEFT JOIN blocked b ... WHERE b.id IS NULL OR b.until < o.day` is an ordinary thing to write, and it can be the difference between everything and nothing.
7. **Reading a table once for several parts.** In Q38, that's about 4 of 33 ms. Measured for all queries on 2027-01-01, merging similar subqueries would save 2.4% of TPC-DS, and 4.1% at scale factor 10. That's too little for now, although single queries would be 3 to 5 times as fast. All of it is in the [design](../workdocs/similar-subqueries.md).

With more data, reading takes over: at scale factor 5, 56% of the CPU time in TPC-H is Snappy.

## How it was measured

- **DuckDB and DataFusion** say themselves how much time each operator takes: `enable_profiling` with `profiling_mode = 'detailed'`, and `EXPLAIN ANALYZE`. The times on the clock are from separate runs without that.
- **Ours had counters in the code** that note when each thread starts and ends something, with the clock of the processor. They aren't in `main`. The profile is of the fastest of 5 runs, and for scale factors 5 and 10 of 3.
- **Each run is a new process.** So generating code is a part of it, and so is opening the files, which were in the page cache.
