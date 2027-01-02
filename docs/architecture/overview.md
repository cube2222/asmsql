# From SQL to a result

How the engine works as a whole. More details: [planning](optimizer.md), [joins and subqueries](joins-and-subqueries.md), [grouping and sorting](grouping-and-sorting.md), [reading files](reading-files.md), [Vortex files](vortex.md), [tables of PostgreSQL](postgresql.md), [writing files](writing-files.md).

## The main idea

- **Every query becomes machine code of its own,** made for its types, its constants, and what's known about its data. DuckDB and DataFusion call functions that were compiled in advance, each for one operation on many values. Both ways [have their strengths](https://www.vldb.org/pvldb/vol11/p2209-kersten.pdf).
- **We choose the ARM64 instructions ourselves,** [without a compiler such as LLVM](../clarifications.md#code-generation).
- **Code is generated as late as possible,** when more is known, such as how a page of a file is encoded.

Each crate only uses those before it:

- **`backend`** turns functions into machine code. It knows nothing about queries.
- **`compiler`** turns SQL into these functions, and says what runs next. It knows nothing about threads, or where bytes come from.
- **`runtime`** reads tables, and runs the code on all cores. It knows nothing about SQL, or what's in the code.
- **`cli`** is the `asmsql` tool. In a session, [`typing.rs`](../../crates/cli/src/typing.rs) is about what happens while somebody types a statement, and [`session.rs`](../../crates/cli/src/session.rs) about everything else.

## How a query runs

```sql
SELECT l_suppkey, count(*), sum(l_quantity) FROM 'lineitem.parquet'
WHERE l_shipdate >= DATE '1998-01-01' GROUP BY l_suppkey
```

1. **Parsing** says which tables are needed, and the runtime opens them. A Parquet file's footer has the types, and the smallest and largest values.
2. **Planning.** The front end makes a **plan**: a chain of operators, such as scan, filter, group and sort. The planner improves it, and picks a **part** that can run now. After each part, the rest is planned again. Here, there's only one.
3. **Building pipelines.** A **pipeline** is what happens to rows until they have to be stored. Here, rows go into groups, the groups of all threads are merged, and complete groups become the result. Each pipeline is a list of loops, as plain data. This is the first one, a bit simplified:

   ```
   loop over batch                 SIMD, 8 rows per step
     keep l_shipdate >= 10227      days since 1970
     append row number and hash of l_suppkey to buffer
   loop over buffered rows
     find group l_suppkey at hash
     group.count += 1
     group.sum += l_quantity
   ```

   Groups are looked up one by one, so they get a loop of their own.
4. **Generating code.** Each step becomes a few instructions. The first one is a single comparison for every four rows.
5. **Running it.** The table is split into **morsels**, such as a part of a row group of a Parquet file. IO tasks fetch their bytes, and threads of our own, one per core, take those that are ready. For each **batch** of 2,048 rows, they get the needed columns, and call the pipeline. At the end, they merge the groups.

**A query has several pipelines** if rows are stored on the way: for groups, for sorting, and for all tables of a join but the last one.

**Generated code and Rust meet in plain functions.** These take pointers and a number of rows, and return a status. They never wait, get memory or call Rust. So before each call, Rust makes room for a whole batch, such as in the hash table.

## What a value looks like

- **Types:** generated code only gets text, and numbers with 32 or 64 bits. A date is a number of days, a decimal is its number without the point, and a float is its bits.
- **Nulls** are in a bitmap next to the values. There can be anything in their place.
- **Text takes 16 bytes:** the length, and then up to 12 bytes of text, or its first 4 bytes and an address. That can point right into a page of a file. JSON, bytes and lists look the same, and so do intervals such as `1 month 2 days`, which start with their length, and decimals that need more than 64 bits.
- **Structs are several values.** `{'a': 1, 'b': 2}` is a column for each field, and one that says whether the struct is there. A list of structs is a list for each of these, with the same lengths. A map is a list with its keys, and one with its values, so `m['a']` is the value at the place of the key. That goes for all queries within a statement, so only the front end (`front_end/structs.rs` and `maps.rs`) and the printing of results know about them.
- **Small integers are larger ones** with another name, also for most of the front end. Only what returns the same type asks for the exact one, such as `min` or a calculation. A result that may not fit is compared with the limits of its type, unless the bounds show that it does (`front_end/integers.rs`).
- **UUIDs are 16 bytes,** stored like a text, as files have them. (`text/uuid.rs`, `front_end/uuids.rs`)
- **Arrays such as `FLOAT[768]` are lists** with another name in the same way. Their length is checked once, when a list is cast to one. (`front_end/arrays.rs`)
- **Bounds** say how small and large a number can be, and whether it can be null. They come from statistics, filters, and earlier calculations.

**Bounds matter everywhere.** They decide how wide a calculation is, whether it's checked for overflow, and how large groups and sort keys are. In the example, `l_suppkey` has 64 bits in the file, but is at most 10,000. So four hashes are calculated at once, and a group only takes 16 bytes: 4 for the key, 4 for the count, and 8 for the sum.

## What's decided while the query runs, and from what

- **What runs next, and the order of joins:** stored results and samples
- **Order of filters:** measured time per removed row
- **Filtering before other columns are read:** rows left in earlier batches
- **Grouping in a small table first, or not:** how many rows share a group
- **How far to read ahead:** free memory, and whether a `LIMIT` may end the query early
- **Sharing a row group with other threads:** whether they have nothing to do, and how long the rest would take

**`asmsql --record` shows what was decided,** and each step with its rows and its time. Everything that runs has a `Cancel`, and says there what it does, as data. If nobody wants a record, that's a single check. (`record.rs`, and `record/layout.rs` for the texts)

In the example, 11% of the rows pass. After some batches, a separate filter runs first, and other columns are only read for the rows that are left.

## What's compiled at runtime

A **kernel** is a generated function that's ready to run:

| | For one query | Shared by all queries |
|---|---|---|
| **What** | Pipelines, functions of text | Decoding, decompressing, sorting, lookups of joins |
| **Made for** | Constants, types, bounds, layout of groups | Such as a type, encoding and bit width |
| **Kept** | Until the part is done | Until the process ends |

- **When:** the first thread that needs a kernel generates it, and others wait for it.
- **Versions:** a pipeline over a table has one for batches with nulls, and one without. Others are for batches where hardly any row passes, and for rows that a separate filter has left.
- **How long:** usually 50 to 100 µs. With [TPC-H's tables](../development.md#data-and-tools) at scale factor 1, the example takes 5 to 6 ms on 4 cores, and its 12 kernels 0.7, added up over all threads. (`asmsql --timing`)

**How a function becomes a kernel:**

1. **The IR** is just ARM64 instructions with any number of virtual registers. A single table defines all of them: their encoding, their operands, and what they do.
2. **Registers:** variables and constants choose first, starting with those that loops use most, and keep theirs. Short-lived values share the rest, in one pass from top to bottom. For queries, a simple allocator is [nearly as good](https://doi.org/10.1007/s00778-020-00643-4) as others.
3. **Memory:** the code gets pages of its own, which then become executable.

**Plain Rust** does what happens once per batch, page or morsel. It rarely handles single values, such as for storing a part's result, or unusual texts that a kernel leaves out.

## Errors, memory and cancelling

- **Overflow** is [an error](../clarifications.md#numbers). If bounds can't rule it out, SIMD loops let the CPU set a flag, which is read once at the end. Rows that a filter removed calculate with 0, so they never fail.
- **The memory limit** is half of the machine's memory by default. It covers groups, sorted rows, stored tables, new text, reading files, and the result. Above that, the query fails. Fetched bytes have their own budget, and reading waits for room.
- **Cancelling** is a signal that also stops reads. Threads look at it before each batch. Errors set it, and a `LIMIT` has a similar one.

## What must never break

- **Bounds include every possible value.** Otherwise, results are silently wrong.
- **Bounds never decide about memory,** because they can come from [a file that nobody trusts](../clarifications.md#parquet).
- **There's room after the end.** Loops read whole groups of 8 rows, and 64 bytes after a text.
- **An address in a text is only valid as long as its page.** Whoever keeps it for longer copies the text.
- **A group has the same hash everywhere,** with and without SIMD. Otherwise, it's there twice.
- **All versions of a pipeline do the same.**

**Tests compare each layer with something else:** encodings with `clang`, random pipelines with slow interpreters that check memory accesses, and whole queries with DuckDB.

## What it can't do well

- **The same query twice** generates its pipelines twice.
- **Results of parts** are stored completely before others read them.

## Where things are

- `crates/backend/src/`: `inst.rs`, `func.rs`, `allocate.rs`, `jit.rs`
- `crates/compiler/src/`: `front_end/`, `plan/`, `optimizer/`, `build/`, `pipeline.rs`, `generate/`
- `crates/runtime/src/`: `program.rs`, `schedule.rs`, `batch.rs`, `kernels.rs`, `limit.rs`, `record.rs`
- Tests: `crates/compiler/tests/`, `crates/runtime/tests/queries/`
