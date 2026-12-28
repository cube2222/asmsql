# Cleanup of the documents

**Goal:** few documents that are up to date and short. The rules, the status and the decisions are done since 2026-12-28.

**What's left,** in two steps, so that agents don't edit the same files (agreed with Kuba on 2026-12-28):

1. **Architecture pages,** only for the most important parts. Each agent writes one page from the code, and only reads `docs/old`. It also reports which notes it used, and what's worth keeping in them. A suggestion for five pages: an overview from SQL to the result, the optimizer, joins and subqueries, grouping and sorting, and reading files. Joins and subqueries come first, as a sample.
2. **Empty [docs/old](../old),** once all pages are done. Each old note has exactly one agent, which compares it with the finished pages. Findings that are useful elsewhere go to a new file in `research`, with their sources. Loose ideas go to the main agent, for [ideas.md](../ideas.md). Then the note is deleted.

**Sources for the architecture pages:** the old status described the first three slices, how a morsel is processed, how nulls work, and known limits. It's still in the history: `jj file show -r 014ea129 current_status.md`. The log is there as well: `jj file show -r 014ea129 log.md`.
