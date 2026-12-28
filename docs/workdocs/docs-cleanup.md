# Cleanup of the documents

**Goal:** few documents that are up to date and short. The rules, the status and the decisions are done since 2026-12-28.

**What's left,** in two steps, so that agents don't edit the same files (agreed with Kuba on 2026-12-28):

1. **Architecture pages,** only for the most important parts: an overview from SQL to the result, the optimizer, joins and subqueries, grouping and sorting, and reading files. Each agent writes one page from the code, and only reads `docs/old`.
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

Collected by the agents that write the pages. Each one lists what isn't on its page, but could be worth keeping.

**From the page on joins and subqueries:**

- **`20261224-joins-plan.md`:** how good our orders are compared with the best ones, with the check for overfitting. Samples compared with DuckDB's estimates. The time per lookup for each kind of table. What was tried and dropped: partitioned joins, several lookups in one kernel, filters by other keys. "What papers support, and what's our own", and "Why others don't do this". The limits to check on the M4. Loose ideas.
- **`20261225-subqueries-plan.md`:** what Neumann's three papers say, and which engine can do what. When a filter from outside pays off, which is up to about a third of the keys. The measurements for a single inequality, and for `LATERAL` with `LIMIT`. Loose ideas.
- **`20261223-query-optimizer.md`:** that larger samples don't pay off, and the facts on e-graphs.
- **`20261225-optimizer-plan.md`:** the research on planning again while a query runs, what matters among DuckDB's passes, and the part on remote sources.
- **`20261226-stored-results.md`:** all of it, until its two experiments are done.

**Where these notes are wrong today:** a `WITH` that's used several times gets the conditions of its uses, combined with `OR`. All threads fill the same hash table, without partitions. Marks take 32 bits. Conditions that can fail are checked early, and the join runs again if one does. And there is a separate optimizer.
