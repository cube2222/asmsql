# `STRUCT` and `MAP`

A part of step 11 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29, and being built.

**Goal:** nested columns in Parquet files can be read, and queries can make and take apart such values. Files from Spark, from event trackers, and from most data lakes have them.

```sql
SELECT user.country, count(*) FROM 'events.parquet' GROUP BY user.country;
SELECT item.sku, sum(item.price) FROM 'orders.parquet', unnest(items) AS t(item) GROUP BY item.sku;
SELECT attributes['browser'] FROM 'events.parquet';
```

**What doesn't work today:** a nested column is an error as soon as a query uses it. Others in the same file are fine. Lists of simple values work.

**JSON stays as it is:** nested objects have the type `JSON`, and don't get types for their fields. ([Decision](../clarifications.md#json))

## What others do

| | PostgreSQL | DuckDB | DataFusion |
|---|---|---|---|
| Making one | `ROW(1, 'x')`, without names | `{'a': 1}`, `struct_pack(a := 1)`, `row(1, 'x')` | `{'a': 1}`, `named_struct('a', 1)`, `struct(1, 'x')` |
| A field | `(r).a` | `s.a`, `s['a']`, `(s).a`, `struct_extract(s, 'a')`, and `s.*` | `s.a`, `s['a']`, `get_field(s, 'a')` |
| Are two equal, if both have a null in the same field? | Null | Yes | Yes |
| Is one null if all of its fields are? | Yes | No | No |
| Fields with the same names in another order | - | Equal | Equal |
| Printed | `(1,x)` | `{'a': 1, 'b': x}` | `{a: 1, b: x}` |
| A map | - | `map {'x': 1}`, `map(keys, values)`. The same key twice is an error | The same two ways |
| A key that isn't there | - | Null | Null |
| Printed | - | `{x=1, y=2}` | `{x: 1, y: 2}` |

Tried with DuckDB 2.0.1, DataFusion 56 and PostgreSQL 18.7.

**We follow DuckDB,** which agrees with DataFusion in everything but how they're printed. PostgreSQL's rows have no names, and hardly anybody uses them for analysis.

## How it works

**A struct is never a single value.** Wherever a query would have one, it has a column for each field, and one that says whether the struct is there. That one is true, or null without a struct, and then all fields are null as well. The first design only did that while planning, and packed the fields into bytes for groups, joins and results. That isn't necessary, and it would have made fields slower:

- **`user.country` is a column like any other,** because Parquet stores each field on its own. So only the fields that a query uses are read, and filters skip row groups by their statistics.
- **`{'a': x + 1, 'b': y}.a`** is `x + 1`, and nothing is made.
- **Every query returns the parts as columns,** also from groups, `UNION`, sorts, windows and `WITH`. What nobody needs is left out by what's there for columns already. So the plan and everything after it know nothing about structs. Only the front end and the printing of results do, see `front_end/structs.rs`.
- **Groups and joins** by a struct have several keys, where null is the same as null. That's what DuckDB's equality means. `ORDER BY` has several keys as well.
- **`first(s)`, `arg_max(s, t)`, `min(s)` and `lag(s)`** do the same for each part, and all of them take the same row.
- **Only a few things need a single value:** `count(DISTINCT s)`, `mode(s)`, and window functions that skip nulls. They get a list with each part in it, which is only used for finding equal ones.

**A list of structs is several lists,** one for each field, with the same lengths. That's also how Parquet stores it. So `unnest(items)` with `item.sku` and `item.price` only reads these two, `items[1].sku` is `skus[1]`, and `len(items)` is the length of any of them. `list_transform(items, lambda i: i.sku)` is one of the lists. Functions that look at several fields of a value, such as `to_json(items)`, go through several lists at the same time.

**A map** is a list of structs with a key and a value, so it's two lists. `m['x']` is the value at the place where the key is.

**In a file,** nothing says directly whether a struct is there, but the definition levels of all columns in it do. So that's read from a column that the query needs anyway, or else from any without lists.

**Names:** `a.b.c` can be a column of a table with a field, or a column with two fields. If both are possible, it's the table, as in DuckDB. The longest start of the name that's a value in JSON decides where a path in JSON begins, so `s.payload.x` works as well.

## Where we go further

- **Fields cost nothing,** also of structs in lists, and through subqueries, joins, groups and views. DuckDB does that for scans, but a struct in a group or a join is stored as a whole.
- **A key of a map that's a constant** is looked for in the dictionary of a page only once. If it isn't there, the page has no such key, and nothing has to be decoded.

## What has to work

- **Reading from Parquet:** structs in structs, in lists and in maps, lists in structs, with nulls on all levels, and both older ways to write lists and maps.
- **Reading a field:** `s.a`, `s['a']`, `s[1]` for rows without names, `s.*`, and `struct_extract`. If `a.b` can be a column of a table or a field of a column, the table comes first, as in DuckDB.
- **Making:** `{'a': 1}`, `struct_pack`, `named_struct`, `row`, `struct_insert`, `map {...}`, `map(keys, values)`, `map_from_entries`, and casts between structs, by the names of the fields.
- **Maps:** `m[k]`, `element_at`, `map_keys`, `map_values`, `map_entries`, `map_contains`, `cardinality`, and `unnest`.
- **`unnest` of a list of structs,** also with one column for each field, as in `recursive := true`.
- **Aggregates:** `array_agg`, `first`, `arg_max(s, t)`, `count(DISTINCT s)`, and whole rows of a table, such as `SELECT t FROM t`.
- **Results:** printed as in DuckDB, `to_json`, `DESCRIBE`, and `COPY TO` in all formats once it's there.

## Steps

1. Structs: reading fields from Parquet, making and taking apart, and as whole values. **Done.**
2. Lists of structs, with `unnest`, and functions over lists. **Done.**
3. Maps.

**Tests:** random nested types, up to four levels deep, written by DuckDB and PyArrow, with nulls and empty lists on all levels, small pages and row groups. The same queries on nested files and on flat ones with the same content. Broken files whose levels contradict each other.

**Measure:** a field against the same as a flat column, which should take the same time. `unnest` with two of ten fields. And all of it against DuckDB.
