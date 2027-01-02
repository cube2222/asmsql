# The type `UUID`

So far, a UUID is a text with 36 characters. So `id = 'ABCD...'` with large letters silently finds nothing, and all files and PostgreSQL have to be turned into text while reading.

## What others do

- **PostgreSQL** has 16 bytes with a type of their own. A text can have any case, `{}` around it, and a hyphen after any four digits. Next to a constant text, that's read as a UUID, and is an error if it isn't one. Next to a column with texts, it's always an error. `||` and `concat` take one, and functions of text don't.
- **DuckDB** has a number with 128 bits. It does the same, but takes a hyphen anywhere, compares a UUID with a column of texts by casting these, and has casts from and to `BLOB`.
- **DataFusion** has no such type. `uuid()` is a text, and a column in Parquet is 16 bytes.

## How it's stored

**As 16 bytes, like a `BLOB`.** The order of the bytes is the one of UUIDs and of their texts. Parquet, Vortex and PostgreSQL have them like this, so values stay where they are in the file. Statistics, Bloom filters, dictionaries, lists, sorting and writing to disk work as for any bytes.

**Two numbers with 64 bits would be faster as keys,** as measured with 10M rows in Parquet, in ms, on 8 cores:

| | Text, as before | 16 bytes | Two numbers | DuckDB |
| --- | ---: | ---: | ---: | ---: |
| `GROUP BY`, 10M groups | 41 | 37 | 27 | 130 |
| `GROUP BY`, 1M groups | 46 | 39 | 26 | 144 |
| `GROUP BY`, 1,000 groups in a dictionary | 8 | 8 | 11 | 44 |
| Join of 1M with 10M | 63 | 45 | 36 | 140 |
| Join of 10M with 10M | 106 | 84 | 73 | 185 |
| `ORDER BY` | 63 | 53 | 24 | 269 |

But as columns, they would need changes in each format, and would lose dictionaries, and conditions that go to files and servers. So a UUID is 16 bytes everywhere, and at most the keys of a hash table or a sort become two numbers.

## Steps

1. The type, its casts and functions, in results, `COPY`, Parquet, Vortex and PostgreSQL, with tests.
2. Measure. Then try two numbers for keys, where no dictionary is lost.
3. Notes, and delete this.
