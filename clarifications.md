## Clarifications

Decisions made on top of `idea.md`. Where the two disagree, this file wins.

This file is written by Agents based on decisions made in conversations. Only decisions belong here. The research notes also contain loose ideas, marked as such, which are not decisions until they show up here.

---

## Target

- ARM64 only for the foreseeable future. The Apple M4 with macOS is the primary target. Linux on AWS Graviton5 (Neoverse V3) is a second one, for a full benchmark now and then. A test notices if generated code uses an instruction that one of them lacks.
- If amd64 comes later, it gets its own lowering. Duplicated work there is fine. Equivalence tests between the two lowerings keep them honest.

## Structure

- The code is split into four crates: the backend (instructions, IR, register allocation, encoding), the compiler (SQL to IR), the runtime (IO, scheduling, Parquet files), and the command line tool. The backend depends on none of the others.
- SQL is parsed with the `sqlparser` crate.

## Code generation

- There is a thin IR: ARM64 instructions over virtual registers, plus blocks and a few pseudo-ops (calls, constants, parallel moves). It is not a portable IR, so operator code can use any M4 instruction directly.
- A pipeline is first turned into a list of loops, as plain data, and each loop is then emitted from top to bottom. No callbacks between operators.
- A pipeline is one loop by default. It is split into several loops over a small batch where that pays off, mainly after selective filters (compact first) and before probing hash tables too large for the L2 cache (hash, prefetch, then probe).
- Rows per loop iteration and rows per batch start out as fixed sizes. The compiler may choose them per loop or pipeline later, but in the prototype this made [little difference](research/20261223-prototype-results.md#loop-shape).
- The instruction encoder can be structured however works best. It doesn't have to follow the 2025 prototype.
- Register allocation is one pass per loop. Long-lived values keep a register for the whole loop, and short-lived ones take any free register until their last use.
- A sum of integers that doesn't fit in 64 bits is an error. Only the final total decides, not the partial sums of threads or SIMD lanes. The same goes for each group of a `GROUP BY`. There, sums take 128 bits, or 64 if statistics prove that's enough. Tables in memory have min/max statistics for this as well.
- Arithmetic on integers and decimals that overflows is an error too, such as `a + 1` for the largest integer. The check is left out where statistics prove that it can't happen. A row that a filter removes never causes an error.
- Whether an error is noticed can depend on the plan, if it's in a row or group that the result doesn't need, such as a group that `HAVING` removes. That leaves the optimizer its freedom, in general. (Kuba, 2026-12-25)
- A cast or calculation that fails in the key of a join is an error, and doesn't just mean that there's no match. But that's only for rows that we get to anyway. Rows that are skipped because of another table, or because a `LIMIT` has enough, aren't checked, so it can depend on the plan whether a query fails. That leaves the optimizer its freedom. For no match, there's `TRY_CAST`. Conditions in `WHERE` only fail for rows that have a match everywhere, because a join is a condition that can remove a row, like any other.
- `avg` returns a 64-bit float. Its sum is exact and may be larger than 64 bits, and it's only divided at the end.
- In lists, `a[-1]` is the last value, as in DuckDB. In PostgreSQL, it's always null. (Kuba, 2026-12-27)
- `array_length(a, 1)` is the same as `array_length(a)`, also for an empty list, where both are 0 as in DuckDB. In PostgreSQL, the first one is null, and the second one doesn't exist. (Kuba, 2026-12-27)
- Strings take 16 bytes everywhere: the length, and then either the whole string if it has at most 12 bytes, or its first 4 bytes and an address.
- Decisions that depend on the data are made while a query runs, from what was measured, and not from what a benchmark happens to need. For example, in which order filters run, and whether an expensive one skips the rows that are already gone.
- Functions in queries, including complicated ones, become optimized code of our own, inlined where they're used. We don't call library functions for them, and don't derive code from C. That it's more work doesn't matter, as the project is agent-first. Calls into Rust are only for cold paths, such as growing a table.
- Each instruction is defined once. The builder, encoder, allocator info, disassembly and test interpreter come from that definition.

## Execution and IO

- Generated code is synchronous and never waits. Rust handles scheduling and IO around it.
- Tokio does the IO, and separate threads of our own do the CPU work.
- The optimizer starts out rule-based. E-graphs are deferred.
- Queries are planned again while they run, from exact numbers and measured performance, instead of relying on estimates. How far that goes is in the [plan](research/20261225-optimizer-plan.md). Planning should take a reasonable time compared with the query. (Kuba, 2026-12-25) Even 1 to 2 ms are mostly fine, if it's a good tradeoff. This is an analytical tool, so a query of 1 ms may take 2 if that makes longer ones noticeably faster. (Kuba, 2026-12-26)
- Later, there may be sources such as a remote PostgreSQL. So decisions must not assume that reading a table again is cheap, or returns the same. (Kuba, 2026-12-25)
- What's known about the number of rows are two separate things: the most that there can be, for everything that would give wrong results otherwise, and an estimate, which is only for speed.
- Scans only read the fields that a query uses. The eventual optimizer has to make sure of that for all queries, not only simple ones.
- Anything that has to wait mid-query, such as a lookup in an external database, splits the pipeline.
- `GROUP BY` first groups in a small table per thread, then merges partitions, and switches to partitioning rows directly if few of them share a group. Groups have to fit in memory for now, or the query fails. By default, they may take half of the machine's memory.
- On Linux, our programs tell the system's memory allocator to take memory in large regions, which also means that it keeps what's freed. That's up to the program, not the engine as a library, and we use neither another allocator nor a pool of our own.

## Parquet

- Parquet comes first, before JSON and CSV.
- Generated code works directly on the raw Parquet value buffers, including the various types and encodings. We don't want a type-generic Rust Parquet reader that hands decoded arrays to generated code.
- Files can come from somebody that nobody trusts. A bad file may return wrong results or crash the query, though a clear error is better. But it must never make us read or write memory that isn't ours, or run foreign code. That should cost as little speed as possible. (Kuba, 2026-12-26)
- The memory that reading a file takes counts towards the limit of the query, such as for pages and shared strings. (Kuba, 2026-12-27)
- Byte columns that a file doesn't label as text are read as text anyway. Both DuckDB and DataFusion need an option for that. If somebody needs it for data that really is binary, an option can be added later.

## Regular expressions

- `\w`, `\d`, `\s` and `\b` are about Unicode, as in Rust's `regex` and DataFusion, and unlike in DuckDB. Everything else follows RE2, including the `\p` classes.
- Patterns are supported even if matching them could take long, and none of them takes exponential time.
- A group that matched nothing is an empty string. Asking for one that the pattern doesn't have is an error.

## Order of rows

- Without `ORDER BY`, rows come in the order of the file or table, also with a filter or a `LIMIT`, as in DuckDB. So the same query on a file always returns the same rows.
- Across the files of a pattern, or the objects of a bucket, no order is promised. They happen to be sorted by name today, but that can go if it costs speed.
- Joins promise no order without `ORDER BY`, so that they can start with any table. That's also true within a recursion, where it can change from one run to the next. (Kuba, 2026-12-27)
- `string_agg(DISTINCT x, ', ')` without an order returns the texts in the order in which they first come. PostgreSQL sorts them, and DuckDB returns them in any order. Over a join, ours can change from one run to the next. (Kuba, 2026-12-27)
- `array_agg(DISTINCT x)` without an order returns the values in any order, as DuckDB does, because sorting them takes most of the time. (Kuba, 2026-12-27)
- With only a `LIMIT`, an error counts if its row comes before the last one that's needed.
- If a subquery in `FROM` has an `ORDER BY`, its order stays, as long as the query around it only filters and calculates.

## Subqueries

- Subqueries are always turned into joins or constants. They never run once for each row of the outer query.
- Everything that DuckDB can do with subqueries should work, as far as we have the feature at all. That includes those that are only connected with the outer query by an inequality.
- They can be nested to any depth, also in expressions, and each one can refer to any query around it.
- A recursion that certainly never ends is an error right away, but only if the result needs all of its rows. So there are no false positives. (Kuba, 2026-12-27)
- What happens with an error that no row of the outer query needs is up to whatever is fastest.

## JSON and CSV

- JSON files have one object in each line. Files with one large array, or with objects over several lines, are an error for now.
- Column names and types come from a sample of the first rows while planning, 1,000 by default.
- The parser is generated for these types, and may rely on them. If a later value doesn't fit, the query may fail or even crash with a good error message, or return anything for that value. It must never access memory that isn't ours. Fields that aren't in the sample don't exist.
- Fields that a query doesn't use shouldn't cost anything. After the last one that's needed in a line, the reader goes straight to the next line. So it doesn't notice if the rest of a line is broken.
- Up to that field, broken lines in JSON are an error, such as with a missing comma, or if a line was cut off. The check may miss some unusual cases, such as misspelled words in fields that aren't needed, but it's worth some speed.
- Nested JSON always has the type `JSON`, and so do fields with several types. Nested objects don't get types for their fields. Empty fields in CSV are null, also `""`. A number with a fraction in a column of whole numbers is rounded.
- Comparing JSON with a number, a boolean, a date or a timestamp means the same as casting it first. So `n->'x' > 5` is an error if the value can't be a number, as in DuckDB, because null would hide mistakes. For null, there's `TRY_CAST`.
- Comparing JSON with text reads the text as JSON, as DuckDB and PostgreSQL do. So `n->'x' = '"abc"'` matches the string, `= '7'` only the number, and `= 'abc'` is an error. For comparing with text, there's `->>`. Two JSON values are compared by how they're written, as in DuckDB, so 10 is smaller than 9.
- `->` and `->>` come before all other operators, also before `::`. So `n->>'x'::INTEGER` casts the field, unlike in DuckDB and PostgreSQL.

## Benchmarks and correctness

- The goal is an engine that's fast on general and diverse workloads. ClickBench and TPC-H are only indicators of that, and we must not overfit to either of them.
  - A design or an optimization needs a reason that holds beyond the two, and no query gets a special case.
  - Sizes, thresholds and choices between strategies are measured on varied synthetic data: different distributions, selectivities, numbers of groups, lengths, nulls and encodings. If the best choice depends on the data, it's made while the query runs.
  - Tradeoffs are fine if they make sense in general. For example, making one benchmark 50% faster and another 1% slower can be worth it, if the first one has a pattern that's common in the real world. What counts is how common the pattern is, not which benchmark it shows up in.
  - Integer workloads in particular matter too.
- ClickBench is developed against a subset of the partitioned dataset. A few TPC-H queries are added because ClickBench has no joins. For joins, the Join Order Benchmark comes on top, because its real data is much harder to estimate.
- Performance is compared with the latest versions of both DuckDB and DataFusion, compiled for the CPU that they run on, as our engine is. The official DuckDB only uses instructions that every ARM64 CPU has. (Kuba, 2026-12-25)
- SQLStorm is used as well, with thousands of queries that we didn't write. It must not be overfitted to either. (Kuba, 2026-12-25)
  - **Only the queries in `local/sqlstorm/open` may be read,** always the same tenth. This goes for every session and every agent. (Kuba, 2026-12-25)
  - **How that's done is up to Claude:** nobody unpacks `closed.json.gz`, or reads the other queries in their repository or on the web. For these, `scripts/sqlstorm.py` only prints totals. It may get more of them, such as why DuckDB doesn't finish, as long as they don't show what's in a query. If one has a wrong result or crashes, the script opens it. Being slow is no reason.
- In-memory sources are used to benchmark operators without IO or decoding.
- Where SQL leaves room, we check what DuckDB, DataFusion and PostgreSQL do. PostgreSQL is the gold standard for what queries mean. (Kuba) If they agree, that's a good reason to do the same. If they don't, we pick the more reasonable one, or something of our own. The [note on semantics](research/20261223-sql-semantics.md) lists what we found and chose.
- The queries of TPC-DS are used as well, to test whether results are right. The focus is on analytical queries, so its part that changes data is left out.
- End-to-end tests check results for equivalence with other engines, starting with DuckDB. Where we chose to behave differently, the tests say so.
