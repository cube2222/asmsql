# The type `BLOB`

**Goal:** bytes get a type of their own, for `bytea` in PostgreSQL, `binary` in Vortex, and bytes with a fixed length in Parquet. Kuba [agreed](../clarifications.md) to it: it's stored like a text, but only functions that make sense for bytes take it.

## What others do

They agree on how bytes are compared, and on hardly anything else. (PostgreSQL 18, DuckDB 2.0.1 and DataFusion, asked on 2026-12-31)

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `'\x00ff'` as bytes | 2: digits | 3: a byte and `ff` | 6: the text itself | 2 |
| `'\x00\xff'` | an error | 2 | 8 | 2 |
| `'aü'` | its 3 bytes | an error | its 3 bytes | its 3 bytes |
| `X'00ff'` | bits | bytes | bytes | bytes |
| Bytes 0, 255 and `A` are shown as | `\x00ff41` | `\x00\xFFA` | `00ff41` | `\x00ff41` |
| The same as a cast to text | `\x00ff41` | `\x00\xFFA` | an error, and `A` for only that byte | `\x00ff41` |
| `b = '\x41'` and `UNION` with a text | the text becomes bytes | the same | the same | the same |
| `b` and the column of a text | an error | the text becomes bytes | the same | the text becomes bytes |
| Order | byte by byte, without a sign, and shorter ones first | the same | the same | the same |
| `decode(x, 'base64')` | bytes | `from_base64`: bytes | bytes | bytes for all of them |
| `sha256(x)` | bytes | digits as text | bytes | digits, as today |
| `length(b)` | bytes | only `octet_length` | only `octet_length` | bytes |
| `b \|\| 'x'` | bytes | text | text | bytes |

## What we do

**PostgreSQL's form is the main one,** because it's never unclear what the bytes are, and what's shown can be read again.

- **From text:** if it starts with `\x`, the rest is hexadecimal digits, and anything else there is an error. Spaces are fine between pairs, and so is another `\x`, as in `'\x00\xff'`. Without that at the start, it's the bytes of the text itself. There, `\\` is a backslash, and `\377` or `\xff` a single byte. That covers everything that PostgreSQL takes, and DuckDB's form as long as it's clear. The one trap is `'\x00ff'`, which has three bytes in DuckDB.
- **A text that isn't valid in that form is an error,** such as `\xyz` or `C:\temp`. That also goes for texts that become bytes by themselves, as in `b = s`. So the error names the value, and says that `convert_to(s, 'UTF8')` takes the text as it is, and `TRY_CAST` gives null.
- **To text:** `\x00ff41`, also in CSV and JSON, and within lists. No bytes can break that.
- **The characters of the bytes** come from `decode(b)`, as in DuckDB, or `convert_from(b, 'UTF8')`, as in PostgreSQL. It's an error if they aren't valid UTF-8. `encode(s)` and `convert_to(s, 'UTF8')` are the way back.
- **Names:** `BLOB`, `BYTEA`, `BINARY`, `VARBINARY` and `BYTES`. A length, as in `BINARY(5)`, is an error, as in DuckDB and DataFusion.
- **Functions that take it:** `length`, `octet_length`, `bit_length`, `substring`, `||`, `hex`, `encode`, `to_base64`, `md5`, `sha1` to `sha512`, `hash`, `string_agg`, and everything that takes any type, such as `min`, `coalesce`, `mode` or `array_agg`.
- **Functions that return it now:** `decode(x, 'hex')`, `decode(x, 'base64')`, `from_base64`, `unhex` and `from_hex`. They returned text because there was no such type.
- **Everything else is an error** that says how to get a text, such as `upper(b)` or `b LIKE 'a%'`. So are casts to and from other types. PostgreSQL and DataFusion can cast numbers, but one of them starts with the highest byte, and the other one with the lowest.

- **Writing a `BLOB` to Parquet and reading it again gives a text,** because bytes without a label are read as text. For files that we wrote ourselves, we could tell the difference, because they say who made them. That's a question for Kuba. Until then, it's in the page on [writing files](../architecture/writing-files.md).

## Where we go further

- `length`, comparing, hashes, grouping, joins and sorting use the generated code for texts. So there's nothing to catch up with.
- Making bytes of a column of texts is a kernel for the usual cases, which are only digits or no backslash at all. Only texts with escapes take a slower way. The way back is the kernel for `hex`.
- Whether bytes are valid UTF-8 is a kernel, too, for `decode`.

## Steps

1. **The type:** literals, casts, comparing, how it's shown, and tests for keys, sorting, lists, structs and going to disk, also with zeros and empty ones.
2. **Functions.**
3. **Files:** bytes with a fixed length in Parquet, and `COPY` to Parquet, CSV and JSON.

## Results

- **Steps 1 and 2 are done.** 43 queries give the same for bytes as for texts with the same bytes, in 17 ways to run them, also on disk. `scripts/semantics/differences.py` has bytes as one more type, and finds nothing where all others agree and we don't.
