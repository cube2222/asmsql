# JSON and CSV: detailed plan

For [step 5](../current_status.md#5-json-and-csv). Kuba asked for this plan on 2026-12-24.

**Status:** Kuba agreed to it on 2026-12-24, and [the base](#the-base) was built on the same day. [CSV](#fast-csv) and [JSON](#fast-json) got their own kernels right after that, so all of it is done. The facts behind it are in the [file formats note](20261223-file-formats.md#json-and-csv).

## What matters most

**Fields that a query doesn't use shouldn't cost anything.** This is important to Kuba, who also asked to measure whether it's worth it.

**It is.** Hand-written code on one core of a Graviton5, best runs in ms. The JSON file has 852,000 book reviews with 1.2 KB each, and the CSV file is TPC-H's `lineitem` with 6M rows and 16 columns:

| What's done with a line | JSON, 1st field | JSON, 6th field, after a long text | CSV, 1st column | CSV, 6th column |
|---|---|---|---|---|
| Convert everything | 439 | 439 | 760 | 760 |
| Look at all fields, but only convert the needed one | 174 | 174 | 717 | 719 |
| Also go to the next line after the last needed one | 48 | 134 | 145 | 342 |
| Only find the lines, as for `count(*)` | 35 | 35 | 111 | 111 |

- **Going to the next line early matters most,** in both formats.
- **In CSV, converting hardly costs anything here.** Finding the commas does, because fields are short, and the CPU can't predict where they end.
- **In JSON, converting does cost a lot.** Part of that is a simple loop for text with escaped characters, which a better one would shrink.

These are only the lower levels of a real reader, without nulls or errors, on a machine where another agent was working. For comparison, DuckDB took 648 ms with one thread for the average of the 6th field in JSON, and 1,240 ms for the sum of the 6th column in CSV.

## How reading works

**For each batch of lines, there are two steps:**

1. **Find:** a kernel goes through the lines, and writes down where each needed field starts. After the last one, it goes to the next line.
2. **Convert:** another kernel for each column turns these places into values, when the column is asked for.

So a field that's only needed in the result is only converted for the rows that are left after the filter. This is what `Columns::some` does for Parquet already. Both kernels are generated for the query's fields and their types.

**Finding fields in JSON:**

- **Keys usually come in the same order.** So the kernel first checks whether the next key is the expected one, with a single comparison, and only looks at others if it isn't.
- **Values that aren't needed are skipped without looking at what's in them,** 16 or more bytes at a time: strings up to their closing quote, and nested objects up to their last bracket. (What we [built](#fast-json) goes further, and doesn't look at other keys either.)
- **If a field is missing,** the line has to be read to its end.

**Finding columns in CSV:**

- **SIMD marks all commas, quotes and line ends in 64 bytes at once.** Getting to the 6th column is then a matter of counting bits, without a branch per field. This isn't in the measurements above, and should help most where the needed columns are far to the right.
- **Line breaks in quotes** don't end a row, so going to the next line has to look for quotes as well.

## Splitting files

- **No thread splits lines for others,** as in [OctoSQL](20261223-file-formats.md#octosqls-json-reader). Pieces are cut by their position, and each thread finds the lines in its own.
- **A morsel is a piece of 1 MB,** or 2 MB if the file is remote. Pieces of 1 to 4 MB were equally fast, and with 128 KB, a query needed up to 20% more CPU time.
- **Lines that cross pieces are put together** by the thread that has their last part. So nothing is read twice, and a line can be longer than a piece. (The plan was to read a bit beyond the end instead.)
- **In JSON, that's all it takes,** because a line break within a string has to be escaped.
- **In CSV, a piece could start within quotes.** Whether it does depends on the number of quotes before it. So each piece is first searched for quotes, which is fast, and can be processed once those before it are done. If there are no quotes at all, nothing has to wait.

## Types

- **Decided:** column names and types come from the first 1,000 rows, and the parser is generated for them. If a later value doesn't fit, a good error message or any safe result is fine. (Kuba)
- **Types:** `BIGINT`, `DOUBLE`, `BOOLEAN`, `DATE`, `TIMESTAMP` and `VARCHAR`, as in DuckDB.
- **Without statistics,** sums need 128 bits, and calculations need checks. The number of rows isn't known either, so there are two numbers for it:
  - **The most that there can be,** from the size of the file and the shortest possible line. Everything that would give wrong results if there were more rows goes by this, such as whether 32 bits are enough for a count.
  - **An estimate,** from the size of the file and the average length of the lines in the sample. (Kuba's idea, 2026-12-24) It's for choices that only affect speed: how many pieces a `LIMIT` reads first, and whether `ORDER BY` with `LIMIT` keeps only the best rows or sorts all of them. Later also for the order of joins.

## The base

**Built** on 2026-12-24. Both formats work with everything that the engine can do, locally and on S3. Measured by the agent that built it, on a Graviton5 with 4 cores, while others were working. The [careful ones](20261224-strings-to-csv-results.md#json-and-csv) are similar. Best times in ms, for the same two files as above:

| | Ours | DuckDB | DataFusion | OctoSQL |
|---|---|---|---|---|
| **JSON,** `count(*)` | 28 | 183 | 138 | 373 |
| The 1st field | 32 | 198 | 145 | 383 |
| The 6th, after the long text | 66 | 203 | 143 | 375 |
| The long text | 90 | 243 | 168 | 527 |
| 8 of 9 fields | 154 | 274 | 203 | - |
| **CSV,** `count(*)` | 65 | 369 | 210 | 2,380 |
| The 1st column | 70 | 366 | 234 | 2,677 |
| The 6th | 122 | 371 | 234 | 2,744 |
| The 16th, which is the last | 243 | 411 | 226 | 4,092 |
| Similar to TPC-H's Q6 | 196 | 425 | 306 | 5,263 |
| All 16 columns | 378 | 645 | 525 | - |

- **The goal for unused fields is met:** the first field takes 21% of the time of 8 of 9 fields in JSON, and in CSV 19% of all columns.
- **One query is slower than DataFusion,** which only needs the last column of a CSV file.
- **`LIMIT 10` takes about 2 ms,** and reads little more than the sample.
- **Fields that no filter needs** are only looked for in the rows that are left, unless that's more than 80% of them.

Source: `cargo bench -p cli -- json,` and the same with `csv,`

**What's still missing:** errors about broken lines say at which byte of the file they are, but not in which line, and invalid UTF-8 isn't noticed. Nothing was measured on S3 or on the M4.

## Fast CSV

**Built** on 2026-12-24. It's faster than DuckDB, DataFusion and OctoSQL on all queries that were compared, also the one for the last column, where the base had been slower.

### How it works

1. **Mark.** A kernel goes through a piece of 1 MB once, 128 bytes at a time, and writes a bit for each byte: one set of bits for delimiters, one for line breaks, and one for quotes. If there are quotes, a second kernel removes the marks of everything inside of them.
2. **Find.** Lines and columns are found by counting these bits, without looking at the file again. The kernel for that is generated for each query, and goes to the next line after the last column that's needed.
3. **Convert.** As in the base. The end of a text is known from the marks, and a kernel finds the nulls.

**A piece that starts within quotes** is usually no problem. In the wrong state, the first quote that's out of place shows it after a few values. So only the start of a piece is marked for all possible states, and the rest once.

### How fast it is

CPU time in ms for the file with 6M rows and 16 columns, and for synthetic ones of 256 MB. Medians of 3 processes that took turns, measured by the agent that built it, on a busy Graviton5 with 4 cores:

| | Before | After |
|---|---|---|
| `count(*)` | 266 | 108 |
| The 1st column | 309 | 173 |
| The 6th | 525 | 190 |
| The 16th, which is the last | 1,005 | 232 |
| All 16 columns | 1,548 | 842 |
| The last of 300 short columns | 883 | 42 |
| 16 columns, all values in quotes | 1,556 | 256 |
| 20 columns, 80% nulls | 1,748 | 761 |
| 4 columns with long texts | 75 | 69 |

- **On 10 kinds of synthetic files,** it's 2.2 to 9.3x faster than the better of DuckDB and DataFusion. They differ in the number of columns, the length of values, nulls and quotes.
- **One column takes less than a third of the time of all of them,** as planned, in files with 16 or more columns. With only 2 columns or with long texts, reading memory takes most of the time, so it's 55 to 77%.
- **What's left is converting values,** which takes most of the time if all columns are needed.
- **`SELECT * ... LIMIT 10` got slightly slower,** with 1.09 instead of 0.94 ms, because every query generates its own kernel for finding columns.

### What didn't help

- Prefetching values before they're converted.
- Mapping the file's memory in larger steps.
- Loading the marks again every few columns.

Source: scripts in `local/experiments/csv`, which aren't checked in. `cargo bench -p cli -- csv,` has the queries on the large file

## Fast JSON

**Built** on 2026-12-24. It's faster than DuckDB, DataFusion and OctoSQL on all queries that were compared.

### How it works

- **It searches for all needed keys at once,** 64 bytes at a time, and never looks at other keys or values. That finds the right places, because the text `"size":` can't be inside of a string: quotes there have a backslash before them.
- **It looks for a quote together with one or two more bytes,** which are chosen from the sample, so that few other places look the same.
- **Nested objects have to be skipped,** because their keys could be the same. That's done in blocks of 64 bytes as well.
- **Long strings** are searched for their end only once, if the sample has at least 100 bytes per string on average.
- **Escaped characters** have two kernels, for few and for many of them. A few strings of each batch decide which one runs.
- **Unusual lines** go to the simple version from the base, one by one. These are lines where a needed key is missing that could be written in another way, for example.

### How fast it is

Best times in ms, measured by the agent that built it, on a busy Graviton5 with 4 cores. The synthetic files have about 100 MB. There are [careful ones](20261224-strings-to-csv-results.md#json-and-csv) for the book reviews:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| Book reviews, the 6th field, after the long text | 197 | 146 | 38.5 |
| Book reviews, the long text | 238 | 166 | 63.6 |
| Book reviews, 8 of 9 fields | 304 | 205 | 96.2 |
| Logs with 128 bytes in a line, 1st field | 86 | 53 | 5.8 |
| Logs, all 8 fields | 117 | 71 | 18.6 |
| Logs with their keys in random order, all | 138 | 102 | 24.9 |
| 50 fields, all | 249 | 101 | 18.6 |
| 200 fields, all | 899 | 175 | 34.2 |
| 20 fields, 30% of them missing, all | 157 | 159 | 46.2 |
| Nested values, all | 578 | fails | 18.1 |
| Text with `\n` and `\"`, all | 59 | 37 | 13.4 |
| Cyrillic as `\uXXXX` | 94 | 130 | 24.4 |

- **The first field takes 18 to 32% of the time of all fields,** as planned. The exception are files that are mostly text, with 41%, because most of the time goes to reading memory there.
- **Slow, but right:** some key names can't be searched for, such as those with more than 94 bytes, or that start with a space. Queries with them are as slow as before.

### Broken lines

**A line that's broken is an error, up to the end of the last field that's needed.** What comes after that isn't looked at, as [agreed](#choices). At first, the new kernel didn't notice broken lines at all, because it never looks at what's between the needed keys. Kuba didn't want that, and agreed to what the check costs on 2026-12-25. We tried 11 kinds of broken lines:

| Before or at the last needed field | DuckDB | DataFusion | Ours, at first | Ours |
|---|---|---|---|---|
| A comma is missing, or there are two | Fails | Reads it | Reads it | Fails |
| A value or a colon is missing, or a string isn't closed | Fails | Fails | Reads it | Fails |
| Anything else between two fields | Fails | Fails | Reads it | Fails |

- **How it works:** for 64 bytes at once, the kernel compares where a value or a key has to start with where one does, and whether colons and commas take turns. Within long strings, there's little to check. A line that looks wrong goes to the simple version, which finds out what's wrong and where.
- **What's still missed:** wrong words such as `tru` in fields that aren't needed, and within nested values, brackets of the wrong kind, a colon in a list, and a comma in place of a colon.
- **The sample** reads whole lines, so there, a broken line is an error wherever the damage is.

**What it costs,** in ms of CPU time, median of 7 processes that took turns, on a busy Graviton5 with 4 cores:

| | Without | With | |
|---|---|---|---|
| Logs with 128 bytes in a line, 1st field | 21.4 | 28.1 | +31% |
| Logs, a field in the middle | 20.5 | 32.7 | +60% |
| Logs, the last field | 17.1 | 29.1 | +70% |
| Logs, all 8 fields | 70.7 | 78.6 | +11% |
| 200 fields, the last one | 19.2 | 27.9 | +45% |
| 200 fields, all | 89.6 | 92.3 | +3% |
| Book reviews, after the long text | 129.8 | 168.9 | +30% |
| Book reviews, 8 of 9 fields | 360 | 375 | +4% |
| Nested values, all | 71.3 | 86.7 | +22% |
| `count(*)` | 15.3 | 14.9 | the same |

The check takes about 80 instead of 40 SIMD instructions for 64 bytes. For a single field that comes late, that's nearly all of the work. The times [above](#how-fast-it-is-1) are from before the check.

**Loose idea:** an option that turns the checks off, for files that are known to be fine. (Kuba, 2026-12-25)

### What behaves differently since then

- **The same key twice, in two spellings,** such as `"a"` and `"\u0061"`: the usual one counts, unless the sample had both.

### What didn't help

- Looking for any quote first, before comparing keys.
- Learning the order of keys if it isn't the one from the sample. That would gain about 15% in files where all later lines are different.
- Other sizes of pieces, from 256 KB to 2 MB.

Source: scripts in `local/experiments/json`, which aren't checked in, and `cargo bench -p cli -- json,`

## Who builds what

1. **The base, first:** a table made of text files, splitting, the sample, numbers and dates as kernels, both steps from above, and a simple version of both formats that works from SQL.
2. **An agent for JSON:** order of keys, escaped characters, nested values, missing fields.
3. **An agent for CSV:** SIMD for commas, quotes, line breaks in quotes, delimiters and headers.

Not included: JSON files that don't have one object in each line (Kuba, 2026-12-24), compressed files, reading into nested values, and options such as another delimiter from SQL.

## Testing

- **Random files with everything the formats allow,** compared with DuckDB, and split into pieces of a few bytes, so that every place gets cut at some point.
- **Later values that don't fit,** which must never read memory that isn't ours. The interpreter for kernels checks that.
- **The same queries as for Parquet,** on the same data in all three formats.

## Goals

- The same results as on Parquet, except for types that these formats don't have.
- Faster than DuckDB, DataFusion and OctoSQL on all queries, with few and with many columns. (Kuba suggested to include OctoSQL)
- **Unused fields are measured for every change:** a query over one of the first fields takes at most a third of the time of one over all fields, for files like the two above.

## Choices

Kuba agreed to these on 2026-12-24:

1. **A line that's broken after the last needed field isn't noticed.** DuckDB and DataFusion check all of it, and fail. That's the price for not reading it. It also means that if a key comes twice, the first one counts.
2. **`1.7` in a column of whole numbers becomes 2,** if it only comes after the sample, as in DuckDB. DataFusion makes it 1. **Loose idea** from Claude: make it an error instead, because nobody notices the change otherwise. Or [make the column wider](20261223-file-formats.md#column-types), and start over.
3. **Nested objects and lists become text,** as they are in the file.
   - **So does a JSON field with several types** in the sample, such as numbers and strings. Strings keep their quotes there, so `"5"` and `5` stay different. A field with only strings doesn't have them. Once we have a [`JSON` type](../current_status.md#10-json-type), all of these columns get it, as in DuckDB. (Kuba)
   - Whole numbers together with other numbers are `DOUBLE`.
4. **Empty fields in CSV are null,** also `""`, because both others do that.

Claude chose these while building the base:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| `007` in CSV | Text | 7 | Text |
| A CSV column with only `t` and `f` | True or false | Text | Text |
| `2.5` in CSV, after the sample only had whole numbers | 3 | Error | 2 |
| The same in JSON | 2 | 2 | 2 |
| An empty line in a CSV file with one column | Null | Left out | Null |
| Whole numbers in JSON that need more than 64 bits | 128 bits | Fails | `DOUBLE` |
| CSV lines with fewer values than others | Unclear | Fails | Null |
| CSV lines with more values than others | Unclear | Fails | The others are ignored |

And these came with fast CSV, also from Claude:

| | DuckDB | DataFusion | Ours |
|---|---|---|---|
| Delimiters that are found out | Several | Only `,` | `,` `\|` `;` and tab |
| Files with their columns in another order | By name | By position, and fails | By name |
| Names in upper and lower case in different files | Fails | Fails | They match |
| A file without one of the columns | Fails | Fails | Only fails if a query needs it, as for Parquet |
| The first line is `1.5,a`, and the second `2,b` | Names | Names | A row, because numbers fit numbers |
| `;` between values that have decimal commas, with a header | Splits at `,` | A single column | Splits at `;` |
| Dates and timestamps in the same column | Text | Timestamp | Timestamp |
| Timestamps with `Z` or `+02:00` | Keep their time zone | Converted to UTC | Converted to UTC |
| Timestamps without seconds | Timestamp | Text | Timestamp |
| More than 6 digits for a second | Cut | Nanoseconds | Nanoseconds, see below |

**The last row is different by now:** if the sample has more than 6 digits, the column is a [`TIMESTAMP_NS`](20261223-sql-semantics.md#nanoseconds), as in DataFusion, and as for Parquet. This is the same in JSON. A date that's too far away for that is then an error, also as in DataFusion. (Kuba asked for one of the two behaviors instead of a mix, and left the choice to Claude)
