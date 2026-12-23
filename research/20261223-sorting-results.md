# Sorting: results

How `ORDER BY`, `LIMIT` and `OFFSET` work in the engine, how fast they are, and what we learned while building them. They are part of the [third slice](../current_status.md#1-third-slice-sorting-expressions-and-tougher-parquet-tests). Everything here was measured on 2026-12-23 on an AWS Graviton5 (`m9g.2xlarge`, 8 cores), because several agents were using the M4 at the same time. The M4 is still missing.

## How it works

### Rows are large numbers

Before sorting, each row is packed into one or more 64-bit words. First come the bits of its keys, then those of the other columns in the result:

```
ORDER BY a DESC, b                 a: 20 bits    b: 24 bits    c: 17 bits    unused
SELECT a, b, c                   ├─────────────┼─────────────┼─────────────┼────────┤
                                  max(a) - a    b - min(b)    c - min(c)
```

- **Comparing two rows is comparing two numbers.** Types, directions, and where nulls go only matter for packing. Null gets the number after the largest value, or 0 if nulls come first.
- **Every column only takes as many bits as its smallest and largest value need.** In TPC-H, order, part, supplier and line number of `lineitem` fit into one word together. In DuckDB's result, they take 28 bytes.
- **A key that's also in the result is only stored once.** Its value can be calculated back.
- **Floats** are turned into integers with the same order. Both kinds of zero are the same, and `NaN` is larger than infinity.

### Sorting all rows

1. **Each thread packs the rows that pass the filter,** without sorting anything.
2. **A sample of 16 rows per part gives the splitters.** These cut the range of all keys into up to 1,024 parts of about 64K words. A key with many rows gets a part of its own, which doesn't have to be sorted.
3. **All threads move the rows to their parts,** in two steps. First, they find the part of each row and count, and then they copy the rows to their final part.
4. **Each part is sorted by one thread.** It looks at the first bits where keys differ, just enough to tell most rows apart: two digits of 9 or 10 bits. Rows are scattered by the second digit and then by the first. The few that are still out of place are moved one by one.
5. **The words are unpacked** into rows of the result.

Some cases take less:

- **If the pieces that threads collected don't overlap,** steps 2 and 3 are skipped. That's how tables look that are in this order already, or in the opposite one. A part that's in order is only read once.
- **With `OFFSET` or `LIMIT`,** only parts with rows of the result are sorted.
- **Rows of more than two words** aren't moved while sorting a part. Pairs of their first word and a pointer are.
- **If many rows have the same first bits,** these are sorted on their own by the bits after them.

The splitters and the parts for repeated keys are the idea of [samplesort](https://arxiv.org/abs/1705.02257), which finds the part of a row in a tree of splitters without any branches. We only need that tree if keys are spread very unevenly.

### The best rows

With `ORDER BY` and `LIMIT`, each thread only keeps the best rows it has seen. Once it has twice as many as needed, it drops the worse half. The worst row that's left is the bound: generated code compares the key with it 8 rows at a time, and skips everything that isn't better, before it touches the other columns. Threads share the first word of the best bound.

If no row can be better than the bound, because all rows of the result have the smallest possible key, the query stops reading.

### Only `LIMIT`

Threads add their rows to a shared counter after each batch, and drop those that are too many. Once there are enough, nothing more is read. Without a filter, the footers say how many row groups that takes. With one, the query starts with a single row group per thread. So `LIMIT 10` on a file with 98 row groups reads one of them, or three with three threads and a filter.

Source: `crates/compiler/src/build/order.rs`, `crates/compiler/src/sort.rs`, `crates/runtime/src/sort.rs`, `crates/runtime/src/rows.rs`, and `slow_storage.rs` for what is read

## Against DuckDB and DataFusion

@@TABLES@@

## What made it faster

@@FASTER@@

### What didn't help

@@NOTHELP@@

## Rules for errors

Whether a query fails never depends on which thread is faster:

- **A row that isn't in the result can't fail because of the `SELECT`.** Its expressions are only calculated after sorting and limiting.
- **An error in a sort key or a filter always counts,** also for rows that the limit removes. The same goes for the sums of groups.
- **With only a `LIMIT`,** other rows are just as good as one with an error. So it only counts if there aren't enough others.

## Limits

- **All rows have to fit in memory,** once packed, and again as the result. Together with groups, they may take half of the machine's memory by default.
- **A row of the result can have up to 4,095 numbers.** A column that can be null takes two.

## Open questions

@@OPEN@@
