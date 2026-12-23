## Clarifications

Decisions made on top of `idea.md`. Where the two disagree, this file wins.

This file is written by Agents based on decisions made in conversations.

---

## Target

- ARM64 only for the foreseeable future, specifically the instruction set of the Apple M4.
- If amd64 comes later, it gets its own lowering. Duplicated work there is fine. Equivalence tests between the two lowerings keep them honest.

## Code generation

- There is a thin IR: ARM64 instructions over virtual registers, plus blocks and a few pseudo-ops (calls, constants, parallel moves). It is not a portable IR, so operator code can use any M4 instruction directly.
- A pipeline is one loop by default. It is split into several loops over a small batch where that pays off, mainly after selective filters (compact first) and before probing large hash tables (hash, prefetch, then probe).
- The number of rows per loop iteration is not fixed globally. The compiler may choose it per loop.

## Parquet

- Parquet comes first, before JSON and CSV.
- Generated code works directly on the raw Parquet value buffers, including the various types and encodings. We don't want a type-generic Rust Parquet reader that hands decoded arrays to generated code.

## Benchmarks and correctness

- ClickBench is a benchmark, not the goal. The engine must not be tuned to it at the expense of other workloads. Integer workloads in particular matter too.
- ClickBench is developed against a subset of the partitioned dataset. A few TPC-H queries are added because ClickBench has no joins.
- In-memory sources are used to benchmark operators without IO or decoding.
- End-to-end tests check results for equivalence with other engines, starting with DuckDB.
