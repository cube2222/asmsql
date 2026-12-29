# JSON: read an array only once

**Goal:** make queries faster that need several fields of each item of an array. It's a part of step 13 of the [action plan](../current_status.md), and not started. All functions of JSON from step 10 are done, and described in the [note on semantics](../sql-semantics.md#json) and the one on [generated code](../research/20261228-generating-code.md#several-values-in-json).

**Read an array only once.** In `SELECT i->>'sku', i->>'n' FROM ..., unnest(items) AS u(i)`, each item is found first, and then searched once for each field. A single kernel could go through the array and return a row with both fields for each item, and skip the rest. The same goes for `items->'$[*].sku'` within `unnest`, which doesn't need a list in between.

**It's worth it:** over the 600,000 events in `local/experiments/json_arrays/`, finding `items` in each line takes 16 ms, 33 ms with a row for each item, and 50 ms with two of its fields. So at most 34 of 50 ms are at stake.

**The plan,** which changes nothing in the front end:

- `Unnested` over the single list of `lists::of_json` becomes one over the JSON itself, with another kind of `Added`. That's decided where the table is made, in `table()` of `runtime/src/program.rs`.
- A kernel goes through the arrays of a batch of rows, and stops when it has a full batch of items. For each item, it writes the number of the row and a record with all functions of JSON that the scan needs of it, also of the item itself. Nothing is copied, apart from strings with escapes.
- These records are what `JsonRecord` makes today, so `TextKernels::calculate` finds them as if they had been calculated already.
- `keys` in `find.rs` has to go on up to the end of an object, because the next item starts there. An item with something unusual goes to the simple version on its own.

## Tests

- The random queries of `random_arrays` in `tests/queries/json_arrays.rs`, which are compared with DuckDB.
- Items that go on in the next batch, items with something unusual, and rows with more items than a batch has.
