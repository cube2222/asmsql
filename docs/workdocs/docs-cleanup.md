# Cleanup of the documents

**Goal:** few documents that are up to date and short. The rules, the status and the decisions are done since 2026-12-28.

**What's left,** in two steps, so that agents don't edit the same files (agreed with Kuba on 2026-12-28):

1. **Architecture pages,** only for the most important parts. Each agent writes one page from the code, and only reads `docs/old`. It also reports which notes it used, and what's worth keeping in them. A suggestion for five pages: an overview from SQL to the result, the optimizer, joins and subqueries, grouping and sorting, and reading files. Joins and subqueries come first, as a sample.
2. **Empty [docs/old](../old),** once all pages are done. Each old note has exactly one agent, which compares it with the finished pages. Findings that are useful elsewhere go to a new file in `research`, with their sources. Loose ideas go to the main agent, for [ideas.md](../ideas.md). Then the note is deleted.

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
