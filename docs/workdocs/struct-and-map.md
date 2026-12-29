# `STRUCT` and `MAP`

A part of step 11 of the [action plan](../current_status.md#action-plan). Designed on 2026-12-29, and not built yet.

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

**While planning, a struct is a list of expressions,** one for each field, and one for whether it's null itself. That's what [intervals](../architecture/overview.md) do as well.

- **`user.country` is a column like any other,** because Parquet stores each field on its own. So only the fields that a query uses are read, filters skip row groups by their statistics, and nothing is slower than with a flat column.
- **`{'a': x + 1, 'b': y}.a`** is `x + 1`, and nothing is made.

**Where a single value is needed,** the fields are packed into bytes, like a list: which of them are null, then the numbers, then where each text or list ends, and then their bytes. There's only one way to write each value. So groups, joins, `DISTINCT`, sorting next to other keys, windows, and results work as with texts. For comparing by order, there's a kernel that goes field by field, as for lists.

**What's needed later decides where that happens.** If a subquery returns a struct and only `s.a` is used outside, the subquery returns that field, and the struct is never made. DuckDB does the same for scans.

**A list of structs** is stored as several lists in Parquet, one for each field. So `unnest(items)` with `item.sku` and `item.price` only reads these two, as lists of the same length. Only `SELECT items` makes the structs.

**A map** is a list of structs with a key and a value, and that's how Parquet stores it. `m['x']` looks through the keys. With more than a few keys in each row, there's a better way: `attributes['browser']` over the whole file looks for the same key again and again, so the kernel tries the place of the last row first.

## Where we go further

- **Fields cost nothing,** also of structs in lists, and through subqueries, joins and views.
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

1. Structs: reading fields from Parquet, making and taking apart, and as whole values.
2. Lists of structs, with `unnest`.
3. Maps.

**Tests:** random nested types, up to four levels deep, written by DuckDB and PyArrow, with nulls and empty lists on all levels, small pages and row groups. The same queries on nested files and on flat ones with the same content. Broken files whose levels contradict each other.

**Measure:** a field against the same as a flat column, which should take the same time. `unnest` with two of ten fields. And all of it against DuckDB.
