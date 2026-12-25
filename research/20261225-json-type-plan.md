# JSON type: detailed plan

For [step 10](../current_status.md#10-json-type). Kuba asked for it on 2026-12-25, and decided that nested objects are always `JSON`, and don't get types for their fields.

**Status:** all three steps are built since 2026-12-25: [the type, and getting values out](#the-first-step-as-built), [comparisons and casts](#the-second-step-as-built), and [speed](#the-third-step-as-built). Kuba decided how [comparisons](#the-second-step-as-built) work, and that `->` comes before `::`. The other details are from Claude.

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
| `n->'x' = 1` | Error, because `=` comes before `->` | Works, because `->` comes first |
| `n->>'x' > 0` | Error, but `= 1` works | Error for both, which says to use `->` or a cast |

- **Comparing with a number** casts the value, and fails if it can't be one. Text is read as JSON. Both as in DuckDB, which Kuba decided after [the second step](#the-second-step-as-built) was built.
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
- **`->` and `->>` come before everything else,** also before `::`. So `n->>'x'::INTEGER` casts the field, and `n->'x' = 1` compares it. In DuckDB 2.0.1, `::` comes first, so the first one casts `'x'` there. The same goes for [PostgreSQL](https://www.postgresql.org/docs/current/sql-syntax-lexical.html), by its table of precedence. Kuba prefers ours.
- **JSON files without nested fields are as fast as before:** seven queries were within 0.6% in CPU time.
- **Random, broken and cut-off texts** are tested against a simple version, also in the interpreter that checks all memory accesses.

## The second step, as built

**Built** on 2026-12-25: casts from JSON to numbers, true and false, dates and timestamps, also as `TRY_CAST`, comparisons, `IN`, `BETWEEN`, `WHERE n->'flag'`, and `json_type`, `json_array_length`, `json_exists` and `json_valid`.

- **No string in between:** a kernel finds the field and converts it right there.
- **Comparing with a number, a boolean, a date or a timestamp means the same as a cast.** So `n->'x' > 5` fails if the value can't be a number, and the error shows the value and mentions `TRY_CAST`. `"5"` counts as 5, as in DuckDB. Missing fields and JSON's `null` give null. Kuba decided this, so that mistakes don't go unnoticed. At first, other kinds of values gave null.
- **Comparing with text reads the text as JSON.** So `= '"abc"'` matches the string, `= '7'` only the number 7, and `= 'abc'` is an error that suggests `->>`. Kuba decided this because DuckDB and PostgreSQL do the same, which we [tried](20261223-sql-semantics.md#where-postgresql-quietly-returns-something-else).
- **Two JSON values** are compared by how they're written, so 10 is smaller than 9, and spaces matter. DuckDB does that as well, but removes spaces when it reads a file. PostgreSQL compares `jsonb` by value. (Kuba)
- **We cast to a float, and DuckDB to the type of the other side.** So `7.5 IN (7, 8)` is true there, because 7.5 becomes 8, and comparing 9007199254740993 with 5 is an error. (Claude)
- **Numbers are compared as floats,** but exactly from 2^53 on.
- **What others do with a value of another type.** We tried two of them on 2026-12-25, and read PostgreSQL's documentation:
  - **DuckDB 2.0.1** casts the value, and fails at the first one that can't be a number, such as `"abc"` or `[7]`. `"7"` counts as 7, and `true` as 1.
  - **DataFusion 56** has no type for JSON, and no `->`. It can't even read a file in which a field has objects and numbers.
  - **PostgreSQL** has two ways. In its path language, `'$[*] ? (@ > 0)'` leaves out values of another type: comparing `"foo"` with 0 is `unknown`, which "plays the same role as SQL `NULL`". With `jsonb` on both sides, all types have an order instead: objects are the largest, then arrays, booleans, numbers, strings, and null. So `true` is larger than 5 there. ([Functions](https://www.postgresql.org/docs/current/functions-json.html), section 9.17.2, [order](https://www.postgresql.org/docs/current/datatype-json.html), section 8.14.4)
- **`n->>'x' = 5` is an error** that suggests `->` or a cast, because `->>` is text.
- **Halves** round to even numbers if a number is cast to a whole one, as when reading JSON files. Strings in JSON round like other text, away from 0. (Claude)
- **Speed, a first look:** 14 queries on files of 100 MB take 4 to 14 times less CPU time than in DuckDB, on a busy machine.
- **Numbers in JSON as keys of a join,** such as `n->'id' = t.id`, are normal keys now. Before, they went through all pairs of rows.

## The third step, as built

**Built** on 2026-12-25, for speed.

- **Several paths into the same column share one kernel,** which goes through each object only once.
- **In JSON files, it starts right in the line,** and stops as soon as it has everything. Before, the end of the whole column was found first.
- **So if only some fields of a nested column are needed,** whatever is broken after the last one isn't noticed. That's the same rule as for the other [fields of a line](20261224-json-and-csv-plan.md#broken-lines).
- **18 of 20 queries on synthetic files take 0.44 to 0.95 times as long as before,** and the other two the same. On the book reviews, which it wasn't tuned for, it's 0.93 and 0.94. Queries that don't look into JSON didn't get slower.

## What's left

- **Not supported:** wildcards in paths (`[*]`, `.*`), paths that aren't constant, slices such as `n[1:2]`, casts to JSON from anything but text, and calculating with JSON values without a cast.
- **Details that may surprise:** (Claude) names of fields are case-sensitive. If one comes twice, the first one counts. `CASE` and `coalesce` with JSON and text return text. Numbers can't be cast to dates.
- **Not measured:** memory, and JSON values in files on S3, which nobody has tried yet either.
- **59 mistakes were put into the code on purpose.** 50 are noticed, nine of them only since there are new tests. Of the others, one can matter: two joins whose keys are the same text put together from numbers, which fails for some rows.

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
