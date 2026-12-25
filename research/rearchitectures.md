# Rearchitectures

A history of major changes to how the codebase is organized, such as its layout or the architecture of the code. It's here to look back on when we consider a new one. Smaller refactorings don't belong here.

Newest first. Each entry has a date and one or two sentences on what changed and why:

- **2026-12-25:** A statement is a program of several queries, whose results other queries can use as constants or tables, and each table in a plan says where its rows come from. Subqueries need that. Before, a statement was exactly one query over real tables.
- **2026-12-25:** Joins are a tree in the plan, with a kind and a condition for each join. Before, a plan only had a list of tables, and all conditions came in a filter after them, which only works for inner joins.
- **2026-12-24:** Queries with groups can have several groupings in a row, and each partition goes on to the next one as soon as it's merged. Distinct counts need that, and so will subqueries with `GROUP BY`. Before, the merged groups could only become rows of the result.
- **2026-12-24:** A query runs in stages, one for each table, and `Pipelines` is split into a `Scan`, which says what's needed of one table, and a `Kind`, which says what happens to its rows. Joins read several tables one after the other, and the code for the next one is only made when the ones before it are finished. Before, a query had exactly one table and one set of pipelines.
- **2026-12-24:** Tables hand out one column at a time, when it's asked for, instead of whole batches. Filters became pipelines of their own that can run before the other columns are read, and all other pipelines over a table have a second version for the rows that are left. Before, every column was decoded for all rows, even if a filter removed nearly all of them, which would be too expensive for strings.
- **2026-12-23:** What a value means is now separate from how it's stored, plans are a chain of operators with typed expressions, and queries with and without groups make their results in the same pipeline. Before, everything was an integer column, and each kind of query had its own way to the result, so every new type or expression would have been built twice.
