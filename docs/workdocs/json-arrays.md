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

**Parts 1 to 3 are done,** and so is what people from PostgreSQL and standard SQL write instead: `jsonb_to_recordset`, `JSON_TABLE`, `@>`, `?`, `IS JSON`, `jsonb_path_query` and `to_json(t)`. Part 4 is left.

Choices on the way:

- **`json_each` of a number or a string** is an error, as in PostgreSQL. DuckDB returns a row without a key. `null` gives no rows, as for `unnest`.
- **`json_exists` with a path to several values** says whether there's any, as in PostgreSQL. DuckDB returns a list with `true` for each.
- **`json_typeof`** has PostgreSQL's names, such as `number`, and `json_type` DuckDB's. `json_value` returns text, as in PostgreSQL.
- **`json_contains`** only looks for a constant.
- **JSON within JSON** stays as it's written, also with its spaces, as in PostgreSQL. DuckDB writes it again.
- **`..name`,** lists of texts with a null in them, and keys that have escapes are done by the simple version in Rust. All other paths are generated.
- **`JSONB` is another name for `JSON`.** So it stays as it's written, with the order of its keys. Two values are only the same if they're written in the same way.
- **`||` of two values in JSON** is an error, because PostgreSQL merges them, and DuckDB puts the texts together.
- **`/a/0` is a path** for functions that DuckDB has, and a key for `->`, as in PostgreSQL.
- **In `JSON_TABLE`,** what can't be converted is null, as in standard SQL. `ERROR ON ERROR`, defaults, nested columns, and paths with conditions are errors for now.

## 1. Rows from arrays

- **`unnest(items)`** for JSON, without a cast. An array gives a row for each value, and null or a missing field gives none. Everything else is an error, as in DuckDB. PostgreSQL also fails for a JSON `null`.
- **The same with names from PostgreSQL:** `json_array_elements`, `json_array_elements_text`, and both with `jsonb_`.
- **`json_each(x)`** in `FROM`, with the columns `key` and `value`, and `jsonb_each`. For an array, the keys are its places, as in DuckDB.
- **With names and types:** `jsonb_to_recordset(x) AS t (a INT, b TEXT)`, `jsonb_to_record`, and `JSON_TABLE(x, '$[*]' COLUMNS (a INT PATH '$.a'))`. All of them become a `LATERAL` subquery over `unnest` (`front_end/json_table.rs`).
- **Such subqueries are a part of the join.** `LATERAL (SELECT i->>'a' AS a FROM unnest(t.items) AS u (i) WHERE ...)` only calculates something for each value, so it's `unnest` itself with other columns (`Source::calculated` in `tables.rs`). Without that, the values are joined with the rows again, which takes about three times as long.

## 2. Paths that stand for several values

- **`[*]`, `.*` and `..name`,** as in DuckDB. With `->` and `json_extract`, the result is a `JSON[]`, and with `->>` a `VARCHAR[]`. If nothing matches, it's an empty list.
- **Several paths at once:** `json_extract(x, ['a', 'b'])`.
- **`#>` and `#>>`** from PostgreSQL, with constant paths.

## 3. Small functions

- **About a value:** `json_keys`, `json_object_keys` and `json_contains`. `json_typeof` and `json_value` are other names for what we have.
- **Making JSON:** `to_json`, `json_object`, `json_array`, `json_build_object` and `json_build_array`, without spaces, as in DuckDB.
- **As aggregates:** `json_group_array`, `json_agg` and `json_group_object`. They're `string_agg` with brackets, once each value is written as JSON.
- **Whole rows:** `to_json(t)`, `row_to_json(t)` and `json_agg(t)` for a table `t`, and `to_json({'a': 1})`.
- **With keys as in standard SQL:** `json_object('a': 1)`.
- **About a value:** `x @> '{"a": 1}'`, `x ? 'a'`, `x ?| ARRAY['a', 'b']`, `x ?& ...`, and `x IS JSON OBJECT`.

## 4. Where we can go further

**Read an array only once.** In `SELECT i->>'sku', i->>'n' FROM ..., unnest(items) AS u(i)`, each item is found first, and then searched once for each field. A single kernel could go through the array and return a row with both fields for each item, and skip the rest. The same goes for `items->'$[*].sku'` within `unnest`, which doesn't need a list in between.

**It's worth it:** over the events above, finding `items` in each line takes 16 ms, 33 ms with a row for each item, and 50 ms with two of its fields. So at most 34 of 50 ms are at stake.

**The plan,** which changes nothing in the front end:

- `Unnested` over the single list of `lists::of_json` becomes one over the JSON itself, with another kind of `Added`. That's decided where the table is made, in `table()` of `runtime/src/program.rs`.
- A kernel goes through the arrays of a batch of rows, and stops when it has a full batch of items. For each item, it writes the number of the row and a record with all functions of JSON that the scan needs of it, also of the item itself. Nothing is copied, apart from strings with escapes.
- These records are what `JsonRecord` makes today, so `TextKernels::calculate` finds them as if they had been calculated already.
- `keys` in `find.rs` has to go on up to the end of an object, because the next item starts there. An item with something unusual goes to the simple version on its own.

## Left out for now

- **Changing values:** `||` and `-` of `jsonb`, `jsonb_set`, `json_merge_patch` and `jsonb_strip_nulls`.
- **Conditions in paths,** such as `$[*] ? (@.price > 10)`.
- **`json_structure`, `json_tree` and `json_pretty`,** mostly for looking around.
- **`from_json` and `json_transform`,** which return a `STRUCT`, so they come with step 11. So does `list_transform`.

## Tests

- Random JSON with nesting, escapes, empty arrays and objects, nulls, and long strings, compared with DuckDB.
- What's made has to be the same after reading it again.
- Queries over realistic events for the end-to-end suite.
