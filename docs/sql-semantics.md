# Where SQL engines disagree

What PostgreSQL, DuckDB, DataFusion and we do where SQL leaves room, or where engines ignore the standard.

- **Kuba's decisions** are in [clarifications.md](clarifications.md#what-sql-means). Everything else here is our own choice, and can change.
- **A cell in bold** means that a query from PostgreSQL runs with us as well, but quietly returns something else.
- **Tried with** PostgreSQL 18.7 (locale `C.UTF-8`), DuckDB 2.0.1 and DataFusion 56.0.0. `scripts/semantics/compare.py` runs most of it in all four, last on 2026-12-28. What needs special files was tried by hand on 2026-12-24.
- **Where another engine is simply wrong,** it's in the [list of bugs](other_engine_bugs.md).

## Order and names

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `ORDER BY x DESC`, nulls | **First** | Last | First | Last |
| Rows without `ORDER BY` | Not tested | Order of the file | Any | Order of the file |
| An alias that's also a column, in `ORDER BY x + 1` | Column | Column | Alias | Column |
| A subquery in `FROM` with `ORDER BY` | Keeps it | Keeps it | Ignores it | Keeps it |
| `row_number() OVER ()` over such a subquery | Goes by it | Goes by it | Ignores it | Goes by it |
| `ORDER BY -1` | Error | Error | Ignored | Error |
| `ORDER BY ALL` | Error | Works | Error | Works |
| `LIMIT 1.7`, `LIMIT '1'` | Works | Works | Error | Works |
| `ORDER BY x FETCH FIRST 3 ROWS WITH TIES` | Works | Error | Error | Like PostgreSQL |
| `FETCH FIRST 10 PERCENT ROWS ONLY` | Error | Error | Error | Error |
| `SELECT DISTINCT a ... ORDER BY b` | Error | Picks one of the rows | Error | Error |
| `SELECT x FROM (SELECT 1 AS x, 2 AS x)` | Error | The first one | Error | The first one |
| Two columns with the same name in a result | Works | Works | Error | Works |

- **Nulls last, in both directions:** `ORDER BY x DESC LIMIT 10` should return the ten largest values, and not ten nulls.
- **Rows in the order of the file:** people expect the first 10 lines from `LIMIT 10`, and the same query should always return the same rows.

**Names from the same `SELECT`:**

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `SELECT a + 1 AS b, b * 2`, also in `WHERE`, aggregates, window functions and subqueries | Error | Works | Error | Works |
| The same if a table has a column `b` | The column | The column | The column | The column |
| The same if only the query around it has one | The column | The new `b` | The column | The column |
| The same in a `WITH` or a view, if only the query that uses it has one | Error | The new `b` | Error | The new `b` |
| `SELECT b * 2, a + 1 AS b` | Error | Error | Error | Error |
| `SELECT (SELECT ...) AS b, b * 2` | Error | Error | Error | Works |
| `GROUP BY b + 1` | Error | Error | Works | Works |
| `SELECT a AS b, -a AS b`, what `b` is in the rest of the query | Error | The last one | Error | The last one |

- **It makes no difference how the letters of a name are written,** also for tables that a program adds.
- **File names don't need quotes if they're simple,** as in DuckDB: `FROM orders.parquet` is the same as `FROM 'orders.parquet'`, and its columns can be called `orders.price`. That also goes for `logs.csv.gz`, and for `order.csv`, which is an error in DuckDB. Names with a `-`, `/` or `*`, or with a digit at the start, need quotes.
  - **A view or a name from `WITH` that's called `"orders.parquet"` comes before the file,** with and without quotes. In DuckDB, that's only so with quotes. One that's called `orders` is something else.
- **Words such as `sort`, `start`, `view`, `values` and `interval` can be names,** also without `AS`, as in PostgreSQL and DuckDB.
- **`LIMIT` and `OFFSET` can be calculated,** also from subqueries, and are rounded: `LIMIT (SELECT count(*) FROM t) / 10`, and `LIMIT 2.5` returns 3 rows, as in PostgreSQL and DuckDB.
- **A column always comes before such a name,** because that's what it means in standard SQL. So a query from PostgreSQL returns the same with us.

**Columns and groups:**

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `* EXCLUDE (b)` if several tables have a `b` | - | Leaves out all of them | Error | Like DuckDB |
| `* REPLACE (0 AS b)` if several tables have a `b` | - | Replaces one, and drops the other | Error | Error |
| `* REPLACE (0 AS z)` without a column `z` | - | Error | Ignored | Error |
| `* RENAME (y AS z)` without a column `y` | - | Ignored | No `RENAME` | Error |
| `* ILIKE 'a%'` | - | Works | Ignored | Works |
| `HAVING max(COLUMNS(*)) > 0` | - | Error | - | Works, if it's true for all of them |
| `SELECT a, a + sum(b) ... GROUP BY ALL` | - | Error | Works | Works |
| `SELECT 5, sum(b) ... GROUP BY ALL` without any rows | - | One row | No rows | No rows |
| `SELECT 5 ... GROUP BY ALL` | - | A row for each row | One row | One row |
| `GROUP BY ALL` with a window function | - | Error, unless it has an aggregate | The same | Works |

- **`GROUP BY ALL` is the same as writing down everything that has neither an aggregate nor a window function.** That includes constants.

## Numbers

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `5 / 2` | **2** | 2.5 | 2 | 2.5 |
| `1 / 0` | Error | Infinity | Error | Infinity |
| `5 // 2`, `1 // 0` | Error | 2, error | Error | 2, error |
| `INTEGER + INTEGER` that overflows | Error | Error | Wraps around | Error |
| A sum of integers beyond 64 bits | Works, without a limit | 128 bits | Wraps around | Error |
| A sum of decimals with more than 38 digits | Works, without a limit | Error | Wraps around | Error |
| `sum(x + 5)`, if `x + 5` overflows | Error | Exact in some cases | 64 bits | Exact |
| `avg` of a decimal | Decimal | Float | Decimal with four more digits | Float |
| A decimal divided by a decimal | Decimal | Float | Decimal | Float |
| `1.5` | Decimal | Decimal | Float | Decimal |
| `INTEGER + 1` | `INTEGER` | `INTEGER` | 64 bits | `INTEGER` |
| `DECIMAL(15, 2)` times itself | All digits | An error above 18 digits | 31 digits | 30 digits |
| `12345678901234567890.5` | Decimal | Decimal | Float | Decimal |
| 1.2345 as `DECIMAL(38, 4)`, in a `UNION` with a `DECIMAL(38, 0)` | 1.2345 | **1** | 1.2345 | 1.2345 |
| A constant with more than 38 digits | Decimal | Float, or a whole number of any size | Float | Float |
| Casting the float 1e30 to `DECIMAL(38, 0)` | 10^30 | 1000000000000000019884624838656 | The same | The same |
| `2 ^ 3` | 8 | 8 | 1, as it's `XOR` | 8 |
| `log(2, 8)` | 3 | 3 | 3 | 3 |
| `log(1, 8)`, `log(0, 8)` | Error | Infinity, 0 | Infinity, 0 | Infinity, 0 |
| The root or logarithm of -1 | Error | `NaN` | Error, `NaN` | Error |
| `ln(0)`, `power(0, -1)` | Error | -Infinity, infinity | -Infinity, error | -Infinity, infinity |
| `sin('inf')`, `asin(2)`, `acosh(0.5)`, `atanh(1.5)` | Error | `NaN` | `NaN` | Error |
| `cot(0)`, `atanh(1)` | Infinity | Infinity | Infinity | Infinity |
| `sin(1e300)` | -0.8178819121159085 | The same | The same | The same |
| `cbrt(27)` | 3.0000000000000004 | 3.0000000000000004 | 3 | 3 |
| `degrees(1e308)` | Error | Infinity | Infinity | Infinity |
| `gcd(4.0, 6.0)` | 2.0 | Error | Error | Error |
| `gcd` of the smallest `BIGINT` and 0 | Error | Error | Error | Error |
| `lcm(2147483647, 2)` | Error | 4294967294 | 4294967294 | 4294967294 |
| `factorial(33)`, `factorial(34)` | Works, without a limit | Works, error | Error from 21 on | Works, error |
| `floor(9007199254740993)` | Float, ends in 2 | The same | The same | The same |
| `trunc(9007199254740993)` | Float, ends in 2 | Whole number, exact | Float | Whole number, exact |
| `median` of the decimals 1.5, 2.5, 4.0 and 9.0 | 3.25, with `percentile_cont` | 3.2, a decimal | 3.25 | 3.25, a float |
| `percentile_disc(0.07)` of 1 to 100 | 8, because of rounding | 7 | - | 7 |
| `percentile_cont(0.9)` of 1, 2, 4 and 10 | 8.200000000000001 | The same | - | 8.2 |
| A fraction above 1, or below 0 | Error | Error above 1. -0.3 counts from the end | Error | Error |
| Several quantiles without any rows, as a list | Null | Null | - | Null |
| `mode`, two values that come equally often | The first one in its order | Any, without an order | - | Any. Today, it's the first one in its order, but that's no promise |
| `histogram(x)` | Error | A map from each value to its count | Error | Like DuckDB, but not for lists and structs |
| `approx_top_k(x, 3)` | Error | About the three values that come most often | Error | Exactly these. With the same count, the smaller value comes first |
| `entropy(x)`, `skewness(x)`, `kurtosis(x)`, `kurtosis_pop(x)`, `geomean(x)` | Error | Work | Error | Like DuckDB, but `entropy` and `geomean` not with `DISTINCT` |
| `corr`, if one side is always the same | Null | `NaN` | Null | Null |
| `regr_r2`, if only `y` is always the same | 1 | 1 | Null | 1 |
| `approx_quantile` | - | Approximate | Approximate, with another name | Exact with groups, or below 134M rows. Otherwise, it's from a random sample of at least 64,000 values |
| `approx_count_distinct` | - | Approximate | Approximate, with another name | Exact with groups, or below 8M rows. Otherwise, the usual error is 0.81% |
| `0x1F`, `0b101` | 31, 5 | 0, with the names `x1F` and `b101` | `1f`, 0 | 31, 5 |
| `5::HUGEINT` | Error | A whole number with 128 bits | Error | `DECIMAL(38, 0)`, so the largest ones don't fit. `//` works, also for other decimals without digits after the point |
| `try(x::INTEGER)`, `try(x + 1)` | Error | Null instead of an error, for nearly all functions | Error | Like DuckDB, but only for casts, `strptime` and sums of whole numbers |
| `max(x, 3)`, `min(x, 3)`, `arg_max(a, x, 3)` and `arg_min(a, x, 3)` | Error | A list of the best values | Error | Like DuckDB |
| `array_agg(x ORDER BY y LIMIT 3)`, from BigQuery | Error | Error | Error | The first three |
| `hex(255)`, `to_hex(255)` | Error, `ff` | `FF`, `FF` | Error, `ff` | `FF`, `ff` |
| `format('%s of %s', a, b)` | Works, with nulls as empty texts | Leaves the `%s` as they are | Error | Like PostgreSQL, for a constant format without other kinds of `%` |
| `format('{} of {:,.2f}', a, b)`, `printf('%05d', a)` | Error | Works | Error | Like DuckDB, for a constant format and the usual kinds |
| `isnan(x)`, `isinf(x)` | Error | Works | Only `isnan` | Works |
| `make_interval(days => 10)` | Works | Error | Error | Works |
| `sha1(s)`, `strip_accents(s)` | Error | Works | Error | Works |
| `true = 1` | Error | Works | Error | Error |
| `sum` of true and false | Error | Counts what's true | Error | Counts what's true |

- **The math functions are at most 0.78 units of the last digit away from the exact result.** 0.5 would be the closest float, which most of them are. Other engines use the C library, so the last digit can be different.
- **`hash(x)`** is a `UBIGINT` with 64 bits, as in DuckDB, but with other values. Null has a hash as well, in both.
- **`/` and `avg` return floats,** because `1 / 3` has no exact decimal form. So there's infinity, too. The sum below an average stays exact until the end.
- **A quantile goes by the fraction as it's written.** With floats, 0.07 * 100 is a bit more than 7, so PostgreSQL takes the 8th value.
- **`approx_quantile` has the type of the values,** as in DuckDB. So the one between 2 and 4 is 3, and between 1 and 2 it's 2.
- **`1.5` is a decimal,** so `BETWEEN 0.05 AND 0.07` includes the right rows. That's also cheap: our decimals are 32 or 64-bit integers, the constant is converted once, and sums can be split between threads.
- **Decimals have up to 38 digits,** also constants, casts, products and columns of Parquet files. If the values fit in 64 bits, they still [take only that](architecture/overview.md#what-a-value-looks-like). What needs more than 38 digits is an error.
- **In a comparison, constants move to the other side.** So `x + 1 < 5` becomes `x < 4`, and `x * 8 < 10` becomes `x <= 1`. Neither can overflow. That's only for whole numbers.

**Integers of other sizes, and bits:**

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Unsigned types | None | 8 to 128 bits | 8 to 64 bits | 8 to 64 bits |
| `70000::SMALLINT`, `-1::UBIGINT` | Error | Error | Error | Error |
| `SMALLINT + SMALLINT` | `SMALLINT` | `SMALLINT` | `SMALLINT` | `SMALLINT` |
| The same beyond 16 bits | Error | Error | Wraps around | Error |
| `SMALLINT + 1` | `INTEGER` | `SMALLINT` | `BIGINT` | `INTEGER` |
| `UTINYINT + UTINYINT` | - | `UTINYINT` | `UTINYINT` | `INTEGER` |
| 1 - 2, both `UINTEGER` | - | Error | Wraps around | -1 |
| 1 - 2, both `UBIGINT` | - | Error | Wraps around | -1 |
| `UBIGINT` with `BIGINT` | - | 128 bits | `DECIMAL(21, 0)` | `DECIMAL(21, 0)` |
| A sum of `UBIGINT` | - | 128 bits | `UBIGINT` | `DECIMAL(38, 0)` |
| The constant 2^63 | Decimal | 128 bits | `UBIGINT` | `UBIGINT` |
| 2^63 in CSV and JSON files | - | 128 bits | Text, float | `UBIGINT`, or a float next to negative numbers |
| `1 << 31` | -2147483648 | Error | 2147483648 | 2147483648 |
| `1::BIGINT << 63` | The smallest number | Error | The smallest number | Error |
| `1::BIGINT << 64` | 1 | Error | 1 | Error |
| `-1 << 1` | -2 | Error | -2 | -2 |
| `-8::BIGINT >> 64` | -8 | 0 | -8 | -1 |
| `8 >> -1` | 0 | 0 | 0 | 0 |
| `1 \| 2 & 4` | 0 | 0 | 1 | 0 |
| `~1 + 1` | -3 | -3 | No `~` | -3 |
| `5.0 & 3` | Error | Error | 1 | Error |
| `5 # 3`, `xor(5, 3)` | 6, no such function | Error, 6 | Neither | 6, 6 |

- **`TINYINT` and `SMALLINT` stay what they are where all others agree on that:** in calculations with each other, in `min`, `lag`, `CASE`, lists and structs, and in Parquet files. Where they disagree, the result is an `INTEGER`, so nothing fails without need: next to constants, and for `round`, `sign` and `bit_count`.
- **Unsigned integers become signed ones in calculations,** so nothing fails below 0: `UTINYINT` and `USMALLINT` an `INTEGER`, and `UINTEGER` a `BIGINT`.
- **To calculate with a `UBIGINT`, it becomes a decimal,** so nothing wraps around, and negative results are fine. `%` and `//` with a positive constant stay in 64 bits, and return a `BIGINT`.
- **Bits that get lost with `<<` are an error,** like any other result that's too large. `>>` is a division that's rounded down, however far it goes.
- **All operators for bits have the same priority,** after `+` and before `||`.

## Floats

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `x = 0.1` for a `FLOAT` | **Never true** | True for 0.1 | Never true | True for 0.1 |
| `FLOAT + 1.5` | `DOUBLE` | `FLOAT` | `DOUBLE` | `FLOAT` |
| `round(2.5)` | **2** | 3 | 3 | 3 |
| Casting 2.5 and 1.5 to whole numbers | 2, 2 | 2, 2 | 2, 1 | 2, 2 |
| The same from decimals | 3, 2 | 3, 2 | 2, 1 | 3, 2 |
| A float that gets too large | Error | Infinity | Infinity | Infinity |
| `CAST(1e300 AS FLOAT)` | Error | Error | Infinity | Error |
| `TRY_CAST(1e300 AS FLOAT)` | - | Null | Infinity | Null |
| A group of -0 and 0 | -0, which came first | -0, which came first | 0 | 0 |

- **`NaN` is equal to itself and larger than everything else,** in all of them. In DataFusion, one with a minus sign is smaller than everything else.
- **`NaN` in files from PyArrow:** it's missing in the footer. So `x > 100` can skip a row group that has one, as in DuckDB and DataFusion. We only trust the footer for filters, so `max` and `ORDER BY` still find it, which the other two can miss.
- **Sums can change between runs in the last digits,** because threads add up values in another order. In 8 runs, DuckDB returned 8 different sums, and DataFusion 2.

## Text

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `'a%b' LIKE 'a\%b'` | True | False | True | True |
| `'a\' LIKE 'a\'`, a pattern that ends with a backslash | Error | True | True | True |
| The same with the character from `ESCAPE` | Error, if the text matches up to there | The same | No `ESCAPE` | Error |
| `'ab' ~ 'a' \|\| 'b'` | **`trueb`** | True | True | True |
| `s LIKE ANY (ARRAY['a%', '%b'])`, `s NOT LIKE ALL (...)` | Works | Error | Error | Works, also with `SOME` |
| `s LIKE ANY ('a%', '%b')`, from Snowflake and BigQuery | Error | Error | Error | Works |
| `s NOT LIKE ANY (...)` | True if one of them doesn't match | Error | Error | Like PostgreSQL |
| `s GLOB '*.cs[vV]'` | Error | Works | Error | Works for constants |
| `s LIKE 'a%' = true` | Works | Works | Error | Works |
| `'İ' ILIKE 'i'` | True | True | False | True |
| `'ς' ILIKE 'Σ'`, `'ſ' ILIKE 's'` | False | False | True | False |
| `upper('ß')` | **`ß`** | `ẞ` | `SS` | `ẞ` |
| `trim` of a space that prevents a line break | Stays | Removed | Stays | Stays |
| `substring('hello' FROM -1 FOR 4)` | **`he`** | `o` | `he` | `o` |
| `substring` with a negative length | Error | What's before the start | Error | Error |
| `'2.5'::INTEGER` | Error | 3 | Error | 3 |
| Comparing a column of texts with a number | Error | Works | Works | Error |
| Text next to a number in `UNION` | Error | Both are text | Both are text | Both are text |
| Text next to a number in `CASE` | Error | Error | Both are text | Error |
| `.5` as text | `0.5` | `.5` | `0.5` | `0.5` |
| `'1_000'::INTEGER` | 1000 | 1000 | Error | Error |
| `' true '::BOOLEAN` | Works | Error | Works | Works |
| `'abc' SIMILAR TO 'a%'` | True | **False** | True | True |
| `E'\u00e4'` | `ä` | `u00e4` | `ä` | `ä` |
| `chr(0)` | Error | A character | A character | Error |
| `overlay('abc' PLACING 'x' FROM 0)` | Error | `xabc` | Error | Error |
| `overlay('abcdef' PLACING 'x' FROM 2 FOR -1)` | `axabcdef` | `axcdef` | `axabcdef` | `axabcdef` |
| `octet_length('é')` | 2 | Error | 2 | 2 |
| `sha256('abc')` | Bytes, and only takes such | Text | Bytes | Text |
| `sha512('abc')`, `sha224`, `sha384` | Bytes | None | Text | Text |
| `encode(sha256('abc'), 'hex')` | The digits | Error | The digits | The digits |
| `encode('ab', 'base64')` | `YWI=`, only takes bytes, and with a line break after 76 characters | None, `to_base64` | `YWI` | `YWI=`, both names |
| `decode('YWI', 'base64')`, without the `=` | Error | Error, as `from_base64` | Works | Error |
| `levenshtein('kitten', 'sitting')` | 3, in an extension | 3 | 3 | 3 |
| `'abc' ^@ 'ab'` | True | True | Error | True |
| `split_part('a,,b', '', 1)` | `a,,b` | `a` | `a,,b` | `a,,b` |
| `string_agg(DISTINCT x, ',')` | **Sorted** | Any order | Any order | In the order they first come |
| `string_agg` of numbers | Error | Works | Works | Works |
| `string_agg` without a separator | Error | A comma | Error | Error |
| `string_agg` with a null as the separator | None | Returns null | None | None |
| `string_agg` with a column as the separator | Works | Error | Error | Error |

- **`ILIKE`:** two characters match if they have the same lowercase.
- **Patterns that are calculated** mean the same as constants. In all of them, a value in a pattern can have wildcards in it, so for `'%' || x || '%'` with `x = '50%'`, `500` matches. `contains(s, x)` takes `x` as it is.
- **`SIMILAR TO`** is standard SQL: `%` and `_` as in `LIKE`, and `|`, `*`, `+`, `?`, `{2,3}`, `()` and `[a-z]` as in regular expressions. It's always about all of the text. In DuckDB, the pattern is just a regular expression, so `.` stands for any character there, and `%` for itself.
- **`~` and `LIKE` are equally strong** for us, and come before `=` but after `||`. For PostgreSQL, `~` comes before `||`.
- **Text that isn't valid UTF-8** can give any result, as long as it's safe.

## Bytes

They agree on how bytes are compared: one after the other, from 0 to 255, and shorter ones first. For everything else, asked on 2026-12-31:

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Name of the type | `BYTEA` | `BLOB`, `BYTEA`, `BINARY`, `VARBINARY` | The same, and `BYTES` | All of these |
| `BINARY(5)` | No such type | Error | Error | Error |
| How many bytes `'\x00ff'::BYTEA` has | 2 | **3** | **6**, the text itself | 2 |
| `'\x00\xff'` | Error | 2 bytes | 8 bytes | 2 bytes |
| `'\000\377'`, `'a\\b'` | 2 and 3 bytes | Error | 8 and 4 bytes | Like PostgreSQL |
| `'aü'` | 3 bytes | Error | 3 bytes | 3 bytes |
| `'C:\temp'` | Error | Error | The text itself | Error |
| `X'00ff'` | A `BIT` | Bytes | Bytes | Bytes |
| How 0, 255 and `A` look | `\x00ff41` | `\x00\xFFA` | `00ff41` | Like PostgreSQL |
| The same as a cast to text | `\x00ff41` | `\x00\xFFA` | Error, unless it's valid UTF-8 | Like PostgreSQL |
| In a list | `{"\\x00ff41"}` | `['\\x00\\xFFA']` | `[00ff41]` | `[\x00ff41]` |
| As text, going by the characters | `convert_from(b, 'UTF8')` | `decode(b)` | `b::VARCHAR` | The first two |
| From text, as it is | `convert_to(s, 'UTF8')` | `encode(s)` | `s::BYTEA` | The first two |
| `b = '\x41'`, or `UNION` with such a text | The text becomes bytes | The same | The same | The same |
| `b = s` with a column | Error | The text becomes bytes | The same | The same |
| `b \|\| 'x'` | Bytes | Text | Text | Bytes |
| `b \|\| s` with a column | Text, with the digits of `b` | Text | Text | Like PostgreSQL |
| `concat(b, 'x')` | Text | Text | Text | Text |
| `length(b)`, `substring(b, 2, 1)` | In bytes | Error, only `octet_length` | The same | In bytes |
| `string_agg(b, ',')` | Bytes | Text | Text | Bytes |
| `decode(x, 'base64')`, `decode(x, 'hex')` | Bytes | `from_base64`, `unhex`: bytes | Bytes | Bytes, with all names |
| `upper(b)`, `trim(b)`, `b ~ 'x'` | Error, apart from `trim` | Error | Error | Error |
| `b LIKE 'A%'` | Works | Error | Works | Error |
| `1234::BYTEA` | `\x000004d2` | Error | **`d204000000000000`** | Error |

- **PostgreSQL's form is the main one,** because it's never unclear what the bytes are, and what's shown can be read again. DuckDB's works as well wherever it can't mean anything else. The one trap is `'\x00ff'`.
- **A text that isn't valid in that form is an error,** also if it becomes bytes by itself, as in `b = s`. `convert_to(s, 'UTF8')` takes it as it is, and `TRY_CAST` gives null.
- **`substring` with a negative start** counts from the end, as for texts. In PostgreSQL, these are bytes before the first one.
- **Not built, because hardly anybody needs it:** casts from and to numbers, `get_byte`, `position`, `overlay` and `trim` of bytes, and `encode(b, 'escape')`. PostgreSQL has all of them.

## UUIDs

They are 16 bytes, in the order of the texts that stand for them. Asked on 2027-01-02:

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| The type `UUID` | Yes | Yes | No, they're texts, or 16 bytes from a Parquet file | Yes |
| How a text can look | Any case, `{}` around it, a hyphen after any four digits or none | The same, but with hyphens anywhere | - | Like PostgreSQL |
| How they're printed | Small letters, with hyphens | The same | The same | The same |
| `id = 'A0EE...'`, `IN`, `UNION` or `CASE` with such a text | The text becomes a UUID, or it's an error | The same. In `IN`, a wrong one doesn't matter if another one is found | - | Like PostgreSQL |
| `id = s` with a column | Error | The text becomes a UUID | - | Like DuckDB |
| `CASE` or `coalesce` with a column of texts | Error | Error | - | The text becomes a UUID |
| `id \|\| 'x'`, `concat(id, 'x')` | Text | Text | - | Text |
| `upper(id)`, `length(id)`, `id LIKE 'a%'`, `id ~ 'a'` | Error | Error | - | Error, which says that `id::VARCHAR` works |
| From and to `BLOB` | Error | Works | - | Works, and other than 16 bytes are an error |
| `min(id)` | Error | Works | - | Works |
| `uuid_extract_version(id)` | `SMALLINT`, and null if the UUID isn't one of the standard | `UINTEGER`, never null, and [wrong from 10 on](other_engine_bugs.md#uuid_extract_version-is-wrong-from-10-on) | - | Like PostgreSQL |
| `uuid_extract_timestamp(id)` | For versions 1 and 7, and otherwise null | Only for version 7, and otherwise an error | - | Like PostgreSQL |
| `uuidv7()` | The time of each call, always larger than the one before | The time of each call | - | The time when the statement started, which all of its rows share |

- **CSV and JSON files only have texts,** so columns with UUIDs stay texts there, unless the query says otherwise: `id::UUID`, or `columns = {'id': 'UUID'}`. Then it also doesn't matter how they're written.
- **`uuid_string()` and `generate_uuid()`** return texts, as in Snowflake and BigQuery.

## Numbers as text

Only PostgreSQL has `to_char` for numbers, and we return exactly the same for everything that we support. We've compared 5,400 combinations of formats and numbers.

- **Supported:** `9`, `0`, `.` or `D`, `,` or `G`, `S`, `MI`, `FM` at the start, texts in quotes, and any other character, such as `%`, `$` or `€`. A `%` doesn't multiply by 100.
- **Errors here:** `L`, `PL`, `SG`, `PR`, `RN`, `TH`, `V` and `EEEE`. A format also needs a digit before the point, and another one after it if there's a point. Without these, PostgreSQL only returns `#`, or leaves out everything after the point.
- **`width_bucket(x, low, high, count)`** is as in PostgreSQL, too. The ends of the parts are exact for whole numbers and decimals, and not for floats. So 0.29 is in the 30th of 100 parts as a decimal, and in the 29th as a float.

## Regular expressions

We follow RE2, as DuckDB does, with two exceptions: letters are about Unicode, and `\B` never matches in the middle of a character.

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `\w`, `\d`, `\s` and `\b` | Unicode, depends on the locale | ASCII | Unicode | Unicode |
| `regexp_extract`, a group that the pattern doesn't have | - | `''` | Not tested | Error |
| The same, a group that matched nothing | - | `''` | Not tested | `''` |
| `regexp_replace('aaa', 'a*', 'X', 'g')` | `XX` | `X` | `X` | `X` |
| `regexp_count('aaa', 'a*')` | 2 | - | 1 | 1 |
| `\m`, `\M`, `\y`, `\Y` | The start and the end of a word, both of them, and neither | Error | Error | As in PostgreSQL |
| `\Z` | The end of the text | Error | Error | As in PostgreSQL |
| `regexp_split_to_array('axxbc', 'x*')` | `a`, `b`, `c` | `a`, an empty text, `b`, `c` | - | `a`, `b`, `c` |
| `substring(s FROM 'a(b)?')` | What the group matched, or the whole match without any group. Null if there's nothing | Error | Error | As in PostgreSQL |
| `regexp_match(s, 'a(b)?')` | A list with the groups, where null is one that matched nothing. Null without a match | - | The same | The same |
| `regexp_extract_all('baac', 'a*')` | - | An empty text, `aa`, and two empty ones | - | An empty text, `aa`, and an empty one |

- **With ASCII, replacing `\w+` in `Müller` by `#` gives `#ü#`,** which is hardly ever what somebody wants. `[[:alpha:]]` is still ASCII, as everywhere.
- **A broken pattern is an error right away if it's a constant.** If it's calculated, it's only one for rows that need it, like any other calculation.
- **ASCII:** [RE2](https://github.com/google/re2/blob/main/doc/syntax.txt), which [ClickHouse](https://clickhouse.com/docs/sql-reference/functions/string-search-functions) uses as well, and [Go](https://github.com/golang/go/blob/master/src/regexp/syntax/doc.go). **Unicode:** [Rust](https://docs.rs/regex/latest/regex/) and Python 3. [PostgreSQL](https://www.postgresql.org/docs/current/functions-matching.html) goes by the locale.

## Dates and timestamps

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `DATE + INTERVAL '1' MONTH` | Timestamp | Timestamp | Date | Date |
| `DATE + INTERVAL '5' HOUR` | Timestamp | Timestamp | Date, without the time | Timestamp |
| `DATE '2024-01-01' + INTERVAL '300000 years'` | Error | Error | Error | Error |
| The last `DATE` | 5874897-12-31 | 5881580-07-10 | 262142-12-31 | 5881580-07-10 |
| The last `TIMESTAMP` | 294276-12-31 | 294247-01-10 | 2262-04-11, because it has nanoseconds | 294247-01-10 |
| `CAST(15901 AS DATE)`, a date plus a `BIGINT` | Error | Error | Works | Works |
| `'2024-01-31 10:00:00+02:00'::TIMESTAMP` | 10:00 | 10:00 | **08:00, in UTC** | 10:00 |
| `'2024-01-31 24:00:00'` | Works | Works | Error | Error |
| `'10000-02-29'::DATE` | Works | Works | **Error** | Works |
| `'0044-03-15 (BC)'::DATE`, or with `BC` | Both | Only the first one | Error | Both |
| Nanoseconds in Parquet files | - | Kept | Kept | Kept, as `TIMESTAMP_NS` |
| `'20240131'::DATE` | Works | Error | Works | Works |
| `'20240131 10:20'::TIMESTAMP` | Works | Error | Error | Works |
| Nanoseconds cast to `DATE` or `TIMESTAMP` | - | Closest | Towards zero | Rounded down |

- **`(a, b) OVERLAPS (c, d)`** is as in PostgreSQL, and the two others don't have it. The ends aren't a part of the periods, `b` can also be an interval, and `a` can be later than `b`.
- **A date plus months stays a date,** because nothing in the result needs a time of day. But if there's no timestamp for the result, it's an error, as in the others, where it is one. For intervals of up to 1,000 years, that isn't checked.
- **Nanoseconds are kept,** because cutting them changes groups and comparisons. DuckDB's date functions round to microseconds first, so `date_trunc` of the last nanosecond of 1969 returns 1970 there. The old Parquet format with 96 bits stays in microseconds, as in DuckDB.
- **Casts round down,** because the last moment of a day still belongs to that day.

**Formats:**

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Writing with `%Y-%m-%d` | - | `strftime` | `to_char` | Both |
| Writing with `YYYY-MM-DD` | `to_char` | - | - | `to_char` |
| Reading with `%Y-%m-%d` | - | `strptime` | `to_date`, `to_timestamp` | All three |
| Reading with `YYYY-MM-DD` | `to_date`, `to_timestamp` | - | - | The same two |
| `2024-03-05 extra` with only the date in the format | **Works** | Error | Error | Error |
| `2024-03` with a day in the format | **March 1st** | Error | Error | Error |
| `to_char(..., 'YYYY-MM-DDTHH24:MI')` | **`2024-03-05THH24:06`** | - | - | `2024-03-05T16:06` |
| `to_char(..., 'TZ')` | `CEST` | - | - | Error, but `OF` works |
| The year for `16:06` with `%H:%M` or `HH24:MI` | 1 BC | 1900 | Error | 1900, or 1 BC |
| `69` as `%y` or `YY` | 2069 | 1969 | 2069 | 1969 as `%y`, 2069 as `YY` |
| `Z` for `%z` | - | Error | Error | Works |
| `to_char(DATE ..., 'OF')` | **In the zone of the session** | - | - | `+00` |

- **A format with a `%` is one as in C, and all others are as in PostgreSQL.** So `to_char`, `to_date` and `to_timestamp` take both.
- **A text has to fit as a whole.** PostgreSQL ignores what's missing at the end, and what comes after it, which hides mistakes. `try_strptime` returns null for texts that don't fit.
- **In PostgreSQL's formats, a separator stands for any other one,** so `2024/03/05` fits `YYYY-MM-DD`. Spaces stand for one or more in all formats. Names of months and days can have any case.
- **`TH` after a number is an ending such as `5th`,** also for us. Only in `DDTHH24`, we take the `T` as itself, because nobody wants the other thing.
- **`strptime` returns a `TIMESTAMPTZ` if the format has `%z` or `%Z`,** and a `TIMESTAMP_NS` with `%n`, as in DuckDB. `to_timestamp` always returns a `TIMESTAMPTZ`.

**Functions of dates:**

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `date_diff('month', '2024-01-31', '2024-02-01')` | Error | 1 | Error | 1 |
| `date_diff('week', ...)` from a Sunday to the next day | Error | 0 | Error | 0 |
| `date_diff('century', ...)` from 1999 to 2000 | Error | 1 | Error | 0 |
| `date_trunc('century', ...)` of 2024 | 2001 | 2000 | Error | 2001 |
| `make_date(-43, 3, 15)`, `extract(year ...)` of the same | **43 BC, -43** | 44 BC, -43 | -43, -43 | 44 BC, -43 |
| `extract(second FROM ...)` with half a second | **7.5** | 7 | 7 | 7 |
| `epoch_ms` of 1.6 ms | Error | 2 | Error | 1 |
| `time_bucket(INTERVAL '5 hours', DATE ...)` | Error | A date | Error | A timestamp |
| `date_bin` without a start | Error | Error | Starts with 1970 | Starts with 1970 |
| `strftime` with `%F`, `%R` or `%D` | Error | Error | Error | Works, as in C |
| `date_part('year', '2024-01-05')`, a string | Error | Error | Works | Works |

- **`date_diff` counts how often a new part starts,** as [DuckDB's documentation](https://duckdb.org/docs/2.0/sql/functions/date.html) says about it, too. Weeks are the exception, as in DuckDB: there, it's whole seven days between the two dates, and it doesn't matter when a week starts, or what time it is. Its documentation [says something else](other_engine_bugs.md#date_diff-doesnt-count-the-starts-of-weeks).
- **Centuries start with 1901 and 2001,** as in PostgreSQL. DuckDB agrees in `extract`, but not in `date_trunc` and `date_diff`.
- **The year before 1 is 0,** so calculating with years works. PostgreSQL goes from -1 to 1.

## Time zones

A `TIMESTAMPTZ` is a moment, and shown as the local time in the zone of the session. That's the one of the machine, unless `--time-zone` says something else. All rows below are about a session in `Europe/Warsaw`, where clocks were set back at 3:00 on 2024-10-27.

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Next to a `TIMESTAMP`, a `DATE` or text without a zone | Local time | Local time | Local time | Local time |
| 02:30 on 2024-10-27, which was there twice | The second one | The second one | Error | The second one |
| 02:30 on the day before, plus a day | The second one | The first one | [Error](other_engine_bugs.md#adding-a-day-fails-if-that-time-is-skipped-or-comes-twice) | The second one |
| `date_trunc('hour', ...)` of the first 02:30 | The first 02:00 | [The second one](other_engine_bugs.md#date_trunc-of-an-hour-thats-there-twice) | The first one | The first one |
| From 12:00 on the day before to 12:00 on that day | `1 day 01:00:00` | **`1 day`** | 25 hours | `1 day 01:00:00` |
| `date_diff('hour', ...)` of the same | - | 25 | - | 25 |
| `time_bucket(INTERVAL '1 day', ...)`, `date_bin` | 24 hours from any start | Days in UTC | Days in UTC | Days in UTC |
| The same with a zone as the last argument | - | Local days | - | Local days |
| `time_bucket(INTERVAL '6 hours', ..., 'Europe/Warsaw')` in summer | - | At 01:00, 07:00 and so on | - | At 00:00, 06:00 and so on |
| `DATE '2024-07-01' AT TIME ZONE 'America/New_York'` | 18:00 on the day before, without a zone | Midnight there | Midnight there | Midnight there |
| `'2024-07-01 12:00' AT TIME ZONE ...`, a string | A moment | Error | A local time | Error |
| `AT TIME ZONE '+02:00'` | **West of UTC** | Error | East of UTC | East of UTC |
| `AT TIME ZONE 'UTC+2'`, or `'GMT+2'` | **West of UTC** | East of UTC | Error | East of UTC |
| `AT TIME ZONE` with a column | Works | Works | Error | Error |
| `%Z` in a format | `CEST` | `Europe/Warsaw` | - | `Europe/Warsaw` |
| Parquet columns that say they are in UTC | - | `TIMESTAMPTZ` | In the zone of the file | `TIMESTAMPTZ` |
| Older ones that only have a converted type, or 96 bits | - | `TIMESTAMP` | Not tried | `TIMESTAMP` |

- **Everything about days goes by local time:** casts to a date, `extract`, `date_trunc`, `strftime`, and adding days or months. Hours and everything shorter is time that really passes, so a day can have 23 or 25 of them.
- **`time_bucket` and `date_bin` are the exception,** as in all others: without a zone, everything is in UTC, and so is a start that's given. So a day starts at 02:00 in summer there, unlike in `date_trunc`. With a zone as the last argument, days and months are the local ones, and parts of a day such as 6 hours start at local midnight as well. DuckDB's developers [say that it's on purpose](https://github.com/duckdb/duckdb/issues/17554), because TimescaleDB does the same.
- **A frame such as `RANGE INTERVAL '7 days' PRECEDING`** over moments is an error, unless the zone always has the same offset. Around a change, the start of the frame would have to move back. `INTERVAL '168 hours'` works.
- **A zone can also be an offset,** such as `'+02:00'`, `'+02'`, `'UTC+2'` or `'GMT-05:30'`, and a plus is ahead of UTC. In PostgreSQL, it's the other way around, as in POSIX. That's also what the variable `TZ` means, and names such as `Etc/GMT-2` are 2 hours ahead for everybody.
- **For years after the last entry in the files of the system,** the rule at their end counts, as for everybody else.

### Infinite dates

`'infinity'` and `'-infinity'` are after and before all other dates and timestamps, and usually stand for something that hasn't ended yet, as in `valid_to = 'infinity'`. PostgreSQL and DuckDB have them. DataFusion hasn't, and shows the ones in Parquet files as errors.

| | PostgreSQL | DuckDB | Ours |
|---|---|---|---|
| As text, `min`, `max`, comparing, sorting, casts between dates and timestamps, time zones | `infinity` | The same | The same |
| Plus or minus some days or an interval, `date_trunc`, `time_bucket` | `infinity` | The same | The same |
| `isfinite(d)` | False | False | False |
| `extract` of the month, the day or the hour | Null | Null | Null |
| `extract` of the year, the century or `epoch` | `Infinity` | Null | Null |
| `DATE 'infinity' - DATE '2024-01-01'` | Error | **2147463924** | Null |
| `TIMESTAMP 'infinity' - TIMESTAMP '2024-01-01'`, `age` | An infinite interval | Error, but null for `age` | Null |
| `date_diff`, `dayname` | - | Null | Null |
| `to_char(d, 'YYYY')`, `strftime(d, '%Y')` | Null | `infinity` | Null |
| `last_day(d)` | - | Null | `infinity` |
| `TIMESTAMP 'infinity'::TIME` | Null | Error | Null |
| `generate_series` up to infinity | Error | Error | Error |
| `'+infinity'::DATE` | Works | Error | Works |
| `'inf'::DATE` | Error | Works | Error |
| `'epoch'::DATE` | 1970-01-01 | The same | The same |
| A CSV column with `infinity` and dates | - | Dates | Dates |
| A CSV column with only `infinity` | - | Dates | Floats |

- **Whatever isn't a date or a timestamp is null if it's calculated from an infinite one,** because there's no number for it. Only a comparison knows more: `extract(year FROM d) > 2024` can be true, because it becomes a comparison of `d` with a day.
- **Intervals can't be infinite,** as in DuckDB.
- **They're stored like in DuckDB,** also in Parquet files: as the largest number of the type, and its negative.

## Intervals

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| The difference of two timestamps | `1 day 03:00:00` | The same | `PT97200S` | The same |
| `INTERVAL '26 hours'` | `26:00:00` | `26:00:00` | `26 hours` | `26:00:00` |
| `extract(hour FROM INTERVAL '26 hours')` | 26 | 26 | 26 | 26 |
| `INTERVAL '1 day' - INTERVAL '2 hours'` | `1 day -02:00:00` | The same | `1 days -2 hours` | `1 day -02:00:00` |
| `SELECT INTERVAL '14 months'`, `SELECT age(...)` | Works | Works | Only the first one | Works |
| `INTERVAL '1' MONTH = INTERVAL '30' DAY` | True | True | False | True |
| `sum` of intervals | Works | Error | Works | Works |
| The same of two differences of timestamps, 20 and 34 hours | `1 day 30:00:00` | Error | `PT194400S` | `2 days 06:00:00` |
| `t + (u - t)` where clocks change in between | **An hour off** | `u` | `u` | `u` |
| `INTERVAL '178956970 years'` | Works | Works | Works | Works |
| `INTERVAL '178956971 years'`, or 2^31 months or days | Error | Error | Error | Error |
| `INTERVAL '1 day' * 2.5` | Works | Works | Error | Works |
| `'1h30m'::INTERVAL` | Works | Works | Error | Works |
| `'P1DT12H'`, `'3 10:20:30'` and `'1 day, 2:03:04'` as intervals | Works | Error | Error | Works |
| `'5'::INTERVAL` | 5 seconds | 5 seconds | **5 months** | 5 seconds |

- **An interval has months, days and time,** as in all others, and is printed the way it was written or calculated. If only its length matters, a month has 30 days and a day 24 hours: for comparing, joining, grouping and sorting. So `DISTINCT` returns one row for 24 hours and 1 day, as in PostgreSQL and DuckDB, and it can be either of them.
- **The sum of differences between timestamps** is split into days and time again, because it's a single number in here. The others add the days and the time on their own. The length is the same.
- **Months and days have 32 bits each,** as in all others, and the time has 64. So the length can need more than 64 bits, from about 292,000 years on. How that works is in the [notes](research/20261228-dates-and-times.md#long-intervals).
- **Multiplying and dividing** goes by the parts. What's left of a month becomes days, and what's left of a day becomes time, so `INTERVAL '1 month' * 1.5` is `1 month 15 days`.
- **Not possible:** `RANGE` frames over intervals that are longer than 292,000 years, comparing or grouping lists of intervals that have more than days or more than time, `UNION` without `ALL` in a recursion with such intervals, and `mode`, `sum(DISTINCT ...)` and `array_agg(DISTINCT ...)` of them. All of these would have to see that `1 month` and `30 days` are the same.

## Times of a day

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `TIME '24:00:00'` | Works, after all others | The same | **Error** | Works, after all others |
| `TIME '23:00' + INTERVAL '2 hours'` | `01:00:00` | `01:00:00` | `01:00:00` | `01:00:00` |
| `TIME '24:00' + INTERVAL '0 hours'` | `00:00:00` | `00:00:00` | Error | `00:00:00` |
| `TIME '08:30' - TIME '10:00'` | `-01:30:00` | **Error** | `-1 hours -30 mins` | `-01:30:00` |
| `DATE '2024-03-05' + TIME '10:00'` | A timestamp | The same | The same | The same |
| `TIMESTAMP ... + TIME '10:00'` | Works | Error | Error | Works |
| `'2024-03-05 10:20'::TIME` | `10:20:00` | `10:20:00` | Error | `10:20:00` |
| `'10:20+02'::TIME` | `10:20:00` | Error | Error | `10:20:00` |
| `'10:20 pm'::TIME` | `22:20:00` | Error | `22:20:00` | Error |
| `TIME '10:20:30.1234567'` | Rounded | Cut off | Kept | Kept, as `TIME_NS` |
| `'10:20:30.1234567'::TIME` | Rounded | Cut off | Kept | Cut off |
| Calculating with `TIME_NS` | - | Error, also next to `TIME` | Works | Works |
| `TIME_NS '10:20:30.1234567'::TIME` | - | Rounded | - | Cut off, as for timestamps |
| A `TIMESTAMPTZ` as `TIME` | In the zone of the session | Error | In the zone of the session | In the zone of the session |
| `date_trunc('hour', TIME ...)` | An interval | Error | A time | A time |
| `strftime`, `to_char` | Works | Error | - | Works |
| `avg` | An interval | A time | Error | A time |
| `current_time` | With a time zone | With a time zone | Without | Without |
| `TIMETZ` | Works | Works | Error | Error |
| `10:20:30` in a CSV or JSON file | - | `TIME` | Text | `TIME` |
| `10:20` in one of them | - | `TIME` | Text | Text |

- **`TIME` is the number of microseconds since midnight.** With an interval, it goes around midnight, and days and months make no difference. Next to a date or a timestamp, it's an interval itself.
- **24:00 is the end of a day,** as in PostgreSQL and DuckDB, which is useful for opening hours and similar things. Its hour is 24, and a date plus 24:00 is the next day.
- **`10:20` in files stays text,** because it could also be minutes and seconds, or the result of a game. `x::TIME` reads it.
- **Nanoseconds have a type of their own, `TIME_NS`,** as in DuckDB. Columns of Parquet files with nanoseconds have it, and so do those of CSV and JSON files with more than 6 digits, which DuckDB cuts off. Differences are intervals, which only have microseconds.
- **It doesn't matter whether a column of a Parquet file says that it's in UTC.** Without a date, nobody can turn that into local time.

## Errors

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| A calculation fails in a row that another condition rules out | Sometimes an error | Sometimes an error | Sometimes an error | Only an error if that one could fail as well, and comes later |
| A cast in `WHERE` fails for a row without a match in a join | Error | Error for some data | Error | Never an error |
| A calculation in `SELECT` fails in a row that `ORDER BY` with `LIMIT` removes | Error | Error | Sometimes an error | Works |
| The same in a side of a `UNION ALL` | Error | Error | Error | Works |
| The same in a row that `OFFSET` skips, without an order | Error | Works | Works | Works |
| The same with an order | Error | Error | Error | Works, mostly |
| A value from a subquery with several rows, which no row needs | Not tried | Error | Error | Error |
| A group in a subquery fails, but no outer row asks for it | Works | Error | Error | Works |

## Joins and subqueries

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `FROM a, b JOIN c ON a.k = c.k` | Error | Works | Error | Works |
| `JOIN b` without `ON` | Error | Error | All combinations | All combinations |
| The same table twice without other names | Error | Error once its name is used | Error | Error once its name is used |
| `id` of a subquery in which two columns are called that, as with `SELECT * FROM a JOIN b ON ...` | Error, also if both are the same. `*` has both | **The first one** | Error | Like PostgreSQL, also for a view and a name from `WITH` |
| Name of the table `'dir/a.parquet'` | - | `a` | `"dir/a.parquet"` | Both |
| `FROM t AS s (a, b)` with more columns in `t` | The others keep their names | The same | Error | The same |
| `ORDER BY` after `UNION` with a name of the second side | Error | Works | Error | Error |
| `UNION ALL BY NAME` | Error | Works | Works | Works |
| A date, a boolean or JSON next to a number in `UNION` | Error | Error for dates | Works for dates | Error |

**In `ASOF JOIN`,** which PostgreSQL doesn't have. There, it's `LATERAL` with `ORDER BY` and `LIMIT 1`:

| | DuckDB | Snowflake | DataFusion | Ours |
|---|---|---|---|---|
| `ASOF JOIN ... ON` with the inequality in there, or as the last column of `USING` | Works | Error | Error | Works |
| `MATCH_CONDITION (a.t >= b.t)` | Error | Works | Works | Works |
| A row on the left without a match | Left out, or null with `LEFT` | Null | Null | The same as in each of them |
| Several rows with the same time | Any of them | Any of them | Any of them | Any of them, but the same one each time |
| Other conditions in `ON`, such as `a.x <> b.x` | Decide what can be a match | Error | Error | The same as DuckDB |
| A second inequality between both tables | Error | Error | Error | Error |
| By text | Works | Error | Works | Works |

A match never has null as its time, on either side.

**In the second part of `WITH RECURSIVE`:**

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `max(n)` over the recursion | Error | Works, but goes on with null forever | The same | Error |
| Its name twice | Error | Works | Error | Works |
| On the inner side of an outer join | Error | Works | Works | Error |
| `n + 0.5` for a whole number | Error | Rounds | Error | Error |
| `n + 1` for a `SMALLINT` | Error | Stays a `SMALLINT` | The same | Becomes an `INTEGER` |

## JSON

DataFusion has no JSON type.

| | PostgreSQL | DuckDB | Ours |
|---|---|---|---|
| `n->'x' > 5` | Error | Error without brackets, otherwise a cast | A cast |
| `n->>'x' = 5` | Error | Works | Error, which suggests `->` |
| `n->>'x'::INTEGER` | Error, because `::` comes first | The same | Casts the field |
| `n->'x' = 'abc'` | Error, it isn't JSON | The same | The same |
| `n->'x' IN (7, 8)` for 7.5 | Not tried | True, because it's rounded | False |
| `n->'x'` if the key is there twice | The last one | The first one | The first one |
| 10 < 9, 1 = 1.0 | **False, true** | True, false | True, false, as they're written |
| `2.5::INTEGER` | **3** | 2 | 2 |
| `"7"` and `true` as numbers | Error | 7, 1 | 7, 1 |
| JSON next to text in `CASE` | Error if it isn't JSON | JSON | Text |
| Rows from `items`, if that's an object or a number | Error, with `json_array_elements` | Error, with `unnest(items::JSON[])` | Error, with both |
| The same if it's `null` in JSON | Error | No rows | No rows |
| `json_each` of an array | Error | The keys are the places, from 0 | Like DuckDB |
| `json_each` of a number, or of `null` in JSON | Error | A row without a key | Error, no rows |
| `n->'$.a[*].b'` | **Null, because it's a key.** `jsonb_path_query` has rows | A list | A list |
| `json_exists` with such a path | True or false | A list with `true` for each value | True or false |
| `json_typeof(n)`, `json_type(n)` | `number`, - | -, `UBIGINT` | Both |
| `json_value(n, '$.a')` of a string | Without quotes | With quotes | Without quotes |
| `to_json(1.50)` | 1.50 | 1.5 | 1.50 |
| `to_json` of a timestamp | With a `T` | With a space | With a space |
| `to_json` of `NaN` and infinity | The strings `"NaN"` and `"Infinity"` | `NaN` and `Infinity`, which isn't JSON | `null`, as in JavaScript |
| JSON next to JSON with `\|\|` | Merges both, for `jsonb` | Puts the texts together | Merges both |
| JSON next to a constant with `\|\|` | The same, and an error if it isn't JSON | Puts the texts together | Like PostgreSQL if it's an object or an array, and otherwise like DuckDB |
| `n - 'a'`, `n - 1` and `n #- '{a,b}'` | Without that key, place or path | Error | Like PostgreSQL |
| Where something is that changes | `jsonb_set(n, '{a,0}', ...)` | `json_set(n, '$.a[0]', ...)` | `json_set` with either path |
| Setting `b.c` if there's no `b` | Nothing changes | Makes both | By the path |
| Setting place 5 in an array of 2 | Comes last | Nothing changes | By the path |
| Inserting where there's a value | Error in an object, and before it in an array | Nothing changes | By the path, but no error |
| A place such as `x` in an array | Error | Nothing changes | Nothing changes |
| `json_merge_patch('[1]', '{"a": 1, "b": null}')` | - | `{"a":1,"b":null}` | `{"a":1}`, as in [RFC 7396](https://www.rfc-editor.org/rfc/rfc7396) |
| Spaces in a changed value | One after each comma and colon | None | None |
| `$[*] ? (@ > 2)`, `n @? '...'` and `n @@ '...'` | Works | Error | Like PostgreSQL |
| `$.a.b` if `a` is an array of objects | **All of them, with `jsonb_path_query`** | Null | Null, but like PostgreSQL within a condition |
| `json_extract(n, '/a/0')` | - | JSON Pointer, so the same as `$.a[0]` | Like DuckDB |
| `n->'/a'` | The key `/a` | JSON Pointer | Like PostgreSQL |
| `n @> '{"a": 1}'` | Whether it has at least that at the top | -, and `json_contains` also looks further inside | Both |
| `'1'::jsonb = '1.0'::jsonb` | True, because it reads the numbers. Keys are sorted, and only the last one of each stays | -, no `jsonb` | **-, no `jsonb`.** Otherwise, comparing two values would return something else than in PostgreSQL without an error. The error says to write `json` |
| `JSON_TABLE` with `ERROR ON ERROR` or nested columns | Works | - | Error |
| `to_json(t)` for a table `t` | An object with all columns | The same | The same |
| `json_object('a', 1)` | Error, it's `json_build_object` | An object | An object, with both names |
| `json_object('{a,b}', '{1,2}')` | **`{"a": "1", "b": "2"}`** | `{"{a,b}":"{1,2}"}` | Like DuckDB |
| `json_array(1, NULL)` | **`[1]`,** and `[1, null]` with `json_build_array` | `[1,null]` | Like DuckDB, with both names |
| The same key twice in `json_object` | Stays twice, but `jsonb` keeps the last one | Stays twice | Stays twice |
| Null as a key in `json_object` | Error | Error | Error |

## Lists

| | PostgreSQL | DuckDB | Ours |
|---|---|---|---|
| `a[-1]` | **Null** | The last value | The last value |
| `array_length(a, 1)` of an empty list | **Null** | 0 | 0 |
| `array_length(a, 2)` of a list of numbers | Null | Error | Null |
| `array_remove`, `array_replace`, `array_positions` | Work | None | Work |
| `a && b`, `a @> b`, `a <@ b` | Work | Work | Work |
| `ARRAY[1, NULL] @> ARRAY[NULL]` | **False** | True | False, as in PostgreSQL and DataFusion |
| `array_union(a, b)` and `array_except(a, b)`, from DataFusion and Spark | None | None | Work, each value once, also null |
| `5 = ANY(a)` if `a` is null | Null | False | Null |
| `NULL::INTEGER[] \|\| ARRAY[1]` | `[1]` | Null | `[1]` |
| Length of `string_to_array('', ',')` | 0 | 1 | 0 |
| `cardinality` of lists in lists | **Counts all inner values** | Counts the outer ones | Counts the outer ones |
| `array_agg(DISTINCT x)` | **Sorted** | Any order | Any order |

- `ARRAY(SELECT x FROM t ORDER BY y)` keeps its order, and is an empty list without any row, in all three. DataFusion doesn't have it.
- **Functions of whole lists** are those of DuckDB, with both names, such as `list_sort` and `array_sort`. They differ in what happens with nulls:

  | | PostgreSQL | DuckDB | DataFusion | Ours |
  |---|---|---|---|---|
  | `array_sort([3, NULL, 1])` | `[1, 3, NULL]` | `[1, 3, NULL]` | `[NULL, 1, 3]` | `[1, 3, NULL]` |
  | The same with `'DESC'` | `[NULL, 3, 1]` | `[3, 1, NULL]` | `[NULL, 3, 1]` | `[3, 1, NULL]` |
  | `array_distinct([1, NULL, 1])` | None | `[1]` | `[1, NULL]` | `[1]` |
  | `array_has_any([1, NULL], [NULL])`, or `&&` | False | False | True | False |
  | `array_has_all([1, NULL], [NULL])`, or `@>` | False | True | True | True |
  | `list_intersect(NULL, [1])` | None | `[]` | Not tested | Null |
  | `list_sum([1, 2])` | None | 3 | 3.0 | 3 |
  | `list_sum` of whole numbers beyond 64 bits | None | Works | A float | Error |
  | `list_median` of decimals | None | A decimal | None | A float |
  | `list_resize([1], NULL)` | None | `[]` | Not tested | Null |

- **Distances between vectors** are a `FLOAT` if one side is a `FLOAT[]` and the other one only has numbers that are written in the query, also such as `1.2e-05`. In DuckDB, these make it a `DOUBLE`, while `0.000012` doesn't. With numbers that don't fit into a `FLOAT`, it's a `DOUBLE`.
- **Arrays** are lists of floats whose length is a part of the type, such as `FLOAT[768]`, or `vector(768)` as in pgvector. All functions for lists take them. What these return is a list, unless it's one of the values.

  | | pgvector | DuckDB | Ours |
  |---|---|---|---|
  | `[1, 2]::FLOAT[3]` | Error | Error | Error |
  | `[1, NULL]::FLOAT[2]` | Error | Works, but all distances from it are errors | Error |
  | `INTEGER[3]`, `TEXT[2]` | `INTEGER[]`, `TEXT[]` | Arrays as well | Error |
  | `CASE` or `UNION` of `FLOAT[2]` and `FLOAT[3]`, or of `FLOAT[2]` and a list | `vector` | The length of one of them, so the other one fails | `FLOAT[]` |
  | `[1, 2]::FLOAT[2] = [1, 2, 3]::FLOAT[3]` | False | Error | False |
  | `v <-> '[1, 2]'`, `v <=> '[1, 2]'` | Works | Works | Works |
  | `v <#> '[1, 2]'`, `v <+> '[1, 2]'` | Works | None | Works |
  | A column of a Parquet file from PyArrow or Polars with lists of a fixed length | None | `FLOAT[]` | `FLOAT[2]` |

  DuckDB was tried. What pgvector does is from its [README](https://github.com/pgvector/pgvector/blob/master/README.md) and its [source](https://github.com/pgvector/pgvector/blob/master/src/vector.c), and that `CASE` and `UNION` drop the length is how PostgreSQL treats all types with one.

  The operators come after `+` and before comparisons, as in PostgreSQL. Two arrays with different lengths are an error while planning, and for lists, it's one for the first row where they differ. If a file says that all lists of a column have the same length, nobody checks that until a distance needs it.
- **Lambdas** are `lambda x: x + 1`, as in DuckDB. DuckDB 2.0 has turned off `x -> x + 1` by default. We still take it, because it's how ClickHouse, Trino, Databricks and Snowflake write them, but only in functions that need a lambda. Everywhere else, `->` is about JSON. In `[i for x, i in a if x > 1]`, `i` is the place in the old list, as in DuckDB. DataFusion takes both ways, but only after `SET datafusion.sql_parser.dialect = 'duckdb'`, and PostgreSQL has no lambdas.
- If a subquery in `FROM` is sorted, `array_agg(x)`, `string_agg` and `first` over it go by that order. It's the same in PostgreSQL and DuckDB. DataFusion goes by the order of the table.

## Structs

PostgreSQL's rows have no names, as in `ROW(1, 'x')`, unless a type was created for them.

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `{'a': 1, 'b': NULL} = {'a': 1, 'b': NULL}`, or with `ROW` | **Null** | True | True | True |
| `{'a': NULL} IS NULL` | **True** | False | False | False |
| `{'a': 1, 'b': 2} = {'b': 2, 'a': 1}` | - | True | True | True |
| `{'a': 1} = {'b': 1}`, or with a field that the other one doesn't have | - | False | Error | False |
| A null in a field, for `max` and `ORDER BY` | The largest | The largest | The largest | The largest |
| Two kinds of structs in `CASE` or `UNION` | - | Has all fields | Error | Has all fields |
| Casting to a struct with other fields | - | By name. New ones are null, and others are left out | The same | The same |
| `s.A` if the field is called `a` | Works | Works | Works, but `s['A']` is an error | Works |
| `SELECT t FROM t` | The row | The row as a struct | Error | The row as a struct |
| `ROW(1, 'x')` as JSON | `{"f1":1,"f2":"x"}` | `[1,"x"]` | - | `[1,"x"]` |
| Printed | `(1,x)` | `{'a': 1, 'b': x}`, and `(1, x)` without names | `{a: 1, b: x}` | Like DuckDB |

- **We follow DuckDB in everything else.** `a.b.c` is a column of the table `a` if there is one, and otherwise a field of the column `a`.
- **`unnest` of a list of structs** has a single column with the struct, as in DuckDB. In PostgreSQL, it has a column for each field, and that's `unnest(items, recursive := true)` in `SELECT` with DuckDB and us.
- **JSON to a struct,** such as `j::STRUCT(a INTEGER, b VARCHAR)[]`: a field that isn't there is null. In DuckDB 2.0.1, it's an error.


## Maps

PostgreSQL has none.

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| `m['z']` without such a key | Null | Null | Null |
| `m.a` | The same as `m['a']` | Error | The same as `m['a']` |
| The same key twice, or null as a key | Error | Error | Error |
| `element_at(m, 'a')`, `map_extract(m, 'a')` | A list with the value, or an empty one | The same | The same |
| The same entries in another order | Not equal | Not equal | Not equal |
| `ORDER BY m` | By the first entry that differs | Not tried | By the first entry that differs |
| `map(NULL, [1])` | Null | Error | Null |
| `map_concat(a, b)` with a key in both | The value of `b`, at the place in `a` | No such function | The same as in DuckDB |
| Printed | `{a=1, 'x y'=2}` | `{a: 1, x y: 2}` | `{a=1, 'x y'=2}` |

- **Keys in a file aren't checked,** neither by DuckDB nor by us. If one comes twice, `m[k]` is the first value.
- **In JSON, all keys are texts,** so `to_json(map {1: 'x'})` is `{"1":"x"}`, as in DuckDB.
- **`unnest(m)` is an error,** as in both others. `unnest(map_entries(m))` works, and so do `map_keys` and `map_values`.

## Pivots

PostgreSQL has none. DataFusion can parse them, but not run them. We return the same as DuckDB, also the same names, with a few exceptions:

- **`PIVOT t ON year USING count(*), sum(x)`** calls the columns `2024_count(*)` and `2024_sum(x)`. In DuckDB, the first one is `2024_count_star()`.
- **`PIVOT (... FOR year IN (ANY))`, `IN (SELECT ...)` and `DEFAULT ON NULL (0)`** work as in Snowflake.
- **Without a list of values, a query finds them first.** The columns are in the order of the values, so 2 comes before 10. DuckDB sorts them as texts. There can be at most 2,000 columns. `DESCRIBE` is an error then, because nobody knows the columns without running something.
- **`UNPIVOT` leaves out nulls,** unless it has `INCLUDE NULLS`. With several values in a row, it leaves out the row if any of them is null.
- **`LATERAL (VALUES ('a', t.a), ('b', t.b)) AS v (name, value)`** does the same as `UNPIVOT`, and works in PostgreSQL and DuckDB as well.

## Series

`generate_series(1, 10, 3)` includes the end, and `range(1, 10, 3)` doesn't. DataFusion has none that depends on a column.

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `SELECT generate_series(1, 3)` | A row for each | A list | A list | A row for each |
| `SELECT 'n' \|\| generate_series(1, 3)`, also with `+`, `::DATE` and so on | A row for each | Error | Error | A row for each |
| `SELECT len(generate_series(1, 3))`, `SELECT range(3)` | Error | About a list | About a list | About a list |
| `range(1, 3)` | Error | 1 and 2 | 1 and 2 | 1 and 2 |
| `generate_series(3)` | Error | From 0 to 3 | From 0 to 3 | From 0 to 3 |
| `FROM generate_series(1, 3) AS t`, the name of its column | `t` | `generate_series`, and `t` works as well | `value` | `t`, and `generate_series` works as well |
| `generate_series(1.5, 4)` | 1.5, 2.5, 3.5 | Error | Error | Error |
| Dates with an interval | Timestamps with a time zone | Timestamps | Timestamps | **Timestamps** |
| Dates without an interval, or with a number | Error | Error | Error | Error |
| A step of 0, or of `INTERVAL '0 days'` | Error | Error, but an empty list in `SELECT` | Error | Error |
| `INTERVAL '1 month -31 days'` as the step | No rows from January to May | Error | Error | Error |
| `INTERVAL '3 days -36 hours'` as the step | Works | Error | Error | Works |
| Each day at 2:30 with a time zone, but one day doesn't have that time | 3:30 from that day on | 3:30 from that day on | **Ends before that day** | 3:30 from that day on |
| `INTERVAL '1 day 12 hours'` as the step with a time zone | Works | Works | **Only the first value** | Works |
| All numbers with 64 bits, `LIMIT 3` | Writes all of them to the disk first, so it never ends | No rows | Works | Works |

- **In `SELECT`, `generate_series` makes rows,** as in PostgreSQL, because that's how people write all months between the first and the last order. As the argument of a function, it's a list, unless that function is about a single value, such as `to_char`. `range` always is a list, because only DuckDB and DataFusion have it.
- With a time zone, all of them count hours in UTC, and days and months by the local time.
- Each value is the one before plus the step, in all of them. So with months, from 2024-01-31 on, it's 02-29, 03-29 and 04-29. And once a time of day has moved because the clocks changed, it stays like that. In São Paulo, a series of days over 2017-10-15 is at 1:00 from that day on, so the last day can be missing.
- There are no rows if a part is null, or if the end comes before the start.

## Random numbers

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Two calls in the same `SELECT` | Differ | Differ | Differ | Differ |
| Two uses of the same alias | The same | The same | The same | The same |
| `SELECT random() ... ORDER BY random()` | One call, so the result is sorted | The same | Two calls | One call |
| `SELECT (SELECT random()) FROM t` | One value for all rows | The same | The same | The same |
| `SELECT (SELECT random() + x * 0) FROM t` | One for each row | One for each row | One for all | One for each row |
| `SELECT (SELECT y FROM u WHERE t.x = t.x ORDER BY random() LIMIT 1) FROM t` | Another row each time | Another row each time | Error | Another row each time |
| `SELECT unnest(a), random() FROM t` | One for each value of the list | The same | One for each row of `t` | One for each value |
| A name from `WITH` that's used twice | The same rows | The same, but not with `NOT MATERIALIZED` | Other rows | The same rows |
| A view that's used twice | Other rows | Other rows | Other rows | Other rows |
| `setseed(0.5)` | Works | Works | - | Works |
| The same result after `setseed` with several threads | Yes, but only the main process calls it | No, only with one | - | Yes |
| `random(1, 10)` | Works | Error | Error | Error |
| `gen_random_uuid()`, `uuidv4()`, `uuidv7()` | Works | Works | - | Works |
| `uuid()` | - | Works | Works, as text | Works |

What these return is in the part [about UUIDs](#uuids).

- **There's no generator with a state.** A number is [calculated from the row](../crates/compiler/src/front_end/random.rs), the call and a seed for the statement. So nothing depends on which thread gets to a row first. That's only certain for rows of tables, though, and for joins and groups of these. The rows of something like `EXCEPT ALL` are numbered as they come.
- `setseed` also counts for the other calls in its own statement, and for all statements after it.

**Samples:**

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `t TABLESAMPLE BERNOULLI (10)` | 10% | Error | **All rows** | 10% |
| `t TABLESAMPLE SYSTEM (10)` | 10% of the pages | 10 rows | **All rows** | 10% of the rows |
| `t TABLESAMPLE 10%`, `(10 PERCENT)`, `BERNOULLI (10%)` | Error | 10% | Error, or all rows | 10% |
| `t TABLESAMPLE 10`, `(10 ROWS)`, `RESERVOIR (10)` | Error | 10 rows | Error, or all rows | 10 rows |
| `REPEATABLE (42)` | Works | Works | Ignored | Works |
| `FROM t USING SAMPLE 10%` | - | Often all rows or none, if there are few | - | 10% of the rows |
| `FROM t WHERE x = 3 USING SAMPLE 100` | - | A sample of 100 rows comes before `WHERE` | - | Like DuckDB |
| `FROM a JOIN b ... USING SAMPLE 100` | - | Works | - | Error, unless it's a percentage |

- **A number after `BERNOULLI` or `SYSTEM` is a percentage,** as in standard SQL. Both look at each row on its own.

## Summaries

`SUMMARIZE t`, `SUMMARIZE 'file.csv'` and `SUMMARIZE SELECT ...` return a row about each column, as in DuckDB. The others don't have it. In ours, it takes [a tenth of the CPU time](research/20261228-grouping-and-sorting.md#summaries-of-a-table).

| | DuckDB | Ours |
|---|---|---|
| Names and types of the result | | The same |
| `approx_unique` | Approximate, also for a few rows | Exact for up to 4,096 different values. Otherwise, the usual error is 0.81% |
| `q25`, `q50` and `q75` | Approximate | Exact for up to 8,192 values, often more. Otherwise, they're from a random sample |
| `SUMMARIZE t LIMIT 100`, `SUMMARIZE t WHERE x > 5` | Error | About these rows |

## Several statements, views and files

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `filename` for the name of the file, in Parquet, JSON and CSV | - | Yes, but not in `*` | - | Like DuckDB |
| The files have a column `filename` | - | It comes first | - | Like DuckDB |
| `JOIN ... USING (filename)` | - | Yes | - | No. `ON a.filename = b.filename` works |
| A mistake in the syntax of the second statement | Nothing runs | The first one runs | Nothing runs | Nothing runs |
| A view that uses a table or column that isn't there | An error right away | An error right away | An error right away | An error right away |
| `CREATE OR REPLACE VIEW v` after a view that uses `v` | That one uses the new `v` | The new one | The old one | The new one |
| `CREATE OR REPLACE VIEW v AS SELECT a + 1 AS a FROM v` | Error | Error | Uses the old `v` | Error |
| `CREATE TEMP TABLE x AS SELECT ...` | Works | Works | Error | Works. The table is in memory until the last statement is done, or until the end of the session |
| `CREATE TABLE x AS SELECT ...` | Stays | Stays, if there's a file for the database | Until the end of the session | In a session, the same as with `TEMP`. Otherwise an error, because nothing would be left of it |
| `CREATE TABLE x AS SELECT ...` | Works | Works | Works | Error, because it would be gone after the last statement |
| `CREATE OR REPLACE TEMP TABLE x AS SELECT ... FROM x` | Error | Works | - | Like DuckDB |
| `CREATE TEMP TABLE x AS SELECT 1 AS a, 2 AS a` | Error | The second one is `a_1` | - | Like DuckDB |
| `CREATE TEMP TABLE x (p) AS SELECT 1 AS a, 2 AS b` | Columns `p` and `b` | The same | - | The same |
| `DROP TABLE` with a view that uses it | Error | Works. The view fails later | - | Like DuckDB |
| A temporary table with the name of a view | Works, unless the view is temporary as well | Works, and hides the view | - | Error |
| Folders such as `year=2024/` are columns | - | Yes, see [below](#folders) | Yes | Like DuckDB |
| `typeof(NULL)` | `pg_typeof` says `unknown` | `"NULL"`, with the quotes | `arrow_typeof` says `Null` | Like DuckDB |
| `DESCRIBE` | - | Six columns, such as `null`, `key` and `default` | Three columns | `column_name` and `column_type` |

### Folders

What `events/year=2024/month=5/a.parquet` means. Tried on 2026-12-29 with DuckDB 2.0.1, DataFusion 56 and ClickHouse 27.1.1. PostgreSQL doesn't read files.

| | DuckDB | DataFusion | ClickHouse | Ours |
|---|---|---|---|---|
| Where `year` and `month` are in `*` | At the end, **by their names** | At the end, in the order of the path | At the end, by their names | Like DataFusion |
| Their types | `BIGINT` or `DATE` if all values fit, and otherwise text | Text | Like DuckDB, but the first file decides | Like DuckDB |
| `month=1` and `month=02` | Text, because `02` isn't how a number is written | Text | 1 and 2 | Like DuckDB |
| A timestamp, as `2024-01-01%2010%3A00%3A00` | Text | Text | Text | Text |
| The files have a column `year` as well | The value of the folder, in the place of that column | The value of the folder, at the end | Like DuckDB, but with the type from the file | Like DuckDB |
| Some files aren't in such a folder | None of them is a column | Goes by the others, and leaves these files out | Error | Like DuckDB |
| `K=1/k=2` | Only `K` | Both | Both | Like DuckDB |
| `__HIVE_DEFAULT_PARTITION__` | Null | Null | That text, or an error for a number | Null |
| `k=NULL` | **Null** | The text | The text | The text |
| `s=x%20y` | `x y` | `x y` | `x%20y` | `x y` |
| `a%20b=1` | A column `a%20b`, although `COPY` writes `a b` like that | The same | The same | The same |
| A path within one of the folders, such as `year=2024/*.parquet` | Still has the column | Doesn't have it | Still has it | Like DuckDB |

[Spark](https://spark.apache.org/docs/latest/sql-data-sources-parquet.html#partition-discovery) puts them at the end in the order of the path, according to its documentation. It knows numbers, dates, timestamps and text, and only looks at folders below the path of the table. What happens if the files have the same column isn't in there.

### Files that aren't like the first one

Tried on 2026-12-29 with DuckDB 2.0.1 and DataFusion 56:

| | DuckDB | The same with `union_by_name` | DataFusion | Ours |
|---|---|---|---|---|
| CSV, where types come from | The first files, up to `files_to_sniff` | The same | All files | The first 1,000 rows, from up to 32 files |
| CSV, a column is missing | Error | Null | Error | Error if it's needed |
| CSV, one more column | Ignored | A column, null in the others | Error | Ignored |
| Parquet, `INT` and then `BIGINT` | Error if a value doesn't fit | `BIGINT` | Error, also if it isn't needed | Error if a value doesn't fit |
| Parquet, `INT` and then text | Error if a value isn't a number | Text | Error, also if it isn't needed | Error if a value isn't a number |
| Parquet, a column is missing | Error if it's needed | Null | Null | Error if it's needed |

- **The first file says what the columns are,** as in DuckDB. Values of another type are cast to that, and only one that can't be is an error. The error names both files. That way, a change in the files gets noticed. (Kuba)
- **Capital letters in names don't matter,** as in DuckDB. For DataFusion, `ID` and `id` are two columns.
- **Some types are too different,** and then the column can't be used at all: JSON and anything but text, a list and a single value, structs and maps next to other types, intervals, and decimals with more than 18 digits next to others. DuckDB converts some of these as well.
- **With a `LIMIT` that the first files satisfy,** nobody looks at the others, so there's no error. DuckDB does that, too.
- **Folders:** if we start before all files are known, a later one with `k=x` is an error where all before had numbers, but only if the query needs `k`. If all of them are known, `k` is text.

With `union_by_name = true`, or `--union-by-name` for all files, all of them say together what the columns are. Tried on 2026-12-30:

- **Columns are matched by their names,** where capital letters don't matter. They come in the order in which they first appear, and missing ones are null. The same goes for the fields of a struct.
- **Types get as large as they have to be,** as in DuckDB: `INTEGER` and `BIGINT` become `BIGINT`, a number next to true and false a number, and anything next to a text becomes text.
- **What has nothing in common becomes text as well,** such as a number and a date. DuckDB picks one of the two types, and then fails at the first value that doesn't fit.
- **`BIGINT` and `DECIMAL(10, 2)`** become `DECIMAL(18, 2)`, so an integer with more than 16 digits is an error. In DuckDB, it's `DECIMAL(21, 2)`.
- **Timestamps with a time zone next to ones with nanoseconds** keep both. DuckDB drops the zone.
- **Lists and structs next to a single value or JSON** are still an error, and so are decimals with more than 18 digits next to others.
- **In CSV and JSON files,** each file is looked at, but fewer rows of each if there are many: 1,000 for up to 100 files, and at least 20. A later value that doesn't fit is an error, as always.
- **A query that names its columns doesn't wait for all files,** if they're Parquet or it has a `LIMIT`. If one of them changes the result, for example because a type gets larger, it starts again with all of them. With a `LIMIT` that the first files satisfy, that never happens, so then types can be smaller.

### Options of files

`read_csv`, `read_json`, `read_ndjson` and `read_parquet` have the syntax of DuckDB, and all options that people use most. Tried on 2026-12-30 with DuckDB 2.0.1:

- **An option that we don't have is an error** that names the others. So is one that's there twice, also under another name.
- **`nullstr`** also counts in quotes, and also for texts, as in DuckDB. Empty values are still null as well, so numbers stay numbers. In DuckDB, they become empty texts then, unless it's `nullstr = ['NA', '']`.
- **With `dateformat` or `timestampformat`,** other columns with dates in the usual format, such as `2024-05-06`, are still dates. In DuckDB, they become timestamps, some of them with a time zone.
- **`ignore_errors`** leaves out rows where a value doesn't fit, but only if the query needs that value. So `count(*)` can be larger than the number of rows from `SELECT *`. DuckDB does the same. It also leaves out rows with too many or too few values. We ignore the ones that are too many, and missing ones are null.
- **`filename = true`** adds the column at the end. In DuckDB, it's before the folders.
- **`skip`** is an error for compressed files, and `escape` has to be the same as `quote`.
- **All paths in a list have to match a file,** as in DuckDB.
- **URLs** such as `'https://example.com/x.csv'` work wherever a file does, also in lists. There are no wildcards, because servers can't say which files they have. If the name says nothing about the kind of file, its first bytes do. In DuckDB, that's an error without `read_csv` or another function. A server that says that the file is somewhere else is followed, but never from `https://` to `http://`.
- **Pipes and `/dev/stdin`** are read into memory, once for each path, so a query can use them twice. In DuckDB, the second use gets nothing. Without `read_csv`, the first bytes say what's in there.

## Windows and groups

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| `IGNORE NULLS` | Error | In the brackets | Both | Both |
| `count(DISTINCT x) OVER` a partition | Error | Works | Works | Works |
| The same with an order, or any other frame | Error | Works | Works | Works |
| An alias from `SELECT` in `PARTITION BY` | Error | Works | Error | Works |
| Frames whose size depends on the row | Error | Works | Error | Not supported |
| `median` and other quantiles in a sliding frame | Error | Works | Works | Works for numbers, dates and times |
| `mode`, `sum(DISTINCT x)` or `median(DISTINCT x)` in a sliding frame | Error | Works | - | Not supported |
| A running sum that's too large in between | Works | Works | Wraps around | Error |
| `string_agg(s, ',') OVER (ORDER BY o)`, `array_agg` | Works | Works | Works | Works |
| The same with `ROWS BETWEEN 2 PRECEDING AND CURRENT ROW` | Works | Works | Error, also for all other frames that move | Works, but not with `EXCLUDE` |
| `lag(x, 1, 1.5)` for whole numbers | Decimal | 2 | 1 | Decimal |
| `nth_value(x, 0)` | Error | Null | Null | Error |
| `arg_max(a, b)`, `max_by` | Error | Leaves out rows where either is null | Error | Like DuckDB |
| `first(a)`, `last(a)` | Error | Of the row, also null | Only as `first_value` | Like DuckDB, both names |
| Which row `arg_max` and `row_number() = 1` take if several have the same key | Any | Any, changes between runs | Any | The first one in the table |
| `count_if` of no rows, or only nulls | - | **Null** | - | 0 |
| `DISTINCT ON (a)` with `ORDER BY b` | Error | Works | Error | Works |
| `DISTINCT ON (a)` without an order | Any row | The first one | Any row | The first one in the table |

## JSON and CSV files

"Later" means after the sample. Tried on 2026-12-28.

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| JSON, the same key twice in a line | Error | The last one | The first one |
| JSON, broken after the last field that's needed, later | Error | Error | Not noticed |
| JSON, a missing or a double comma, later | Error | Reads it | Error |
| JSON, numbers and text in the same field | `JSON` | Error | `JSON` |
| JSON, whole numbers between 2^63 and 2^64 | Exact | Float | Float |
| JSON, 1.7 and 2.5 in whole numbers, later | 2, 2 | 1, 2 | 2, 2 |
| CSV, 2.5 in whole numbers, later | 3 | Error | 2 |
| Text in whole numbers, later | Error | Error | Error |
| CSV, `007` | Text | 7 | Text |
| CSV, only `t` and `f` | True and false | Text | Text |
| CSV, an empty line in a file with one column | Null | Left out | Null |
| CSV, a line with fewer or more values, later | Error | Error | Null, or the others are ignored |
| CSV, delimiters that are found out | Several | Only `,` | `,` `\|` `;` and tab |
| CSV, first line `1.5,a`, then `2,b` | Names | Names | A row |
| CSV, timestamps with `Z` or `+02:00` | `TIMESTAMPTZ`, also if only some have it | In UTC | `TIMESTAMPTZ`, also if only some have it |
| JSON, the same | `TIMESTAMPTZ`, but text if only some have it | Text | `TIMESTAMPTZ`, also if only some have it |
| The same in a `TIMESTAMP` column, later | CSV: ignores the offset. JSON: error | CSV: in UTC. JSON: text | Error |
| CSV, nanoseconds | Cut to microseconds | Kept | Kept |
| CSV files with their columns in another order | By name | By position | By name |
| CSV files with names in upper and lower case | Error | Error | They match |
| A CSV file without one of the columns | Error | Error | Only an error if it's needed |
| Text that isn't valid UTF-8 | Error | Error | Reads it |

Everybody reads an empty field in CSV as null, and also `""`.

**JSON files without an object in each line.** Tried on 2026-12-29, also with ClickHouse 27.1.1. DataFusion only reads files with an object in each line, or with one array if a table is created with the option `'format.newline_delimited' 'false'`. Without that, all of these are errors there:

| | DuckDB | ClickHouse | Ours |
|---|---|---|---|
| One array, `[{...}, {...}]` | Its objects | Its objects | Its objects |
| Objects over several lines | Works | Works | Works |
| Objects without anything between them, `{...}{...}` | Works | Works | Works |
| Only the first object has a line of its own | Error | Works | Works, if the sample shows it |
| Several arrays, `[{...}]⏎[{...}]` | A row for each array | Error | The objects of all of them |
| `null` in the array | A row of nulls | Error | Error |
| Numbers or lists in the array | A column called `json` | Error | Error |
| A missing comma in the array | Error | Reads it | Error |
| Two commas in a row, or one at the end | Error | Error | Error |
| The array has no end | Error | Error after the last row | Error, but not if a `LIMIT` has enough before that |
| Something after the array | Error | Error | Error |
| A line break in a string | Error | Reads it | Error |
| Line breaks in a nested value | It gets a type | It gets a type | They're spaces |

**Compressed files** end with `.gz` or `.zst`. Tried on 2026-12-29, also with ClickHouse 27.1.1:

| | DuckDB | DataFusion | ClickHouse | Ours |
|---|---|---|---|---|
| Several streams of gzip after each other | All of them | All of them | All of them | All of them |
| A file that's cut off | Error | Error | Error | Error, but not if a `LIMIT` has enough before that |
| A wrong checksum in gzip | **Not noticed** | Error | Error | Error |
| Zeros after the last stream of gzip | Error | Error | Error | Ignored, like `gzip` does |
| `x.csv.gz` without any compression | Error | Error | Error | Reads it |
| `x.csv` with gzip in it | Error | Error | Error | Reads it |

## Writing files

`COPY (SELECT ...) TO 'file.csv'`, tried on 2026-12-29:

| | PostgreSQL | DuckDB | DataFusion | Ours |
|---|---|---|---|---|
| Without a format, `x.csv` | Its own text format | CSV | CSV | CSV |
| `x.abc` | The same | CSV | Error | Error |
| `x.tsv` | The same | **CSV with commas** | Error | Tabs |
| A header in CSV | No | Yes | Yes | Yes |
| Null and an empty text in CSV | Nothing, and `""` | The same | Both are nothing | Like PostgreSQL |
| Texts with `#` in CSV | As they are | In quotes | As they are | As they are |
| The same name twice, `a, a` | Twice | `a, a_1` | Error, or twice if they are from two tables | Like DuckDB |
| `NaN` in JSON | - | `NaN`, which isn't JSON | `null` | `null` |
| `1.50` in JSON | - | `1.5` | `1.50` | `1.50` |
| A failure in the middle | **Half a file** | The old file stays | **An empty file** | The old file stays |
| `x.csv.gz` and `x.csv.zst` | - | Compressed | Error. There's an option for it | Compressed, also `.json.gz` and so on |
| `PARTITION_BY (a)` | - | `a=1/data_0.csv` | `PARTITIONED BY`, with random names | Like DuckDB |
| Null and special characters in the name of a folder | - | `a=__HIVE_DEFAULT_PARTITION__`, and `%20` for a space | Null is an error, and `x y/z` becomes `x y%2Fz` | Like DuckDB |
| A folder that isn't empty | - | Error, unless there's `OVERWRITE_OR_IGNORE` | Adds files | Like DuckDB |
| A folder on S3 that isn't empty, with `OVERWRITE_OR_IGNORE` | - | According to its documentation, that isn't supported | Not tried | As on a disk: files with the same names are replaced, and others stay |
| A failure in the middle, with partitions | - | There's no folder afterwards | Not tried | The folder stays as it was |
| The order of rows within a partition | - | As in the table, in what we tried | Not tried | As in the table |
| `COPY ... TO '/dev/stdout'` into a file with something in it | - | [Overwrites it](other_engine_bugs.md#copy-to-the-output-removes-what-was-written-before) | - | Goes on after it |
| Newer encodings in Parquet | - | Only with `PARQUET_VERSION v2` | Only with an option | Like DuckDB, because not everybody can read them |
| Negative intervals in Parquet | - | Error | Error for all intervals | Error |
| Intervals in Parquet with a number from 2^31 on, which has no sign in the format | - | Negative | - | Like DuckDB |
| Intervals with microseconds in Parquet | - | Cut to milliseconds | Error for all intervals | Like DuckDB, because the format has nothing smaller |
| Texts that aren't valid UTF-8 in Parquet | - | - | - | The column is declared as bytes |
| A `BLOB` in CSV and JSON | `\x00ff` | `\x00\xFF` | `00ff` | Like PostgreSQL |
| A `BLOB` that's written to Parquet and read again | - | A `BLOB` | A `BYTEA` | A text, because bytes without a label [are read as text](clarifications.md#parquet) |

## Names from other databases

Functions of Oracle, SQL Server, MySQL, Snowflake, BigQuery and Spark that mean the same as one of ours have [a line each in a table](../crates/compiler/src/front_end/other_names.rs), such as `nvl`, `iif`, `dateadd`, `listagg` and `charindex`. Most of them mean the same everywhere. For these, we had to choose:

| | What it means here | Others |
|---|---|---|
| `group_concat(a, b)` | `b` comes between the values, as in SQLite and DuckDB | MySQL puts `a` and `b` together, and has `SEPARATOR`, which we don't |
| `listagg(a)` | Nothing comes between the values, as in Oracle, Snowflake and Redshift. Without any values, it's null | A comma in DuckDB. In Snowflake, it's an empty text without any values |
| `date_format(day, '%i')` | MySQL's formats, where `%i` are the minutes and `%M` is the name of the month | DataFusion's are those of `strftime`, and Spark's are like `yyyy-MM`. The latter are an error here |
| `datediff(a, b)` | Days from `b` to `a`, as in MySQL and Spark | - |
| `datediff(day, a, b)` | How often a new day starts from `a` to `b`, as in SQL Server and Snowflake, and in weeks [as in DuckDB](#dates-and-timestamps) | - |
| `add_months(day, 1)` | The last day of a month stays the last one, as in Oracle, [Snowflake](https://docs.snowflake.com/en/sql-reference/functions/add_months) and Redshift | In Spark, the 28th of February becomes the 28th of March [since version 3.0](https://spark.apache.org/docs/latest/sql-migration-guide.html) |
| `date_sub(a, b)` | `a` minus an interval, or minus some days | With three arguments, DuckDB's function for whole units between two dates |
| `split(a, b)` | `b` is a normal text. An empty `a` is a list with an empty text, as in DuckDB | A regular expression in Spark |
| `isnull(a, b)` | `a`, or `b` if that's null, as in SQL Server | With a single argument, whether it's null, as in MySQL and Spark |
| `decode(a, 1, 'x', 'y')` | A `CASE`, but null is the same as null, as in Oracle, Snowflake and Spark | With two arguments, it's about bytes in PostgreSQL and DuckDB. We don't have that |
| `unix_timestamp(a)`, `from_unixtime(n)` | Whole seconds, in the time zone of the machine, as in Spark | MySQL keeps [fractions of a second](https://dev.mysql.com/doc/refman/8.4/en/date-and-time-functions.html) |

- **Units don't need quotes,** so `datediff(day, a, b)`, `dateadd(month, 3, a)` and `date_trunc(month, a)` work, as in SQL Server and Snowflake. `yy`, `qq`, `mm`, `wk`, `dd`, `hh`, `mi` and `ss` are units there, too.
- **`string_agg` and `listagg` can have their order in `WITHIN GROUP (ORDER BY ...)`.**
- **`SELECT TOP 10`** from SQL Server and **`LIMIT 5, 10`** from MySQL work. The latter leaves out 5 rows first. `TOP` with `PERCENT` doesn't.
- **Left out:** `(+)` for outer joins, `FROM dual`, `CONNECT BY`, `MERGE`, `months_between`, and `to_number`, because PostgreSQL, Oracle and Snowflake disagree about what it does with texts that don't fit the format.

## They all agree

`scripts/semantics/differences.py` looks for more of these: it asks all four engines 51,000 small questions in a minute or two, and only shows where the three others agree and we don't. They're about functions with values at the limits of each type, and about the syntax, with 5,000 random queries among them. Differences on purpose are listed in there, with their reasons.

- `sum`, `min`, `max` and `avg` of no rows are null, and `count` is 0.
- `-7 % 3` is -1, and `1 % 0` is an error.
- A date plus a whole number adds days, and the difference of two dates is a number of days. The last day of January plus a month is the last day of February.
- Comparing a date with text converts the text. A constant in quotes next to a number is one as well: `x = '1'`, `x IN ('1', '2')` and `coalesce(x, '0')`. If `x` is a whole number, `x = '1.5'` is an error in PostgreSQL and DataFusion, and DuckDB rounds it to 2. For us, it's the same as without the quotes, so it's never true.
- A column of the result has the name that it has in its table, however the query writes it, and also in brackets: `SELECT (A) FROM t` returns `a`.
- `*` without a table is an error, and so is one with two tables of the same name.
- A constant that isn't a whole number is an error in `ORDER BY`. DataFusion only says that for numbers, and allows `ORDER BY 'x'`.
- `max(x ORDER BY y)` works, although the order makes no difference.
- Text is ordered by its bytes, so `é` comes after `z`. An empty text isn't null. `length` counts characters, and `_` in `LIKE` stands for one.
- `TRY_CAST` is null if the cast itself isn't possible. If calculating the value before that fails, it's still an error.
- A cast that fails in the key of a join is an error, but whether an engine gets to that row depends on its plan.
- In a join, null never matches, `NaN` matches `NaN`, and 0 matches -0. For `DISTINCT` and groups, nulls are the same.
- `GROUP BY` and `ORDER BY` can use an alias, or the position of a column.
- `NOT IN` with a null in the list is never true.
- `string_agg` leaves out nulls, and is null if nothing is left. `array_agg` keeps them, and is null without any row.
- With an `ORDER BY`, a window's frame ends at the last row with the same key by default. So `last_value` isn't the last one of the partition.
- Lists start at 1, a place outside is null, and `a[2:3]` includes both ends. `[1, NULL] = [1, NULL]` is true. Several `unnest` in `SELECT` go side by side.
- `INTERSECT` comes before `UNION` and `EXCEPT`.
- A recursion without an end stops if a `LIMIT` around it has enough. Otherwise, the others run until the memory or the disk is full, or until somebody stops them. We return an error right away if a row leads to the same number of new ones whatever is in it.
- Any number of conditions can have `AND` or `OR` in between. Other expressions can only be so deep: 1,000 levels with DuckDB and us, and somewhere between 3,000 and 10,000 in PostgreSQL. DataFusion [crashes](other_engine_bugs.md#very-long-conditions-end-the-process).
