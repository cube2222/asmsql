# Compiling queries to machine code

What we learned from papers about generating code for queries, what we plan for our own compiler, and some looser ideas. Most of the plan is built, for [simple aggregates](20261223-first-slice-results.md) and for [grouping](20261223-grouping-results.md).

**How to read this:** the *Plan* section is what we agreed to build. The *Loose ideas* section is things we might try, with no commitment. Decisions are in [clarifications.md](../clarifications.md).

## What the papers say

### Generating machine code directly

- **It's mostly a win for compile time, not for the speed of the code.** Umbra's direct x86 backend, Flying Start, compiled TPC-H queries 108x faster than LLVM -O3, and its code ran 1.2x slower. ([Kersten et al. 2021](https://doi.org/10.1007/s00778-020-00643-4), table 3)
- **Register allocation matters most.** Of Flying Start's optimizations it had the biggest effect, cutting execution time by 32%. Replacing its simple heuristic with linear scan gained only 1% more, for 14% more compile time. (same paper, section 5.5)
- **It works on ARM too.** FireARM, Umbra's ARM backend, usually compiles a query in 1-5 ms. On an M1, its code was as fast as that of Umbra's quick LLVM mode: 0.09 s on average for TPC-H at scale factor 5, against 0.36 s for the DuckDB of that time. ([Gruber et al. 2023](../research/papers/bringing-compiling-databases-to-risc-architectures.pdf), section 5)
- **A simple allocator is enough for queries, but not for all code.** TPDE is a newer back-end from the same university. It allocates registers, picks instructions and encodes them in a single pass. For all TPC-DS queries together, it compiled Umbra's code on an M1 in 0.067 s, against 7.3 s for optimizing LLVM, and the queries only ran 13% longer (1.06 instead of 0.94 s). For ordinary C and C++ programs, its code took 1.8x as long as optimized code, mostly because of register allocation and instruction selection. ([Schwarz et al. 2025](https://arxiv.org/abs/2505.22610), sections 5.2.3 and 7.2)
- **Efficiency cores compile slowly.** FireARM took about 2.1x as long on the M1's efficiency cores. (Gruber et al. 2023, section 5.2)

### Pitfalls on ARM

All from the FireARM paper, section 4.2:

- **A generic IR hides useful instructions.** Umbra IR was designed for x86 and has no multiply-add, so FireARM has to detect the pattern.
- **Too strong memory ordering is expensive.** Using acquire/release for all loads and stores made TPC-H Q1 2.4x slower on an M1 (79 to 188 ms). Other queries lost less.
- **8 and 16-bit arithmetic** has to be done in 32 bits, which costs extra instructions.
- **Large constants** need several instructions or a load.

### Structuring the compiler

- LB2 writes the engine like an interpreter whose operations emit code instead of running it. Operators pass each other callbacks, and code comes out in a single pass. ([Tahboub et al. 2018](../research/papers/how-to-architect-a-query-compiler-revisited.pdf), sections 2 and 3)
- LB2 emits C and leaves register allocation and instruction selection to the C compiler. The authors see no point in database developers writing those themselves. So the paper doesn't cover the part that we'd write by hand.
- Umbra took over the callback structure, but emits its own IR. Its authors report generating code over 1000x faster than LB2, which needs 299 ms per TPC-H query on average, before the C compiler even runs. ([Kersten et al. 2021](https://doi.org/10.1007/s00778-020-00643-4), section 1)
- High-level optimizations are much easier on the query plan than on a low-level IR. The FireARM authors give removing a join as an example. (section 4.1)

### Choosing between variants at runtime

Vectorwise kept several implementations ("flavors") of the same low-level function, and learned which to use from the costs it observed while running. The authors report consistent improvements on TPC-H, and less time spent tuning heuristics. We have only read the abstract. ([Răducanu et al. 2013](https://ir.cwi.nl/pub/21351))

## Plan

Not built yet, because nothing has needed them so far: repeated loops, calls into Rust, parallel moves, consecutive registers, and a peephole pass. Two things differ from the plan. Constants are loaded at the start of the function, not in front of each loop. And the run headers in dictionary codes and definition levels are read by Rust, which then calls a kernel for each bit-packed run.

```
plan → lists of loops → IR (ARM64, virtual registers) → register allocation → peephole → encode
```

How generated code is scheduled and fed with data is in [execution and IO](20261223-execution-and-io.md).

### Lists of loops

Each pipeline is first turned into a list of loops, as plain data. The filter query as one loop, and as two:

```
loop over batch                        loop over batch
  a = column a                           a = column a
  pass = a < 500000                      pass = a < 500000
  keep pass                              keep pass
  skip if none                           append row number to passed
  v = column v                         loop over buffer passed
  sum += v, count += 1                   v = column v at row number
                                         sum += v, count += 1
```

Then each loop is emitted from top to bottom. Every step takes the current rows and a mask of active ones, and returns the new ones. We keep LB2's idea of code that looks like it processes rows but has symbolic values, so how a column is stored is decided while emitting. We don't use its callbacks, because they hide the loop structure in which function calls which.

- **Variants are different lists,** so trying another shape doesn't need new code generation.
- **Loop bodies have no branches,** except for skipping the rest of a step when no row is active. So a value loaded in one place is valid everywhere after it, and instructions can be reordered freely. Looking up a group is the other exception, as the slots of a hash table have to be searched one by one. This only happens in loops that handle one row at a time.
- **Testing:** lists can be printed, and run by a slow interpreter.

We tried this with an interpreter in the [prototype](20261223-prototype-results.md), and checked it against DuckDB. It handled a string filter with `GROUP BY`, a join with several matches per row, a `CASE` with a division that can fail, mixed column widths, and a `LIMIT`. This is what it took beyond plain loops:

- **Repeating loops until a buffer is empty.** A join follows each chain by one entry per round, so that a round never produces more than a batch.
- **Actions between loops,** once per batch: claiming rows of a `LIMIT`, and growing a hash table before it could fill up.
- **A mask per step that can fail.** In a `CASE`, the division may only fail for rows that take its branch.
- **Rows per step differ per loop.** Strings go one row at a time, so they get their own loop after the SIMD filter.

The engine has since built the part for [grouping](20261223-grouping-results.md#loops), where a second loop goes through the buffered rows. Growing a table is left to Rust, between two calls of the generated code.

### Emitting code

- **Values are typed in operator code.** Lane types are Rust types, so adding an `I32x4` to an `I64x2` doesn't compile. Below that they are plain virtual registers.
- **Constants move out of loops.** The builder puts them in front of the loop and reuses them.
- **Calls into Rust only happen on cold paths,** such as growing a table. Registers are saved around the call itself, so the hot loop doesn't pay for it.
- **Errors are returned as status codes.** Rust panics can't unwind through generated code.
- **A pipeline is several functions:** a decode kernel per column, plus the pipeline body. A small Rust loop calls them once per batch. They have to be separate because encodings only become known while reading. Decoding can also be a step inside a loop where the column formats allow it.

### The IR

ARM64 instructions over virtual registers, almost one to one. Operator code can emit `tbl`, `bsl` or `shrn` directly, so there's no generic layer that hides them. On top of that:

- basic blocks and branches
- pseudo-instructions for calls, constants and parallel moves
- compare-and-branch and compare-and-select as single pseudo-instructions, so that flags never appear in the IR

Its main purpose is that separately written operators can be fused without coordinating registers. It isn't portable. A future amd64 backend gets its own lowering from the plan, with equivalence tests between the two.

### One definition per instruction

Each instruction is defined once, in a table with:

- its encoding
- its operands: read, written, overwritten, or needing consecutive registers
- its text form
- what it does

The builder method, the encoder, the allocator's operand info, the disassembly and an interpreter all come from that entry.

### Register allocation

Values come in two kinds, as in the compiler of Kuba's [FNV project](20261223-fast-fnv-lessons.md):

- **Long-lived:** running sums, constants and pointers. Each gets its own register for a whole loop.
- **Short-lived:** everything else. Each is defined once, gets any free register, and gives it back after its last use.

One pass from top to bottom handles a loop body, because it has no branches apart from skipping the rest of a step. If long-lived values take up too many registers, some have to live in memory.

A simple allocator like this should be enough, given that linear scan gained Umbra only 1%. It has to handle:

- **Two register classes,** general purpose and vector.
- **Consecutive registers** for multi-register `tbl` and similar instructions.
- **Overwritten inputs,** as in `bsl` and `mla`.
- **Calls.** Only the low 64 bits of `v8`-`v15` survive one. ([AAPCS64](https://github.com/ARM-software/abi-aa/blob/main/aapcs64/aapcs64.rst))
- **`x18`** is reserved on Apple platforms. ([Apple](https://developer.apple.com/documentation/xcode/writing-arm64-code-for-apple-platforms))

SP and the zero register share the number 31, so they get separate types. Instructions stay structured values until the end, because the allocator still has to fill in registers.

### Testing

Mistakes can be silent: the [2025 Rust sketch](20261223-2025-asm-compiler-prototype.md) encoded a valid `add` with a different meaning.

- **Encoder:** print random instructions as text, assemble them with `clang`, and compare the bytes.
- **IR and allocator:** run random programs both in the interpreter and as machine code. Sometimes allow only a few registers, to force the allocator's rare paths.
- **Queries:** compare results with other engines. This has to allow for float summation order, and for ties in `ORDER BY ... LIMIT`.

### When code is generated

Column kernels are generated by the first worker that meets a new encoding or bit width, and then shared. On macOS, making JIT memory writable only affects the current thread, so other workers can keep running. ([Apple](https://developer.apple.com/documentation/apple-silicon/porting-just-in-time-compilers-to-apple-silicon)) On Linux, each kernel gets its own memory, which is made executable once the code is in it.

A pipeline's code can be swapped between morsels. Nothing uses this at first, but it leaves room for the ideas below.

## Loose ideas

Kuba likes these, but there's no commitment to build them, and hardly any of it has been tried. They rely on variants being cheap to generate, and on agents having plenty of time to search and test.

- **Race variants instead of estimating.** Raw files rarely have good statistics. Compile two or three versions (mask or compact, different predicate orders), try each on a few real morsels, and keep the fastest. The adaptive `GROUP BY` in the prototype is a simple case of this.
- **Search for the best kernels offline.** For small, hot pieces like bit unpacking and hashing, agents try many instruction sequences on the M4, check that they are correct, and keep the winners as templates. Compiling a query stays fast, because the search is already done. A tuner like this gave Kuba's [FNV project](20261223-fast-fnv-lessons.md) its last 12%, but only 3% for [Snappy](20261223-snappy-experiments.md#what-didnt-help).
- **Interleave several stages in one loop,** so that the CPU always has independent work. This was a big part of the FNV project's speedup, and needs loop bodies without branches, which ours mostly are. It only helps loops limited by dependencies, not by memory.
- **Specialize for the file, not just the query.** If min/max statistics prove that a sum can't overflow, use 64 bits and leave out the checks. If keys span a small range, skip hashing. The first of these is built for sums in `GROUP BY`, and null counts are [used in the same way](20261223-grouping-results.md#what-made-it-faster).
- **Compile a probe pipeline after its build side has finished,** when the hash table's size is known. Built for [joins](20261224-joins-plan.md#the-base) since 2026-12-24.

## Open questions

- What rules choose the loops for a query?
- How much do rounds and buffers cost for joins with small tables?
- How many morsels does it take to tell variants apart reliably, with performance and efficiency cores mixed?
