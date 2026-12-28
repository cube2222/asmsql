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

First measure how much of the time goes into that. If it's less than a third, it isn't worth it.

## Left out for now

`@>` and `?`, `json_merge_patch`, `json_transform`, `json_tree`, and changing values. Typed objects come with `STRUCT` in step 11.

## Tests

- Random JSON with nesting, escapes, empty arrays and objects, nulls, and long strings, compared with DuckDB.
- What's made has to be the same after reading it again.
- Queries over realistic events for the end-to-end suite.
