# Rearchitectures

A history of major changes to how the codebase is organized, such as its layout or the architecture of the code. It's here to look back on when we consider a new one. Smaller refactorings don't belong here.

Newest first. Each entry has a date and one or two sentences on what changed and why:

- **2026-12-24:** Tables hand out one column at a time, when it's asked for, instead of whole batches. Filters became pipelines of their own that can run before the other columns are read, and all other pipelines over a table have a second version for the rows that are left. Before, every column was decoded for all rows, even if a filter removed nearly all of them, which would be too expensive for strings.
- **2026-12-23:** What a value means is now separate from how it's stored, plans are a chain of operators with typed expressions, and queries with and without groups make their results in the same pipeline. Before, everything was an integer column, and each kind of query had its own way to the result, so every new type or expression would have been built twice.
