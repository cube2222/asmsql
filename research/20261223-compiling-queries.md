# Compiling queries to machine code

What we learned from papers about generating code for queries, and the design we've discussed for our own compiler. None of the design is built yet. Settled decisions are in [clarifications.md](../clarifications.md).

## What the papers say

### Generating machine code directly

- **It's mostly a win for compile time, not for the speed of the code.** Umbra's direct x86 backend, Flying Start, compiled TPC-H queries 108x faster than LLVM -O3, and its code ran 1.2x slower. ([Kersten et al. 2021](https://doi.org/10.1007/s00778-020-00643-4), table 3)
- **Register allocation matters most.** Of Flying Start's optimizations it had the biggest effect, cutting execution time by 32%. Replacing its simple heuristic with linear scan gained only 1% more, for 14% more compile time. (same paper, section 5.5)
- **It works on ARM too.** FireARM, Umbra's ARM backend, usually compiles a query in 1-5 ms. On an M1, its code was as fast as that of Umbra's quick LLVM mode: 0.09 s on average for TPC-H at scale factor 5, against 0.36 s for the DuckDB of that time. ([Gruber et al. 2023](papers/bringing-compiling-databases-to-risc-architectures.pdf), section 5)
- **Efficiency cores compile slowly.** FireARM took about 2.1x as long on the M1's efficiency cores. (same paper, section 5.2)

### Pitfalls on ARM

All from the FireARM paper, section 4.2:

- **A generic IR hides useful instructions.** Umbra IR was designed for x86 and has no multiply-add, so FireARM has to detect the pattern.
- **Too strong memory ordering is expensive.** Using acquire/release for all loads and stores made TPC-H Q1 2.4x slower on an M1 (79 to 188 ms). Other queries lost less.
- **8 and 16-bit arithmetic** has to be done in 32 bits, which costs extra instructions.
- **Large constants** need several instructions or a load.

### Structuring the compiler

- LB2 writes the engine like an interpreter whose operations emit code instead of running it. Operators pass each other callbacks, and code comes out in a single pass. ([Tahboub et al. 2018](papers/how-to-architect-a-query-compiler-revisited.pdf), sections 2 and 3)
- LB2 emits C and leaves register allocation and instruction selection to the C compiler. The authors see no point in database developers writing those themselves. So the paper doesn't cover the part that we'd write by hand.
- Umbra took over the callback structure, but emits its own IR. Its authors report generating code over 1000x faster than LB2, which needs 299 ms per TPC-H query on average, before the C compiler even runs. ([Kersten et al. 2021](https://doi.org/10.1007/s00778-020-00643-4), section 1)
- High-level optimizations are much easier on the query plan than on a low-level IR. The FireARM authors give removing a join as an example. (section 4.1)

## Design

### The IR

ARM64 instructions over virtual registers, almost one to one. Operator code can emit `tbl`, `bsl` or `shrn` directly, so there's no generic layer that hides them. On top of that:

- basic blocks and branches
- pseudo-instructions for calls, constants and parallel moves

Its main purpose is that separately written operators can be fused without coordinating registers. It isn't portable. A future amd64 backend gets its own lowering from the plan, with equivalence tests between the two.

### Register allocation

Things the allocator has to handle:

- **Two register classes,** general purpose and vector.
- **Consecutive registers** for multi-register `tbl` and similar instructions.
- **Overwritten inputs,** as in `bsl` and `mla`.
- **Flags,** which nothing may overwrite between a compare and its use.
- **Calls.** Only the low 64 bits of `v8`-`v15` survive one, so live vectors have to be spilled. ([AAPCS64](https://github.com/ARM-software/abi-aa/blob/main/aapcs64/aapcs64.rst))
- **`x18`** is reserved on Apple platforms. ([Apple](https://developer.apple.com/documentation/xcode/writing-arm64-code-for-apple-platforms))

### Encoding and testing

- Keep instructions as structured values and encode them last, as Kuba's [2025 prototype](20261223-2025-asm-compiler-prototype.md) does, because the allocator still has to fill in registers.
- Use separate types for SP and the zero register, which share the number 31.
- Check the encoder against an existing assembler. Mistakes can be silent: the 2025 Rust sketch encoded a valid `add` with a different meaning.
- Check whole queries against other engines. The comparison has to allow for float summation order, and for ties in `ORDER BY ... LIMIT`.

### When code is generated

- **Kernels per column** are generated when a new encoding or bit width first shows up, and then cached. The bit width is only known once a page has been decompressed.
- **A probe pipeline** could be compiled after its build side has finished, when the hash table's size is known.

## Open questions

- How long does generating one column kernel take, and how many distinct ones does a typical query need?
