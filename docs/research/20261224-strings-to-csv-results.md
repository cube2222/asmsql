# Strings, floats, functions, JSON and CSV: results

**There are [newer results](20261225-benchmark-results.md) for all of this,** with joins, subqueries and more. This note is still the place for how JSON, CSV and strings got faster.

How fast everything is that was built on 2026-12-24, and whether older queries got slower. All of it was measured on the evening of that day on a Graviton5 with 4 cores and 16 GB of memory (`m9g.xlarge`), with nothing else running. **The M4 and the Graviton5 with 8 cores are still missing,** so these numbers can't be compared with those in other notes.

DuckDB 2.0.1, DataFusion 56.0.0 and OctoSQL 0.13.0, best of 9 runs in ms (3 for OctoSQL). "Speedup" compares with the best of the others.

## In short

**We're faster on 221 of 223 queries,** apart from ClickBench's, which are [below](#clickbench-and-tpc-h):

| | Queries | Speedup | On average |
|---|---|---|---|
| Filters and sums on numbers | 40 | 1.5 to 4.0x | 2.3x |
| `GROUP BY` | 21 | 1.9 to 5.3x | 3.0x |
| Sorting numbers | 22 | 2.3 to 8.4x | 5.2x |
| Sorting text | 11 | 3.0 to 5.8x | 4.3x |
| The best rows, and plain rows | 27 | 1.0 to 9.5x | 2.5x |
| Expressions | 31 | 2.1 to 8.0x | 3.5x |
| Floats | 34 | 1.8 to 5.0x | 2.9x |
| Functions | 20 | 1.5 to 5.3x | 2.7x |
| JSON | 8 | 1.2 to 4.1x | 2.4x |
| CSV | 7 | 0.9 to 2.8x | 1.7x |
| TPC-H's Q1 | 2 | 2.0 and 2.4x | |

- **Slower:** only the last of 16 columns in a CSV file, where DataFusion is 1.2x faster.
- **About the same:** the 10 best rows by a number, with three strings in the result.

Source: `cargo bench -p cli -- all`

## ClickBench and TPC-H

**35 of ClickBench's 43 queries run,** over 10 of its 100 files, which have 10M rows. Together, they take 1.17 s, against 4.54 s in DuckDB and 4.14 s in DataFusion. On average, each is 2.5x faster than in the better of the two, and none is slower. The other 8 need `COUNT(DISTINCT)`.

| | DuckDB | DataFusion | Ours | Speedup | | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|---|---|---|---|---|
| Q01 | 3 | 1 | 0.8 | 1.3x | Q27 | 30 | 23 | 8.9 | 2.6x |
| Q02 | 4 | 4 | 1.3 | 3.1x | Q28 | 212 | 229 | 89.3 | 2.4x |
| Q03 | 13 | 10 | 3.2 | 3.1x | Q29 | 1,687 | 724 | 140.0 | 5.2x |
| Q04 | 14 | 10 | 3.3 | 3.0x | Q30 | 16 | 16 | 4.0 | 4.0x |
| Q07 | 6 | 1 | 1.0 | 1.0x | Q31 | 86 | 71 | 24.7 | 2.9x |
| Q08 | 5 | 4 | 1.6 | 2.5x | Q32 | 92 | 69 | 27.1 | 2.5x |
| Q13 | 74 | 54 | 22.2 | 2.4x | Q33 | 215 | 174 | 55.4 | 3.1x |
| Q15 | 79 | 60 | 24.0 | 2.5x | Q34 | 286 | 312 | 123.2 | 2.3x |
| Q16 | 46 | 48 | 20.5 | 2.2x | Q35 | 290 | 308 | 122.1 | 2.4x |
| Q17 | 122 | 121 | 49.5 | 2.4x | Q36 | 48 | 46 | 17.7 | 2.6x |
| Q18 | 102 | 119 | 34.1 | 3.0x | Q37 | 50 | 51 | 20.7 | 2.4x |
| Q19 | 218 | 216 | 76.8 | 2.8x | Q38 | 41 | 27 | 12.6 | 2.1x |
| Q20 | 5 | 10 | 3.3 | 1.5x | Q39 | 20 | 31 | 11.6 | 1.7x |
| Q21 | 203 | 188 | 72.6 | 2.6x | Q40 | 99 | 104 | 38.5 | 2.6x |
| Q22 | 149 | 176 | 74.2 | 2.0x | Q41 | 9 | 9 | 4.5 | 2.0x |
| Q24 | 215 | 848 | 52.7 | 4.1x | Q42 | 8 | 9 | 3.8 | 2.1x |
| Q25 | 30 | 22 | 8.6 | 2.6x | Q43 | 11 | 9 | 3.8 | 2.4x |
| Q26 | 49 | 32 | 14.3 | 2.2x |  | | | |  |

The two others only show times in whole milliseconds, so Q1 and Q7 are less certain. This was measured with the [fix below](#did-older-queries-get-slower), and everything above without it.

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| TPC-H's Q1, DuckDB's file | 43 | 73 | 21.3 | 2.0x |
| TPC-H's Q1, PyArrow's file | 73 | 149 | 30.5 | 2.4x |

Source: `cargo bench -p cli -- "clickbench, q"`, and the same with `"tpch q1"`

## Strings

Sorting 5M strings, together with a number:

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| Random, 32 bytes | 374 | 345 | 61.2 | 5.6x |
| Random, 4 to 12 bytes | 191 | 242 | 54.3 | 3.5x |
| 100 different ones | 252 | 139 | 26.0 | 5.4x |
| URLs with a long common start | 1,122 | 502 | 124.2 | 4.0x |
| 5,000 different URLs | 1,013 | 462 | 110.8 | 4.2x |
| Sorted already | 96 | 250 | 26.6 | 3.6x |
| Sentences, 30% nulls | 367 | 286 | 95.2 | 3.0x |
| Two keys, 100 different strings and a number | 276 | 323 | 47.8 | 5.8x |
| By a number, with URLs in the result | 251 | 197 | 42.2 | 4.7x |

The best rows:

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| `LIMIT 10`, random strings | 22 | 11 | 5.6 | 2.0x |
| `LIMIT 10`, URLs | 36 | 27 | 16.2 | 1.7x |
| `LIMIT 100000`, URLs | 500 | 410 | 58.3 | 7.0x |
| `LIMIT 10`, sorted already | 6 | 4 | 1.9 | 2.1x |
| `LIMIT 10` by a number, three strings in the result | 15 | 31 | 14.6 | 1.0x |
| The 10 best groups by a string | 64 | 66 | 33.4 | 1.9x |

Filters and groups with strings are among ClickBench's queries.

## Floats

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| Sums, from memory | 8 | 4 | 1.8 | 2.2x |
| Calculations, from memory | 10 | 8 | 2.1 | 3.7x |
| Dividing two columns, from memory | 31 | 30 | 12.9 | 2.3x |
| Many groups, from memory | 119 | 103 | 20.4 | 5.0x |
| Sorting, from memory | 197 | 318 | 39.7 | 5.0x |
| Sums, plain file | 30 | 28 | 12.4 | 2.3x |
| Many groups, plain file | 133 | 130 | 31.8 | 4.1x |
| Sums, file with split bytes | 36 | 18 | 9.1 | 2.0x |
| Many groups, file with split bytes | 138 | 121 | 29.1 | 4.2x |

## Functions

| Query | DuckDB | DataFusion | Ours | Speedup |
|---|---|---|---|---|
| The year of a date | 25 | 42 | 16.5 | 1.5x |
| The start of the month | 41 | 57 | 17.6 | 2.3x |
| The hour of a timestamp | 14 | 10 | 6.1 | 1.6x |
| `CASE` with numbers | 27 | 53 | 8.8 | 3.1x |
| `CASE` with text | 30 | 55 | 10.7 | 2.8x |
| `substring` as a key | 28 | 24 | 8.2 | 2.9x |
| Rows that match `error\|timeout\|retry` | 188 | 95 | 40.5 | 2.3x |
| `regexp_extract` as a key | 415 | 208 | 60.6 | 3.4x |
| All `[0-9]+` replaced by `N` | 522 | 279 | 64.8 | 4.3x |

Regular expressions are also [compared with RE2](20261224-functions-plan.md#regular-expressions), without a query around them.

## JSON and CSV

The same two files as in the [plan](20261224-json-and-csv-plan.md#what-matters-most): 852,000 book reviews in 1.05 GB of JSON, and 6M rows with 16 columns in 0.77 GB of CSV.

| Query | DuckDB | DataFusion | OctoSQL | Ours | Speedup |
|---|---|---|---|---|---|
| JSON, `count(*)` | 158 | 121 | 319 | 29.3 | 4.1x |
| The 1st field | 177 | 129 | 331 | 33.1 | 3.9x |
| The 6th, after the long text | 179 | 129 | 327 | 68.5 | 1.9x |
| The long text | 219 | 148 | 510 | 95.7 | 1.5x |
| 8 of 9 fields | 250 | 187 | - | 158.0 | 1.2x |
| Few rows left after a filter | 182 | 135 | 338 | 47.9 | 2.8x |
| `GROUP BY` text | 188 | 138 | 385 | 76.7 | 1.8x |
| `LIMIT` | 45 | 8 | 6 | 1.6 | 3.4x |
| CSV, `count(*)` | 338 | 207 | 2,376 | 75.6 | 2.7x |
| The 1st column | 344 | 227 | 2,675 | 80.9 | 2.8x |
| The 6th | 346 | 231 | 2,739 | 132.2 | 1.7x |
| The 16th, which is the last | 381 | 219 | 4,105 | 253.0 | 0.9x |
| All 16 columns | 622 | 521 | - | 388.8 | 1.3x |
| Similar to TPC-H's Q6 | 401 | 304 | 5,279 | 206.2 | 1.5x |
| `GROUP BY` | 387 | 271 | 4,557 | 191.8 | 1.4x |

OctoSQL can't run the queries without a number, and its times are for the whole process.

**Both got much faster right after this,** with [kernels that find the fields](20261224-json-and-csv-plan.md#fast-csv). Measured again on the same evening, on the same quiet machine:

| Query | DuckDB | DataFusion | OctoSQL | Ours | Speedup |
|---|---|---|---|---|---|
| JSON, `count(*)` | 152 | 113 | 304 | 16.1 | 7.0x |
| The 1st field | 171 | 120 | 325 | 19.2 | 6.2x |
| The 6th, after the long text | 172 | 120 | 309 | 32.0 | 3.7x |
| The long text | 212 | 142 | 526 | 54.4 | 2.6x |
| 8 of 9 fields | 240 | 181 | - | 89.4 | 2.0x |
| Few rows left after a filter | 173 | 126 | 324 | 21.5 | 5.9x |
| `GROUP BY` text | 180 | 129 | 373 | 41.6 | 3.1x |
| `LIMIT` | 44 | 7 | 6 | 0.7 | 7.6x |
| CSV, `count(*)` | 329 | 202 | 2,344 | 22.6 | 9.0x |
| The 1st column | 334 | 222 | 2,654 | 33.9 | 6.6x |
| The 6th | 340 | 226 | 2,728 | 39.1 | 5.8x |
| The 16th, which is the last | 373 | 213 | 4,078 | 48.0 | 4.4x |
| All 16 columns | 614 | 517 | - | 198.7 | 2.6x |
| Similar to TPC-H's Q6 | 392 | 299 | 5,250 | 63.1 | 4.7x |
| `GROUP BY` | 377 | 267 | 4,533 | 62.4 | 4.3x |

- **So we're faster on all 15 queries,** also on the last column of the CSV file.
- **JSON is a bit slower since then,** because it [checks for broken lines](20261224-json-and-csv-plan.md#broken-lines). That isn't in this table.
- **A part of the gain isn't from the new kernels.** Here, the files were read again before, [which matters a lot](20261223-execution-and-io.md#how-a-file-got-into-the-page-cache). In the table above, they weren't. The other engines gained up to 7% from that.

## Did older queries get slower?

**No, on average they are 3 to 5% faster than before the base for strings and floats.** 37 queries with numbers only, compared with revision `pkmumuop`. Medians of the best run in 6 to 9 processes, which took turns. The old version ran twice, and differed from itself by 0.5% on average.

- **With all cores,** the slowest ones took 3% longer, such as TPC-H's Q6 (8.8 instead of 8.5 ms), apart from very short ones, where up to 0.03 ms are added for planning and starting.
- **Queries that filter first gained the most:** `LIMIT 10` with a rare filter takes 1.8 instead of 3.2 ms, and a narrow filter on PyArrow's file 6.6 instead of 8.9.

**One thing had got slower, and is fixed.** The function that reads the header of a run of dictionary codes was used in one more place since the tracks. So the compiler didn't inline it anymore, and ClickBench's number columns have a run every 35 values. In ms, on one core:

| | Before the base | After it | With all tracks | Now |
|---|---|---|---|---|
| ClickBench, three sums | 11.55 | 10.73 | 11.16 | 10.29 |
| Counting ads | 10.67 | 8.63 | 8.33 | 7.43 |
| One counter | 1.54 | 1.61 | 1.69 | 1.60 |
| One user | 10.24 | 10.16 | 10.58 | 9.81 |

The [base had the same problem](20261224-strings-and-floats-plan.md#what-made-the-base-slower) with another function. Both were easy to find by sampling which functions run, and hard to see in the code.

The scripts for this weren't kept.

## Not measured yet

- **The M4 and the Graviton5 with 8 cores.**
- **The prototype's two string queries,** which ours should be within 10% of. The prototype needs Google's Snappy library, which this machine doesn't have.
- **JSON and CSV files on S3.**
- **Filters and groups with synthetic strings,** of different lengths, with nulls, and with few or many different ones. Only ClickBench's were measured here.
