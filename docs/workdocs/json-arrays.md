# JSON: arrays, wildcards, and making it

**Goal:** the JSON functions that everyday queries need, and that we don't have yet. That's the last design of step 10 of the [action plan](../current_status.md).

Arrays in JSON files are fast already, only the queries have to be written in our way, as `unnest(items::JSON[])`. 600,000 events with 150 MB, in ms, on the Graviton5 with 8 cores, next to other jobs:

| | DuckDB | Ours |
|---|---|---|
| Count and sum by a field of the items | 316 | 78 |
| Count by tag | 153 | 38 |
| Events with more than 3 items | 242 | 27 |
| Events whose first item has some name | 253 | 23 |

The data and queries are in `local/experiments/json_arrays/`.

## Where it is

**Parked on 2026-12-28,** because large decimals come first. Parts 1 to 3 are done in the two commits before this one, `f4c7a3dc` and `e9f9b9d1` before they moved onto `a9ee34ff`. What's missing:

- **Tests:** `json_arrays::`, `scripts::`, `json_values::errors`, the kernels and the new queries in `by_hand` passed before the move. After it, everything compiles, but nothing has run yet. `large::`, `lists::`, `string_agg::` and the rest of `by_hand` have to run, too.
- **Part 4,** as described there.

Choices on the way:

- **`json_each` of a number or a string** is an error, as in PostgreSQL. DuckDB returns a row without a key. `null` gives no rows, as for `unnest`.
- **`json_exists` with a path to several values** says whether there's any, as in PostgreSQL. DuckDB returns a list with `true` for each.
- **`json_typeof`** has PostgreSQL's names, such as `number`, and `json_type` DuckDB's. `json_value` returns text, as in PostgreSQL.
- **`json_contains`** only looks for a constant.
- **JSON within JSON** stays as it's written, also with its spaces, as in PostgreSQL. DuckDB writes it again.
- **`..name`,** lists of texts with a null in them, and keys that have escapes are done by the simple version in Rust. All other paths are generated.

## 1. Rows from arrays

- **`unnest(items)`** for JSON, without a cast. An array gives a row for each value, and null or a missing field gives none. Everything else is an error, as in DuckDB. PostgreSQL also fails for a JSON `null`.
- **The same with names from PostgreSQL:** `json_array_elements`, `json_array_elements_text`, and both with `jsonb_`.
- **`json_each(x)`** in `FROM`, with the columns `key` and `value`, and `jsonb_each`. For an array, the keys are its places, as in DuckDB.

## 2. Paths that stand for several values

- **`[*]`, `.*` and `..name`,** as in DuckDB. With `->` and `json_extract`, the result is a `JSON[]`, and with `->>` a `VARCHAR[]`. If nothing matches, it's an empty list.
- **Several paths at once:** `json_extract(x, ['a', 'b'])`.
- **`#>` and `#>>`** from PostgreSQL, with constant paths.

## 3. Small functions

- **About a value:** `json_keys`, `json_object_keys` and `json_contains`. `json_typeof` and `json_value` are other names for what we have.
- **Making JSON:** `to_json`, `json_object`, `json_array`, `json_build_object` and `json_build_array`, without spaces, as in DuckDB.
- **As aggregates:** `json_group_array`, `json_agg` and `json_group_object`. They're `string_agg` with brackets, once each value is written as JSON.

Strings need escapes there, and numbers that JSON doesn't have, such as `NaN`, are open: check what the others do.

## 4. Where we can go further

**Read an array only once.** In `SELECT i->>'sku', i->>'n' FROM ..., unnest(items) AS u(i)`, each item is found first, and then searched once for each field. A single kernel could go through the array and return a row with both fields for each item, and skip the rest. The same goes for `items->'$[*].sku'` within `unnest`, which doesn't need a list in between.

**It's worth it:** over the events above, finding `items` in each line takes 16 ms, 33 ms with a row for each item, and 50 ms with two of its fields. So at most 34 of 50 ms are at stake.

**The plan,** which changes nothing in the front end:

- `Unnested` over the single list of `lists::of_json` becomes one over the JSON itself, with another kind of `Added`. That's decided where the table is made, in `table()` of `runtime/src/program.rs`.
- A kernel goes through the arrays of a batch of rows, and stops when it has a full batch of items. For each item, it writes the number of the row and a record with all functions of JSON that the scan needs of it, also of the item itself. Nothing is copied, apart from strings with escapes.
- These records are what `JsonRecord` makes today, so `TextKernels::calculate` finds them as if they had been calculated already.
- `keys` in `find.rs` has to go on up to the end of an object, because the next item starts there. An item with something unusual goes to the simple version on its own.

## Left out for now

`@>` and `?`, `json_merge_patch`, `json_transform`, `json_tree`, and changing values. Typed objects come with `STRUCT` in step 11.

## Tests

- Random JSON with nesting, escapes, empty arrays and objects, nulls, and long strings, compared with DuckDB.
- What's made has to be the same after reading it again.
- Queries over realistic events for the end-to-end suite.
