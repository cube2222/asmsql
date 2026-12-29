# Writing files

How `COPY ... TO` writes CSV, JSON and Parquet files.

## The main idea

- **CSV and JSON are a query.** It returns a line for each row, so `concat` is the encoder: names and delimiters are constants in its code, and it goes by what's known about the values.
- **Threads write in the order of the table, without waiting for each other.** Whoever has the next part also writes everything after it that's there already.
- **A file appears all at once,** when it's complete.

## How it runs

```sql
COPY (SELECT a, s FROM t WHERE a > 5) TO 'x.csv'
-- runs the same as
SELECT a || ',' || csv(s) || chr(10) FROM t WHERE a > 5
```

1. **The front end** (`CopyTo::rows`) puts another query around the statement, for CSV and JSON. The planner merges both, and everything else is as for any other query. For Parquet, the statement stays as it is.
2. **The file is opened before anything runs,** so missing rights or folders are noticed right away. It has another name in the same folder. `NewFile` removes it unless it's finished, and signals that end the process remove it, too.
3. **Rows go to a `Target` instead of a result.** The writers of all queries with rows or groups (`rows.rs`) pass on their rows after each batch, with the number of the morsel. So these are never all in memory. If they have to be sorted first, or are left out later, they are collected as usual, and several threads take them from there.
4. **Lines** (`copy/lines.rs`) are copied into blocks of 1 MB.
5. **Row groups** (`copy/parquet/`) take a detour. Each thread turns its rows into columns while they are in the cache, in pieces of up to 16,384 rows. Pieces are put in order, and every 122,880 rows become a row group, wherever they're from. Whoever is free encodes it.
6. **`InOrder` puts parts in order.** If more than 64 MB per thread are waiting, those ahead wait. There's one exception: if nobody has started the next part, somebody still has to, so they go on.

**If the query runs again,** because a first way failed, everything that was written is taken back. That's not possible for a pipe. So if something in the query can fail, its rows are collected first there.

## What's decided while the query runs, and from what

- **Dictionary or not, for each column of a row group:** the number of different values. It has to be smaller, and at most a fifth of the values may be different.
- **Compressed or not:** the largest page. If Snappy saves less than a sixteenth, the column stays as it is.
- **Text or bytes:** if a text isn't valid UTF-8, the whole column is declared as bytes, so that others can still read the file.

## What's compiled at runtime

- **Lines,** as a part of the query. Texts that need quotes or escapes have kernels of their own (`text/csv.rs`, `text/json/string.rs`), which run once for each entry of a dictionary.
- **The compressor for Snappy** (`snappy/compressor.rs`).

**Plain Rust** finds dictionaries, packs bits, and writes pages and footers.

## What must never break

- **Statistics are exact, or say that they aren't.** Otherwise, others skip rows that they need.
- **A thread that works on the next part never waits,** or all of them would.
- **A file never has the order of the hashes that its next reader uses.** Rows of a grouping come in that order, so the seed depends on [the files that are read](../../crates/compiler/src/hash.rs).

## What it can't do well

- **Large row groups in the file that's read:** each is a single morsel, so with 1M rows in each, threads often wait for each other.
- **Only Snappy,** no other encodings but dictionaries, no page index, no folders and no S3 so far.

## Where things are

- `crates/compiler/src/front_end/copy.rs`: the statement, its options, and lines
- `crates/runtime/src/copy/`: `file.rs`, `in_order.rs`, `lines.rs`, and `parquet/`
- Tests: `crates/runtime/tests/queries/copy.rs` and `copy_parquet.rs`, where DuckDB and PyArrow read our files
