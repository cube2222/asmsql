# JSON: read an array only once, and more kernels

**Goal:** be faster than DuckDB in each function of JSON on its own, and not only because we read the file faster. It's a part of step 13 of the [action plan](../current_status.md).

1. **Read an array only once,** also if a query needs several fields of each item.
2. **Generated code for conditions in paths and for changing values,** which are plain Rust so far.

## 1. Rows from arrays

In `SELECT i->>'sku', i->>'n' FROM ..., unnest(items) AS u(i)`, a list of all items was made first, then a row for each of them, and then each item was searched for its fields. Now a single kernel goes through the arrays, and writes the number of the row, the item and its fields right away. (`text/json/items.rs`)

- **Decided when the table is made,** so nothing changes in the front end and the optimizer. `Unnested::json` finds out if the list comes from an array in JSON.
- **It also takes `items->'$[*].sku'`,** where each value that's found is a row.
- **With a filter, there are two ways:** only make what the first condition needs, and the rest from the items that are left, or make everything at once. It starts with the first one, and changes to the other if more than a quarter of the items need the rest.
- **Several lists at once,** and outer joins (`keeps_rows`), still make the lists.

**An index of all places doesn't help.** simdjson first writes down where all brackets and quotes are, and only then looks at them. I tried that for up to 2 kB at a time. In ns for each item of 40 bytes:

| | Before | One walk | With an index |
|---|---|---|---|
| Items | 21 | 16 | 15 |
| One field | 35 | 20 | 22 |
| Two fields | 49 | 30 | 31 |
| Three fields | 65 | 44 | 50 |

Only the end of each array is hard to predict for the CPU, which costs 3 to 4 ns for each item. The rest is plain work, and an index is more of that.

## 2. Conditions

Done, and described in the [notes](../research/20261228-generating-code.md#several-values-in-json). The plan was:

`$[*] ? (@.price > 90 && @.name starts with "a")`:

- **One walk through each item,** as above. When it finds the value for a comparison, it does that right there, and sets one bit if it's true, and another one if it's false. If none is set, it's unknown, as in PostgreSQL.
- **At the end of the item,** the whole condition is only logic on these bits.
- **`json_path_exists` stops** at the first item that matches.
- **Left to plain Rust:** arrays where a single value is expected, each of whose values counts, escapes, and whole numbers from 2^53 on, which a float can't hold.

## 3. Changes

- **With a constant path** (`jsonb_set`, `-`, `#-`, `jsonb_insert`): find where the changed part starts and ends, and copy the three pieces.
- **Copying without spaces** is what all changes share, because no result has any. It works on 64 bytes at a time, and most blocks have none.

## Tests

- Kernels against the simple versions in Rust, with random and damaged JSON, any room for results, and memory that's exactly as large as it has to be.
- Random queries against DuckDB: fields in any order, other values among the items, and arrays that go on in the next batch.
