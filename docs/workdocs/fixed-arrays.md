# Arrays with a fixed length

For step 13 of the [action plan](../current_status.md). Kuba asked for it. Designed and approved on 2027-01-01. Where all numbers come from, and what others do, is in the [notes](../research/20270101-vectors.md).

**Goal:** the nearest rows by their embeddings, over files as they are, without an index:

```sql
SELECT id, title FROM 'docs/*.parquet' WHERE lang = 'en' ORDER BY embedding <=> [0.012, -0.034, ...] LIMIT 10;
```

**In short:**

- **Everything is about reading.** A distance over 768 floats takes 80 ns, as long as reading them from memory. We take 660 ns today, DuckDB 8,100 and DataFusion 4,200. The rest goes into levels and into making lists.
- **So vectors stay in the page.** A kernel gets their address there. That doesn't need a new type, and helps all queries that people write today.
- **The vector that's written in the query** should count as `FLOAT`. Today, its `1.2e-05` makes everything a `DOUBLE`, and the query takes 4.5 times as long.
- **The type `FLOAT[768]` comes after that.** It's mostly for queries that were written for DuckDB or pgvector.
- **No index, no early stop, and no first pass with fewer bits.** The last two bring too little for a file that's read once.

## What it could bring

CPU time of a whole call on one core for 50,000 vectors with 768 floats, in ms. The estimate came from what each part takes alone, but in memory that was mapped already. Mapping the file takes at least 10 ms more, and starting the program 3:

| | DuckDB | At first | Estimate | Measured after step 1 |
|---|---|---|---|---|
| Not compressed | 405 | 33 | 6 to 8 | 20 |
| The same, with the vector in the query | 538 | 149 | 8 to 11 | 23 |
| The same, and a filter leaves one row of 256 | 412 | 29 | 2 to 3 | 9 |
| Snappy | 408 | 36 | 12 to 16 | 22 |
| zstd | 519 | 121 | 95 to 105 | 107 |
| OpenAI's doubles, Snappy | 990 | 303 | 280 to 300 | 276 |
| Vortex | | 2,458 | | 36, and 29 for normal lists |

So files without compression gain a lot, those with Snappy on floats less, and the others hardly anything, because decompressing them takes most of the time. All four real datasets that we looked at use Snappy. For half of them, that's the good case, and for OpenAI's doubles the bad one.

## Reading without copying

**A vector in memory is only its numbers.** To the rest of the engine, it looks like a `BLOB`: 16 bytes with a length and an address. That address can be in a page of a file. Our lists can't do that, because each one starts with the number of its values.

```
list     [count, nulls?] [0.1] [0.2] [0.3]      made for each row
vector                   [0.1] [0.2] [0.3]      right in the page
```

**Any list without nulls has a vector in it,** 4 bytes after its start. So whoever can't do better makes lists as today, and nothing else has to change. `ListQuestion::Numbers` asks a reader only for the numbers.

**Parquet, step by step:**

1. **The levels of a page are only looked at as runs.** The one that says what's null is a single run if nothing is. The other one has two or three runs for each vector: a 0 where it starts, and then only 1s. So 768 levels are some bytes, and not 768 steps.
2. **If each vector of the page has the same length,** row *i* is at a fixed distance from the start. A filter that leaves few rows then only needs a multiplication for each of them, and never touches the others.
3. **A vector that goes on in the next page** is put together, as lists are today. With pages of 1 MB, that's one in 341.
4. **Everything else stays as it is:** nulls, other lengths, dictionaries, `BYTE_STREAM_SPLIT`, and short lists, whose levels aren't runs. A page decides that for itself.

**Smaller batches for wide columns** were an idea, because 2,048 vectors are 6 MB. They [brought nothing](../research/20270101-vectors.md#without-copying).

**Files that nobody trusts:** a kernel gets a vector only if all its numbers are in the page. That's one comparison for each page if all have the same length, and one for each vector otherwise. The new test for that is a page whose runs promise more than there is.

## The kernels

- **One for each function, type and length.** The length is known from the constant, so there are no leftovers and no checks within the loop. A row with another length is an error before the kernel runs. If the vector comes from a subquery, nobody knows its length while planning, and there's a kernel for any length, as today.
- **What's known about a constant is calculated once.** For the cosine, that's its own length, so two sums are left instead of three.
- **Doubles become floats on the way** if the other side is a `FLOAT`, which costs nothing if they come from memory.
- **Four or eight sums at a time?** On the Graviton5, four are faster in the cache (47 and 58 ns). The M4 has other units, so that stays an option of the kernel until somebody can measure it there.
- **Nothing changes for `LIMIT 10`:** each thread only keeps rows that are better than its worst one so far. Even with `SELECT *`, that's 40 ms instead of 33. If a query needs the vector itself as well, it's a list, and the distance uses the numbers in that.

## The type

| | |
|---|---|
| `FLOAT[768]`, `DOUBLE[768]` | A type of its own. Casting a list with another length is an error, and null with `TRY_CAST`. Text such as `'[1, 2, 3]'` works, too |
| `vector(768)`, `vector` | Other names for `FLOAT[768]` and `FLOAT[]`, as in pgvector |
| `INTEGER[3]`, `TEXT[2]` and others | Not supported, with an error that says so, as today. PostgreSQL ignores the number, but that would hide mistakes |
| `array_distance`, `array_cosine_distance`, `array_cosine_similarity`, `array_inner_product`, `array_negative_inner_product` | We have all of them for lists already. They take both kinds |
| `<->`, `<=>`, `<#>`, `<+>` | As in pgvector: distance, cosine distance, negative product, and the sum of all differences. DuckDB has the first two |
| All functions for lists | The array becomes a list first |
| Columns of files | Stay lists, also if the file says that the length is fixed, as in DuckDB |

**Arrays have no nulls in them.** DuckDB allows them, but then every distance is an error. pgvector doesn't allow them either.

## Where we go further

- **No copies.** As far as we know, all others copy the numbers out of the page first. Hardwood, a reader in Java, also looks at levels as runs, but then copies whole pages.
- **A filter saves reading,** because rows that it removes cost nothing.
- **The distance is as fast as the memory,** with a kernel for exactly this length. All eight cores together read 245 GB/s, so 1M vectors with 768 floats could take about 13 ms. Beyond that, only fewer bytes for each number help, which is step 4.

## Steps

1. **Distances without copying,** for lists in Parquet as people have them today. And numbers of a constant list become `FLOAT` next to a `FLOAT[]`. **Done, but it misses its bars:** the query over the plain file should have taken at most a third of the time, so 11 ms, and takes 20. With Snappy, it should have been half, so 18 ms, and it's 22. They couldn't be met. A whole call takes at least 18 ms: 3 for starting the program, and 15 for [mapping the file and reading it once](../research/20270101-vectors.md#without-copying). The bars came from an estimate that had forgotten both. No other query over lists got slower.
2. **Lists in Vortex,** with and without a fixed length, through the kernels for numbers. **Done:** the product takes 31 ms instead of 2,458, and `len(vector)` 3.
3. **The type and the operators.** Mostly the front end.
4. **Other numbers in files:** `FLOAT16` in Parquet, which is [planned anyway](small-fixes.md), and `halfvec`. Then `TINYINT[768]` with `sdot`, if somebody has such files. 50 GB/s with a byte for each number would be five times as fast as floats.
5. **Later, without an order:** `avg(embedding)`, pgvector's columns over PostgreSQL, and the nearest rows for each row of another table. For the last one, vectors are used again and again, so there a first pass with 8 bits pays off: 15 ns instead of 80.

Steps 1 to 3 are worth doing one after the other. Step 4 can wait for somebody who needs it.

## The state of step 3

There's a draft as a commit that begins with "wip: FLOAT[768]". It was never compiled.

- **An array is a list whose length was checked when it was made.** `Type::Array` is only known to the front end and to results, as `Type::Small` is, and `without_small` makes a list of it.
- **The cast is in `front_end/arrays.rs`.** It compares the size of the numbers in bytes, where a null adds one. So that's one check for the length and for nulls, and a distance after a cast still only asks a file for the numbers.
- **The parser doesn't know `<->`, `<#>` and `<+>`,** but splits them into `<` and the rest. The dialect puts them together (`arrays::next_operator`). They come after `+`, like `||`.
- **A text next to a vector is a vector as well,** as in `v <-> '[1, 2]'`. Its numbers are `DOUBLE` at first, and `FLOAT` next to a `FLOAT[]` if they fit.
- **DuckDB, tried by hand:** `UNION ALL` of two different lengths is an error, and in the draft it's a list. Results of functions such as `a || b` are lists in both. `FLOAT[0]` is an error, and 100,000 is the most.
- **Nulls are checked before lengths,** for constants and for rows. That's already so for lists. After a change there, all of `lists::` has to run, and not only the random tests.
- **Still to check:** `DESCRIBE`, `CREATE TEMP TABLE`, `COPY TO` and reading it again, and a query with a cast in the unit test in `runtime/src/wanted.rs`. The tests so far are in `tests/queries/arrays.rs`.
- **Each of the [open questions](#questions-for-kuba) is in one place:** nulls in `arrays::cast`, other types in `arrays::with_length`, constants in `are_small_floats`, and vectors of zeros in `vectors`, both in `list_functions.rs`.

## What stays out

- **An index** such as HNSW. It has to be stored somewhere, and we store nothing between calls.
- **Stopping a distance early.** With real embeddings, 58 to 64% of the numbers are needed anyway, and it only works for the distance, not for products.
- **A first pass with fewer bits over files with floats.** They have to be read as a whole for that.
- **Another order of the numbers in memory,** as in PDX. Turning them around takes longer than it saves.
- **Several threads within one row group.** A file with a single one is read by one thread, as in DuckDB. Datasets have many files or many row groups.

## Questions for Kuba

None of them stops us. They go to the [choices to review](choices-to-review.md):

1. **May arrays have nulls in them?** I'd say no, as in pgvector.
2. **Is a constant next to a `FLOAT[]` a `FLOAT`, also if it's written as `1.2e-05`?** I'd say yes. The results then only have the digits of a `FLOAT`, but so have the vectors in the file. DuckDB makes it a `DOUBLE` for `1.2e-05`, and a `FLOAT` for `0.000012`. In its documentation, all constants are cast.
3. **Is `INTEGER[3]` an error, or the same as `INTEGER[]`,** as in PostgreSQL?
4. **The cosine distance from a vector of zeros** is `NaN`, as in DuckDB and pgvector, and as it is today. DataFusion says null.
