# JSON type: detailed plan

For [step 10](../current_status.md#10-json-type). Kuba asked for it on 2026-12-25, and decided that nested objects are always `JSON`, and don't get types for their fields.

**Status:** two of three steps are built since 2026-12-25: [the type, and getting values out](#the-first-step-as-built), and [comparisons and casts](#the-second-step-as-built). The third one makes it faster. Kuba is away and hasn't seen the details, which are from Claude.

## What it's for

**A query should work with a field without knowing how it's written in the file.** Today, nested objects and fields with several types are [plain text](20261224-json-and-csv-plan.md#choices), in which strings keep their quotes. There's no way to get at what's inside.

**Others give nested objects types of their own,** and make lists out of arrays. DuckDB only does that if all objects in its sample look alike, and otherwise uses `JSON`. DataFusion always does, and fails if one line has an object and the next one a number. With `JSON` everywhere, as in PostgreSQL, the same query always means the same.

## What it does

A value is still the text from the file, and is compared, grouped and returned as that. So `1` and `1.0` are different, as in DuckDB.

| | Result, for `{"x": 1, "y": {"z": "deep"}, "list": [10, 20]}` |
|---|---|
| `n->'x'`, `n.x`, `n['x']`, `n->'$.x'` | `1`, as `JSON` |
| `n->'y'->'z'`, `n.y.z`, `n->'$.y.z'` | `"deep"`, as `JSON` |
| `n->>'z'` instead of the last `->` | `deep`, as text without quotes and `\` |
| `n->'list'->0`, `->-1`, `n->'$.list[1]'` | `10`, `20`, `20` |
| A field that doesn't exist, or something that isn't an object | Null |
| `(n->'x')::INTEGER`, `n->>'x'` as a number | 1. Strings such as `"1"` work as well, and others fail |
| `TRY_CAST(... AS ...)` | The same, but null instead of an error |
| `json_type`, `json_array_length`, `json_exists`, `json_valid` | As in DuckDB |
| `json_extract`, `json_extract_string`, `json_extract_path_text` | Other names for `->` and `->>` |

**Where we differ from DuckDB,** which we tried with version 2.0.1 on 2026-12-25:

| | DuckDB | Ours |
|---|---|---|
| `n->'x' = 1` | Error, because `=` comes before `->` | Works, as in PostgreSQL |
| `m = 5`, if some rows have text | Error | True for the number 5, and null for everything that isn't a number |
| `m = 'x y'` | Error, as `x y` isn't JSON | True for the string `"x y"` |
| `m = '5'` | True for the number 5 | Only true for the string `"5"` |
| `n->>'x' > 0` | Error, but `= 1` works | Error for both, which says to use `->` or a cast |

- **Comparing with a number or a string** looks at what the value is. So a column with several types can be filtered without knowing which rows have which.
- **JSON's own `null`** is a value for `->`, and null for `->>`, casts and comparisons, as in DuckDB.
- **Functions of text,** such as `LIKE` and `upper`, get the text as it is in the file.
- **Parquet columns that are labelled as JSON** get this type as well. They're read as text today.

## How it works

- **The type is only about meaning.** It's stored like text, so grouping, sorting, joins and results work without changes.
- **`->` and `->>` with a constant are functions of text,** with a kernel for the whole path, such as `y.z`. It searches for the key with SIMD, as the [reader](20261224-json-and-csv-plan.md#how-it-works-1) does, skips nested objects, and stops once it has what it needs. `->` returns a part of the original text, so nothing is copied. `->>` only makes a new string if there's a `\` in it.
- **Straight to a number:** `(n->>'x')::DOUBLE` and `n->'x' > 5` convert the number in place, with the kernels of the reader, and never make a string.
- **Several fields of the same object,** such as `n.a` and `n.b`, are one kernel that finds both, if that turns out to be worth it. The reader works like that already.
- **Right from the file:** if a query only needs `n.x`, the reader could look for it right away, without first finding the end of `n`. That saves reading the rest of a large object, and is the last step.

## The first step, as built

**Built** on 2026-12-25: the type itself, everything with `->`, `->>`, `n.x`, `n['x']` and paths, the functions with other names for these, and casts from text.

- **Which columns are JSON:** in JSON files, nested fields, fields with several types, and those that are always null in the sample, as in DuckDB. In Parquet files, columns that are labelled as JSON.
- **One kernel for the whole path,** also for `n->'a'->'b'->>'c'`.
- **`text::JSON` checks the text,** strictly by the standard. If it's invalid, that's an error, or null with `TRY_CAST`.
- **`->` and `->>` come before everything else,** also before `::`. So `n->>'x'::INTEGER` casts the field, and `n->'x' = 1` compares it. In DuckDB 2.0.1, `::` comes first, so the first one casts `'x'` there. (Claude)
- **JSON files without nested fields are as fast as before:** seven queries were within 0.6% in CPU time.
- **Random, broken and cut-off texts** are tested against a simple version, also in the interpreter that checks all memory accesses.

## The second step, as built

**Built** on 2026-12-25: casts from JSON to numbers, true and false, dates and timestamps, also as `TRY_CAST`, comparisons, `IN`, `BETWEEN`, `WHERE n->'flag'`, and `json_type`, `json_array_length`, `json_exists` and `json_valid`.

- **No string in between:** a kernel finds the field and converts it right there.
- **Comparisons go by what the value is.** So `n->'x' = 5` matches 5 and 5.0, but not `"5"`. A value of another kind gives null, so its row is left out.
- **Numbers are compared as floats,** but exactly from 2^53 on.
- **`n->>'x' = 5` is an error** that suggests `->` or a cast, because `->>` is text.
- **Halves** round to even numbers if a number is cast to a whole one, as when reading JSON files. Strings in JSON round like other text, away from 0. (Claude)
- **Speed, a first look:** 14 queries on files of 100 MB take 4 to 14 times less CPU time than in DuckDB, on a busy machine.
- **Still slow:** joining a `BIGINT` column with a number in JSON goes through all pairs of rows, both for `n->'id' = t.id` and for `(n->'id')::BIGINT = t.id`. A cast from plain text does as well. All of them are being changed into normal keys: for 300,000 rows of JSON and 2M others, the first one takes 150 ms then. Without that, the second one was stopped after 50 s.

## Testing

- **Random objects,** nested up to five levels, with all types, escaped characters, keys that are missing, null or there twice, keys within strings, and spaces in unusual places. Compared with a simple version, and with DuckDB where we do the same.
- **Any path on any value,** also on ones that aren't objects.
- **Broken JSON** in a field must never read memory that isn't ours.
- **Fields with several types** in all comparisons and casts.

## Goals

- Every query from the first table works, on JSON files, Parquet, and text that's cast to `JSON`.
- Getting a field out of a nested object is faster than in DuckDB, also for large objects, and for fields at their end.
- Reading JSON files without nested fields doesn't get slower.

## Not included

- **Turning an array into rows** (`unnest`), because we don't have that for anything yet. Without it, arrays are only useful with fixed positions, so it's a good next step.
- **Making or changing JSON,** and paths that aren't constant.
