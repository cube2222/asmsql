# Cleanup of the documents

**Goal:** few documents that are up to date and short. The rules, the status and the decisions are done since 2026-12-28.

**What's left,** once Kuba says so:

1. **Old notes:** all of them are in [docs/old](../old). What was found out moves to `research`, with its sources. Details about how something was built, and plans that are done, get deleted. That's done topic by topic, together with the architecture pages.
2. **Loose ideas** in them move to [ideas.md](../ideas.md), with one line for each.
3. **Architecture pages,** only for the most important parts, and written from the code. A suggestion for five pages: an overview from SQL to the result, the optimizer, joins and subqueries, grouping and sorting, and reading files.

**Sources for the architecture pages:** the old status described the first three slices, how a morsel is processed, how nulls work, and known limits. It's still in the history: `jj file show -r 014ea129 current_status.md`. The log is there as well: `jj file show -r 014ea129 log.md`.
