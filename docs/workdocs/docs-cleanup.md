# Cleanup of the documents

**Goal:** few documents that are up to date and short. The rules, the status and the decisions are done since 2026-12-28.

**What's left,** in two steps, so that agents don't edit the same files (agreed with Kuba on 2026-12-28):

1. **Architecture pages:** done, all five of them.
2. **Empty [docs/old](../old),** once all pages are done. Each old note has exactly one agent, which compares it with the finished pages. Findings that are useful elsewhere go to a new file in `research`, with their sources. Loose ideas go to the main agent, for [ideas.md](../ideas.md). Then the note is deleted.

## How to write a page

The sample is the page on [joins and subqueries](../architecture/joins-and-subqueries.md), whose form Kuba agreed to.

**Write it from the code, and not from the old notes.** They say what we intended while building, and a good part of that has changed since.

1. Read the code first, as it is now, and follow a query all the way through this part.
2. Then read the old notes on the topic, only for the reasons behind what's in the code, and for what was tried and dropped. Check in the code whether it's still true.
3. At the end, check each statement on the page against the code once more, and remove what can't be confirmed.

`sqlasm --record "<query>"` prints what the optimizer decides, and `--timing` how many kernels were generated. `/home/ubuntu/sql-asm-compiler/target/release/sqlasm` is a finished build, and TPC-H's tables are in `local/data/tpch/tables/`. Nothing has to be built or tested.

**Its sections,** in this order, with other names where they fit better:

- **The main idea,** in a few sentences, and what's different from other engines.
- **How it runs,** step by step, with one small example that goes through all of it.
- **What's decided while the query runs,** and from what.
- **What's compiled at runtime.** (Kuba asked for this) Which kernels and pipelines are generated, and what each one is specialized for, such as types, bit widths, constants or the shape of a row. When that happens: before the query starts, between two parts, or when a thread first meets something new. Whether the code is cached, and who shares it. And what's plain Rust instead, if that's surprising.
- **What must never break:** assumptions that other parts rely on, where a mistake would silently give wrong results.
- **What it can't do well,** if that matters to somebody who changes it.
- **Where things are,** only as files and folders.

**The form:**

- About 1,000 words, and at most 1,400. It's better to leave out a detail than to explain it halfway.
- Simple, natural English, with short sentences. The reader is good at programming, but hasn't seen this code. Explain a term of ours when it first comes up.
- It describes the present: no history, no dates, no plans, no ideas, and nothing about who built something.
- Few numbers, only where they explain a choice, and with a link to where they come from.
- Names of functions and types only where somebody would search for them, because they change often.
- Link to [clarifications.md](../clarifications.md) for decisions, and to other pages for their topics, instead of repeating them. No links to `docs/old`, because it will be gone.

**Sources for the architecture pages:** the old status described the first three slices, how a morsel is processed, how nulls work, and known limits. It's still in the history: `jj file show -r 014ea129 current_status.md`. The log is there as well: `jj file show -r 014ea129 log.md`.

## What to keep from the old notes

Collected by the agents that wrote the pages. Each one listed what isn't on its page, but could be worth keeping.

**From the page on joins and subqueries:**

- **`20261224-joins-plan.md`:** how good our orders are compared with the best ones, with the check for overfitting. Samples compared with DuckDB's estimates. The time per lookup for each kind of table. What was tried and dropped: partitioned joins, several lookups in one kernel, filters by other keys. "What papers support, and what's our own", and "Why others don't do this". The limits to check on the M4. Loose ideas.
- **`20261225-subqueries-plan.md`:** what Neumann's three papers say, and which engine can do what. When a filter from outside pays off, which is up to about a third of the keys. The measurements for a single inequality, and for `LATERAL` with `LIMIT`. Loose ideas.
- **`20261223-query-optimizer.md`:** that larger samples don't pay off, and the facts on e-graphs.
- **`20261225-optimizer-plan.md`:** the research on planning again while a query runs, what matters among DuckDB's passes, and the part on remote sources.
- **`20261226-stored-results.md`:** all of it, until its two experiments are done.

**From the overview:**

- **`20261223-compiling-queries.md`:** the numbers from the papers on Umbra, FireARM and TPDE, and the pitfalls on ARM. LB2's callbacks, and why we don't use them. Loose ideas.
- **`20261223-execution-and-io.md`:** mapping files compared with reading them, and how a file got into the page cache, which `development.md` links to. What other engines do when memory runs out, for spilling later.
- **`20261223-operators-architecture.md`:** tradeoffs of step, batch and morsel size. Facts from the papers on morsels, relaxed operator fusion and tickets. Loose ideas, also for calculated patterns and merged filters.
- **`20261223-first-slice-results.md`:** how compile time is split. **`20261224-expressions-results.md`:** what overflow checks cost.
- **`20261223-prototype-results.md`:** the size of steps and batches hardly matters, and prefetching only helps from about 16 MB on. The table of strategies for grouping.
- **`20261223-fast-fnv-lessons.md`:** all of "What happened", and the latencies of the M4.
- **`20261225-codebase-review.md`:** only the measurements about splitting the `compiler` crate. **`20261223-2025-asm-compiler-prototype.md`:** nothing that we still need.

**From the optimizer:**

- **`20261223-query-optimizer.md`:** larger samples don't pay off, when filtering a subquery pays off, what grouping before a join gains, and OctoSQL's rules for unused fields.
- **`20261225-optimizer-plan.md`:** the research on planning again, DuckDB's passes switched off one at a time, what a better plan is worth, the seven rules for remote sources, how we don't overfit to SQLStorm. Loose ideas that aren't in `ideas.md` yet: `min` and `max` with inexact footers, filters that go on through several tables, the order of several sorts for windows, several join orders for parts of a table.

**From grouping and sorting:**

- **`20261223-grouping-results.md`** and **`20261223-sorting-results.md`:** "What made it faster" and "What didn't help" in both. The table for the threshold of 40 groups per 100 rows. The larger tables that were tried (`58fa53db`). The rules for errors. Open questions, also for the M4.
- **`20261224-distinct-plan.md`:** why there are two groupings instead of a set for each group, and what didn't help.
- **`20261225-windows-and-rollup-plan.md`:** the summary of Leis et al. 2015, what the rule for `row_number()` costs, and loose ideas.
- **`20261225-string-agg-plan.md`:** how often SQLStorm uses each function, the tables on semantics, and loose ideas. **`20261225-lists-plan.md`:** why `array_agg` was slow.
- **`20261224-strings-and-floats-plan.md`:** the hash with AES, and what sharing copies of equal texts saves and costs.

**From reading files:**

- **`20261226-safe-parquet-plan.md`:** what the checks cost, what other engines promise, how the tests find leaks, and what isn't covered.
- **`20261223-files-on-s3.md`** and **`20261223-file-formats.md`:** nearly all of both. Other documents link to them.
- **`20261223-snappy-experiments.md`** and **`20261225-zstd-plan.md`:** why each is slow, how our loops work, what didn't help, limits.
- **`20261224-json-and-csv-plan.md`:** what skipping fields is worth, what the check for broken lines costs and misses, and where we differ from others.

**Links to `docs/old`** are in comments in `compiler/src/snappy.rs` and, in `runtime/src/`, `snappy.rs`, `zstd.rs`, `storage.rs`, `process.rs`, `s3/pace.rs` and `s3/requests.rs`. And in `references.md`, `development.md`, `benchmarks.md`, `other_engine_bugs.md`, `ideas.md` and `current_status.md`.

**Where these notes are wrong today:** a `WITH` that's used several times gets the conditions of its uses, combined with `OR`. All threads fill the same hash table, without partitions. Marks take 32 bits. Conditions that can fail are checked early, and the join runs again if one does. There is a separate optimizer. Generated code never calls Rust, and Rust repeats values in Parquet pages. Nested JSON has the type `JSON`, not text. `RANGE` has no segment tree. `string_agg` only sorts if it has to.
