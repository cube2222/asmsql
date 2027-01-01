# Independent parts at the same time

For step 13 of the [action plan](../current_status.md). Designed on 2027-01-01.

**The [trial](#what-the-trial-has-shown) missed the bar,** so this stays out. What's here is for whoever comes back to it, above all the [list of what counts on a single part](#what-would-go-wrong-today).

**Goal:** parts of a statement that don't need each other run at the same time, such as the two sides of a join of subqueries, or six totals for a dashboard. The result, the errors and the plan are the same every time, and the same as if the parts ran one after the other.

**In short:**

- **By calculation, it's worth about 12% in TPC-DS with little data, and 5% with ten times as much.** That's not spread thinly: with little data, 11 of 99 queries would take at least 30% less time, and 31 at least 10%.
- **Three parts at once are enough.** They bring nearly all of it.
- **HyPer leaves it out,** because a single pipeline usually keeps all cores busy. With little data, that isn't so for us. Its other reason is the cache, which hardly matters here.
- **Today's code would read freed memory if two parts ran at once.** The [list of such spots](#what-would-go-wrong-today) is the most important part of this page.
- **Parts run at the same time, but the planner hears of them in a fixed order.** Nearly everything else follows from that.
- **In a trial, about half to two thirds of that was real,** and large groupings got slower.

## What it would bring

All parts that are possible were planned at once, but still ran one after the other. From how many threads each of them kept busy, a small program calculates how long it takes if they share the 8 cores. Nothing else was running (Graviton5, the best of 3 to 7 runs, 2027-01-01):

| | Time now | Saved | Queries that gain at least 30%, 20%, 10% |
|---|---|---|---|
| TPC-DS, scale factor 1 | 1,942 ms | 11.8% | 11, 23 and 31 of 99 |
| TPC-DS, scale factor 10 | 6,888 ms | 5.4% | 1, 5 and 18 |
| TPC-H, Join Order Benchmark | 401 and 3,662 ms | 0% | None. There's hardly ever more than one part that could run |

**Each query that gains at least 5%,** in ms:

- **Scale factor 1:** Q77 23 → 13, Q83 19 → 11, Q56 18 → 11, Q4 75 → 48, Q33 17 → 11, Q80 28 → 18, Q49 24 → 15, Q60 19 → 12, Q5 29 → 20, Q58 24 → 16, Q88 30 → 21, Q66 26 → 18, Q78 52 → 37, Q75 30 → 22, Q11 51 → 37, Q90 7 → 5, Q76 17 → 13, Q74 37 → 29, Q71 15 → 12, Q61 17 → 13, Q31 20 → 15, Q38 33 → 26, Q9 20 → 16, Q14 54 → 43, Q28 23 → 19, Q97 20 → 17, Q51 27 → 23, Q23 46 → 39, Q65 20 → 18, Q44 19 → 16, Q41 9 → 8, Q27 22 → 20
- **Scale factor 10:** Q83 33 → 20, Q60 77 → 56, Q56 72 → 52, Q33 65 → 49, Q77 48 → 38, Q58 66 → 53, Q66 38 → 31, Q41 11 → 9, Q4 214 → 174, Q49 73 → 59, Q11 141 → 118, Q80 95 → 80, Q90 12 → 10, Q5 94 → 80, Q74 109 → 93, Q31 61 → 52, Q75 124 → 110, Q38 103 → 91, Q14 220 → 200, Q61 83 → 75, Q88 129 → 118, Q76 70 → 64, Q71 55 → 51, Q78 257 → 240, Q9 125 → 118

**Three statements as for a dashboard,** over TPC-H:

| | Scale factor 1 | Scale factor 5 |
|---|---|---|
| Six totals, each a subquery in `SELECT` | 16 → 13 ms | 45 → 41 ms |
| Three numbers per month from two tables, joined by the month | 11 → 9 | 32 → 29 |
| Revenue of a year and of the one before, for each market segment | 16 → 11 | 36 → 30 |

DuckDB takes 54 to 70 ms for them at scale factor 1, and 111 to 197 at 5, both with the start of the program. So we're far ahead already, and this is about getting better, and not about catching up.

**What the calculation leaves out:** parts that run together share the cache and the memory, and there are more threads than cores. Both make it slower, and only the [trial](#what-the-trial-has-shown) could say by how much. Run one after the other, it gives the measured time to within 0.4%, and everything here is compared with that.

**How many parts at once?**

| At most | Scale factor 1 | Scale factor 10 |
|---|---|---|
| 2 | 9.4% | 4.7% |
| **3** | **11.6%** | **5.4%** |
| 4 | 11.7% | 5.4% |
| Any number | 11.8% | 5.4% |

## What others do

| | Parts of one query at the same time? | Why |
|---|---|---|
| [HyPer](https://db.in.tum.de/~leis/papers/morsels.pdf) (section 3.2) | It could, but doesn't | "The number of independent pipelines is usually much smaller than the number of cores, and the amount of work in each pipeline generally differs." And it can have worse "cache locality" |
| [Umbra](https://db.cit.tum.de/~kohn/papers/query-scheduling-sigmod21.pdf) (sections 2 and 3) | No. Each query has an ordered list of pipelines, and only one is active | It keeps the scheduler simple, because priorities belong to queries |
| [DuckDB](https://github.com/duckdb/duckdb/blob/v2.0.1/src/parallel/meta_pipeline.cpp) | Yes. Everything that's ready goes into one queue for all threads | But if both could [keep all threads busy](https://github.com/duckdb/duckdb/blob/v2.0.1/src/execution/physical_operator.cpp) on their own, one waits for the other. That goes by estimated rows: one thread for every 245,760 |
| DataFusion | Yes, for [scalar subqueries](https://github.com/apache/datafusion/blob/main/datafusion/physical-plan/src/scalar_subquery.rs) and the inputs of a `UNION` | We found no rule against it in these two places |

**Do HyPer's reasons hold for us?**

- **"Few pipelines, with different amounts of work"** is a reason against using *only* this kind of parallelism. HyPer expects that a single pipeline keeps all cores busy anyway. With little data, it doesn't: in TPC-DS at scale factor 1, only 36 of 309 parts keep all 8 threads busy for at least half of their time, and 61% of the whole time has at most one busy thread. At scale factor 10, it's 146 of 312 parts and 26%. So with more data, HyPer's reason gets better, and our gain smaller.
- **The cache** costs parts that run together 3 to 3.5% more CPU time, as [the trial](#what-the-trial-has-shown) shows.

**DuckDB's rule seemed to be too strict for us.** In the calculation, it brings 3.6% at scale factor 10, and sharing equally 5.4. Large parts also have phases with a single thread, which another one can fill.

## Where we go further

- **Everything is the same each time.** In the others, which pipeline is done first depends on the moment. Our planner changes the plan with each result, so that would mean other plans, other part numbers and other errors from one run to the next. Because it hears of results in a fixed order, there's only one way.
- **That order is also the best test there is:** the same parts, one after the other, have to give exactly the same plans and results.
- **We know more when a part starts:** how many rows its inputs really have, and how many the footers leave.
- **Tables of a join can use the same idea later,** and they [gain even more](#tables-of-a-join) in the Join Order Benchmark.

## What would go wrong today

Found by reading everything that several threads can change, and who uses it. `groups.rs` and `program.rs` are being changed for `--spill`, so this says what each spot does.

### Reads freed memory

1. **Texts that threads leave to the query.** `string_agg` and `array_agg` put pieces of texts into memory of their threads. When these are done, they leave it in a list that belongs to the whole query (`QueryMemory::left`). At its end, a grouping takes *everything* from that list, whoever it's from, also if it has no texts itself. If it doesn't need it, it's freed right away. With two parts, a small `GROUP BY` would free the pieces of a `string_agg` that's about to put them together. **Each part needs a list of its own.**
   - Tests wouldn't notice it by themselves: other freed texts are overwritten in debug builds, but these aren't. That has to change first.
   - What nobody has taken at the end of a part has to go on to the query, as today. Something could still point to it.

This is the only one that we found. What else could have been one is under [fine as it is](#fine-as-it-is).

### Crashes

2. **Deep expressions.** Planning and building pipelines need up to 16 KB of the stack for each level, and get a larger stack for that (`with_levels`). A new thread wouldn't have it. **Each thread for a part needs the same.**
3. **Results that grow.** Rounds of a recursion add rows to a result, and expect that nobody else has it. **A recursion runs alone.**

### A query fails or takes too much memory, although it didn't before

4. **What a round gives back.** With tables on disk, each round of a join looks at how much memory was taken for buffers since it began, and gives that back. The number is about the whole query. So it would also give back what another part has, and that one gives it back once more. Then the count falls below 0, which looks like an enormous number, and the query fails.
5. **The reserve for writing to disk,** and who's asked whether the query was cancelled while waiting for memory. Each part that can write to disk sets both for the whole query, and its end takes both away, also from another part that's still writing. Without the reserve, that one can fail just when it wants to free memory.
6. **"Half of what's left is for me."** How many threads read, how large partitions are, and how much is loaded again from disk go by what's free at that moment. Two parts would both take the same half.
7. **Data that was read but not processed yet** has a limit of its own for each scan, outside the limit of the query. Three scans would take three times as much. **They need to share it.**
8. **Results of parts that run** don't count yet when it's decided which stored results go to disk.
9. **The limit itself.** Three parts need more than one: in Q4 at scale factor 10, 597 instead of 199 MB. A query that fits today must not fail because of that.
10. **Files that are found while a query runs** can only be read once, and for that, it has to be certain that nothing else reads them. **Such a statement runs its parts one by one.**

### Says something wrong

11. **Which error a user sees.** The first one that happens would win. If it's about a part that the first one makes unnecessary, there shouldn't be any.
12. **Why there's too little memory.** If a joined table can't go to disk, its name is kept for the error, and so is the first problem of the disk. With two parts, both could be about something else.
13. **The record** of `--record` and `EXPLAIN ANALYZE` would mix the lines of both parts.
14. **The most memory that a query has needed,** which also decides how much the process keeps, has to count everything together.

### Fine as it is

- **Columns that a result doesn't have.** If the planner changed a query that's running, readers could ask for columns that it never made, and read memory that isn't there. But no rule is applied to a query that runs (`is_fixed`), a new program only starts once nothing runs, and a debug check compares what's read with what's there.
- **Stored results:** whoever reads one has a share of it, so it stays, even if the planner doesn't need it anymore.
- **Giving pages of files back:** if another part still reads them, they're mapped again. That's only slower. And the planner counts running parts as well when it says whether a table is read again.
- **Files on disk:** each grouping, sort and join has a file of its own. The one for stored results is shared, and behind a lock.
- **Kernels, buffers for columns, decompressors:** behind a lock, or one for each thread.
- **PostgreSQL:** connections are shared and counted for all scans of a statement, so a second scan may have to wait for one.
- **Hashes of groups and joins** go by the number of a part, which stays the same because of the fixed order.
- **Counters for the whole process,** such as compiled kernels, are only for information.

## How it works

```
planner ── up to 3 parts ──→ one thread for each, which uses as many as it likes
   ↑                                   │
   └── finished, in the order in which they were handed out ──┘
```

### A part has three steps

1. **Start,** in the thread of the planner: choose how it runs, get its tables, its own memory, its own way to cancel it, and its own record.
2. **Run,** in any thread. It only reads what belongs to the statement.
3. **Finish,** in the thread of the planner: store the result, and tell the planner.

Today, `run_part` does all three. If only one part is possible, it runs in the thread of the planner as today. So nothing changes for queries that never have a second one, such as 65 of 99 in TPC-DS.

**In a fixed order:** if the second part is done before the first one, its result waits. That costs 0.4 to 0.8% of the time in the calculation, and is included in all numbers for TPC-DS above.

### Which parts

The planner hands out everything that's possible, in the order of today. A part doesn't start next to others if:

- **three are running,**
- **more than half of the query's memory is in use,**
- **it's about something that has to be alone:** recursions, and files that are still being found,
- **a running one could filter it, and it's large.** The planner knows for each pair of subqueries whether the result of one can [leave out rows of the other](../architecture/optimizer.md). Today, the smaller one runs first for that reason. Planning everything early hardly cost anything in TPC-DS: 2,114 instead of 2,109 ms, and 7,124 instead of 7,184 with more data. But a dimension with 10 rows that filters 100M others is worth waiting for. From which size on, the trial has to show.

### Threads

**Each part uses as many as today, and the operating system shares the cores between them.** In the calculation, that's slightly better than giving the first part all that it wants and the others only the rest: 11.8 and 11.5%, and 5.4 and 5.2% with more data. It's also what we do already when several small tables of a join are stored at once. So there are up to 24 threads for 8 cores, for a short time.

**If that turns out to cost too much,** the next step is a number of seats for the whole statement: threads that have nothing to do already end, and can be started again by others (`run_sharing`). Parts would then start a thread only if there's a seat. A single queue for the morsels of all parts would be more work, because each part has a state of its own for each thread.

### Memory

**One limit, but an account for each part.** `QueryMemory` already keeps what's in use apart from the rest. An account for a part shares that number and has everything else for itself: texts that were left, buffers, the reserve for writing, the name of a table that's too large, and how to cancel. That solves 1, 4, 5 and 12.

**If a part fails for lack of memory while others run,** it isn't an error yet. All others are stopped, and from then on, the parts of this statement run one by one, starting with the first one that isn't finished. Parts that are finished, but wait for their turn, keep their results. If there's still too little memory, these are dropped and run again when it's their turn, because one after the other, they wouldn't have been there yet. So everything that works today still works. It costs the time of what was stopped, and that's rare, because nothing starts next to others once half of the memory is in use.

**With `--spill`,** all parts see together how much is in use, and write something once that's too much. That may be more than if they ran alone, but never fails for that reason. If there's anything to win by dividing it better, as [DuckDB does for its joins](https://www.vldb.org/pvldb/vol18/p2748-kuiper.pdf), that comes later.

### Errors, `LIMIT` and cancelling

- **An error counts when it's its part's turn.** If the third part fails, the planner only hears of that after the first two are finished. If it isn't needed anymore by then, nobody ever does. So it's always the same error, and the same as today.
- **If an earlier part fails, or is the last one needed,** all later ones are stopped.
- **After each finished part, the planner says which running ones are still needed.** The others are stopped. For example, if one side of a join has no rows, the other one doesn't matter. Today, it wouldn't even have started, so stopping it only saves work.
- **Ctrl-C** stops all of them, because what stops a part also listens to what stops the query. That exists already.
- **A `LIMIT`** is about a single part, so nothing changes.

**What a user can notice:** it's faster, it may need more memory below the limit, and `EXPLAIN ANALYZE` shows parts that overlap. Nothing else.

## Tables of a join

These numbers are calculated in the same way as those for parts. There, a trial reached 45 to 66% of them.

Within a part, small tables are stored at the same time already, and larger ones one after the other. If each one started as soon as those that it looks into are there, it would save:

| | Together | Most |
|---|---|---|
| Join Order Benchmark | 8.1%, and at least 10% in 40 of 113 queries | 11a to 11d 33 to 39%, 33a 20%, 24b 20% |
| TPC-DS, scale factor 1 and 10 | 1.3 and 1.0% | Q35 13%, Q83 13%; Q15 16% |
| TPC-H | 0.6% | Q8 8% |

**That's an upper limit.** Which table is next is decided again after each one, from how many rows it really had. Starting a second one early means to decide that without knowing it.

**It comes after the parts, as a step of its own.** It needs the same account for memory and the same order, but it's a change of the join's own rule.

## What the trial has shown

It's a parked commit, `dd215d18`. The same program ran one part at a time, and up to three, in turns and with nothing else running. Of two measurements at scale factor 1, the second one counts, because the first was exactly at the bar. That was decided before it ran.

| | Scale factor 1 | Scale factor 10 | The bar |
|---|---|---|---|
| Time saved in TPC-DS | 7.8% of the calculated 11.8% | 2.4% of 5.4% (2.8% in another run) | Two thirds. **Missed**, with 66 and 45% |
| CPU time | +2.1% | +1.0% | At most +3%. Met |
| Queries over 5% slower | None for certain | Q61 in all three runs, by 6 to 9% | None. **Missed** |
| Three large groupings with `UNION ALL` | 50 and 50 ms | 208 → 276 ms, at scale factor 5 | The same |

- **It does work where parts can overlap:** in 34 of 99 queries of TPC-DS, 17% less time at scale factor 1, and 5% at 10. Q83 takes 10 ms instead of 18, and Q77 16 instead of 24.
- **Queries with a single part** aren't slower: 0.3% at scale factor 1, and -0.5% at 10.

**Why it's less than calculated:**

- **It isn't the cache.** The same parts need 3.5 and 3.0% more CPU time next to others, in TPC-DS at scale factors 1 and 10. So HyPer's second reason hardly matters here.
- **Large groupings need fresh memory.** One after the other, each uses the memory of the one before. Together, the kernel has to provide and clear twice as much: 450 instead of 70 ms of CPU, with nine times as many page faults. The rest of the program only needs 3% more. So DuckDB's rule, that two large parts wait for each other, is right for us as well, for another reason.
- **Planned early, parts can't filter each other.** Three large groupings that are joined take 636 ms of CPU today, and 1,046 if they're planned at once, also if they still run one after the other. That's what the rule about waiting is for, and the trial doesn't have it.
- **Most of what's missing isn't explained.** At scale factor 10, about 190 ms are missing, and the additional CPU time is only worth about 50 on 8 cores. Interrupted threads were our guess, but with much shorter time slices for the process, it was the same. So seats for threads wouldn't bring much, as far as we can tell.

**What could be tried,** if somebody comes back to it: both rules about waiting. They only prevent losses, so they don't get it over the bar by themselves.

## The trial, as it was planned

**The question:** is the calculated gain real, or do shared caches and too many threads eat it up?

**The fewest lines,** about 60, as a parked commit: accounts for memory, `run_part` in three steps, and the loop with up to three threads. `TOGETHER=1` or `3` chooses, so it's the same program. Left out: everything about errors, too little memory, and `--spill`. It's only for measuring, and only with queries that work.

**What we measure,** with both settings in turns and nothing else running:

1. **TPC-DS at scale factors 1 and 10:** clock, CPU time and memory for each query, next to what was calculated for it.
2. **The three dashboards,** also against DuckDB.
3. **TPC-H and the Join Order Benchmark:** no difference.
4. **The same with 32 cores,** once the large machine runs. More cores mean more idle ones, so the gain should be larger there.

**It's worth building if** at least two thirds of the calculated gain is there, so about 8% at scale factor 1 and 3.5% at 10, if the whole CPU time doesn't grow by more than 3%, and if no query gets more than 5% slower. If the CPU time grows more, we try seats for threads before giving up.

## Steps, if the trial works

1. **Plan early, run one after the other.** An option for tests, and no threads yet. All random tests run with it, and find mistakes of the planner on their own. Debug builds also overwrite texts that were left.
2. **Accounts for memory,** and a shared limit for data that was read. Nothing else changes.
3. **Up to three parts at once,** with the order, errors, stopping what isn't needed, and starting again one by one if there's too little memory.
4. **Tests:** all whole queries with three parts at once, compared with one at a time. An option delays parts, so that each of them is the last one in some run. And again with little memory, and with everything on disk.
5. **When a part should wait** because another one could filter it.
6. **Tables of a join.**

## Open

- **Is the limit of half the memory right?** It's a guess.
- **Should statements that are independent run at once, too?** Such as two `CREATE TABLE` in one call. That's left out.
- **Reading a table once for several parts** is still worth something, because two parts at once decompress the same pages twice. But it's [worth less](../research/20261230-where-the-time-goes.md#what-we-suggest) than before.
