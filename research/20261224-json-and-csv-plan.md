# JSON and CSV: detailed plan

For [step 5](../current_status.md#5-json-and-csv). Kuba asked for this plan on 2026-12-24.

**Status:** Kuba agreed to it on 2026-12-24, and [the base](#the-base) was built on the same day. The agents for JSON and for CSV come next. The facts behind it are in the [file formats note](20261223-file-formats.md#json-and-csv).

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
- **Values that aren't needed are skipped without looking at what's in them,** 16 or more bytes at a time: strings up to their closing quote, and nested objects up to their last bracket.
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
- **Types:** `BIGINT`, `DOUBLE`, `BOOLEAN`, `DATE` and `VARCHAR`, as in DuckDB. Timestamps follow once we have them.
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

**What's missing** is what the next two agents build:

- **JSON:** a generated kernel that finds the fields and guesses the next key, and kernels for strings with escaped characters and for nested values. Today, that's Rust code, which looks at one key after the other.
- **CSV:** marking delimiters, quotes and line ends with SIMD, which should fix the last column. Other delimiters are only known for `.tsv` files. Files with their columns in another order are an error, and so is an empty line before the header. The first line should also count as names if its values don't fit the types of the others, as in DuckDB and DataFusion.
- **Both:** timestamps are read as text, errors don't say in which line they are, and invalid UTF-8 isn't noticed. Nothing was measured on S3 or on the M4.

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
