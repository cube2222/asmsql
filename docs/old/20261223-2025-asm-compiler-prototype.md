# The 2025 asm-compiler prototype

Kuba's earlier project, written in Zig between 2025-10-26 and 2025-11-11, mainly to learn ARM64 instruction encoding. It lives in `~/dev/2025/asm-compiler`. All paths below are relative to that directory, at commit `808c6bc6`.

This note comes from reading the code, plus a disassembly of the `jit.bin` the project left behind. Claims taken from the project's `notes.md` are marked as such. Those are Kuba's notes, and large parts of them summarise conversations with Claude.

## What it does

It compiles a tree of `i64` literals, `add` and `sub` into an ARM64 function, then calls it. The demo in `main` adds up 129 ones in a deeply right-nested expression, which forces spilling.

The plan and expression types go much further than the codegen. Scans, filters, projections, predicates, columns, `mul`/`div`, floats, strings and bools are declared, but they either panic or have no codegen at all. There are no loops, branches, comparisons, calls or data access in the generated code.

Sources: `src/main.zig:251-378` (demo and types), `src/main.zig:606-741` (expression codegen)

## Instruction encoding

- **Instructions are structured values, encoded at the end.** `Instruction` is a tagged union with one variant per *encoding family* (e.g. "add/sub, shifted register"), not per mnemonic. `encode()` ORs together fixed bits and small field helpers such as `encode_rn` and `encode_12bit_imm`. (`src/main.zig:20-249`)
- **Aliases are variants that delegate.** `mov_reg_xzr` becomes `ORR` with the zero register, and `mov_reg_sp` becomes `ADD #0`. (`src/main.zig:95-116`)
- **Field widths are in the types.** Zig's `u12`, `u6` and `i7` keep most fields in range, and `@divExact` checks that pair offsets are multiples of 8.
- **Register 31 is ambiguous.** It is a single enum value, `xzr_or_sp`. Whether it means zero or the stack pointer depends on the instruction, and the types don't catch a mix-up. (`src/registers.zig:33`)
- **Patching is easy before encoding.** The prologue emits `sub sp, sp, #0`, and its immediate is filled in once the stack size is known. (`src/main.zig:439-450`, `476`)
- **Coverage is small.** It has add/sub, logical, move-wide, load/store with unsigned offset, load/store pair, and `ret`. It has no branches or flag-setting add/sub (so no `cmp`), and no multiply, FP or SIMD.
- **The encoder is generic over register type**, to leave room for virtual registers. Only physical registers are ever used.

There are no encoder tests. All the real tests cover the register allocator. The earlier Rust sketch shows how quietly this can go wrong: its `AddReg` sets bit 21, which selects the extended-register form of `ADD` instead of the shifted-register form. The result is a valid instruction with a different meaning (`add x0, x1, w2, uxtb` instead of `add x0, x1, x2`). The Zig version gets this right.

Sources: `experimentation/main.rs:33-38`, `src/main.zig:57-66`; [Arm A64 instruction set reference](https://developer.arm.com/documentation/ddi0602/2025-09) (linked from the project's notes; the bit 21 reading is mine and was not looked up there again)

## Register allocation

Allocation is greedy, on physical registers, and happens during codegen. Existing values are never evicted. If no register is free, the *new* value goes to the stack.

| Pool | Registers | Use |
|---|---|---|
| Scratch | x0-x4 | Within one operation; running out is `unreachable` |
| Slots, first choice | x19-x28 (callee-saved) | Values that live across other codegen |
| Slots, second choice | x5-x15 (caller-saved) | Same |
| Slots, last resort | stack, 8 bytes each | Same |

A hint picks the pool. The left operand gets a slot because it must survive evaluation of the right one. The right operand goes to scratch because it is used immediately.

Scratch use doesn't grow with expression depth, but it peaks at 3 registers (right operand, reloaded left operand, result), not the 2 claimed in `notes.md`. The disassembly shows x0, x1 and x2 in use.

Freed stack slots are not reused.

Sources: `src/register_allocator.zig:5-92`, `src/main.zig:678-798`

## Generated code and JIT memory

- The function always saves and restores all ten callee-saved registers, used or not. (`src/main.zig:423-438`, `486-501`)
- Literals use `MOVZ` plus a `MOVK` for each non-zero upper 16-bit chunk. `MOVN` is defined but unused, so `-1` takes four instructions. (`src/main.zig:610-655`)
- A code comment says Claude suggested that a `MOV` sequence beats a literal pool. It is marked "TODO: Benchmark this!" and there is no benchmark in the repo. (`src/main.zig:615-617`)
- There is no constant folding or immediate operand support. An immediate `ValueRef` existed briefly and was removed in `b602a06d`.
- The demo's `jit.bin` has 490 instructions: 129 literal loads, 128 adds, and mostly spill traffic, with 864 bytes of spill space. It also contains a redundant `mov x0, x0` before the epilogue.
- On Apple Silicon the sequence is: `mmap` with `MAP_JIT`, `pthread_jit_write_protect_np(0)`, write, `pthread_jit_write_protect_np(1)`, `sys_icache_invalidate`. (`src/main.zig:526-550`; a standalone C version is in `experimentation/jit_example.c`)
- Code size is capped at one page (4096 instructions with 16 KiB pages), and spill space must fit a 12-bit immediate. Neither limit is reported as a proper error. The mapping is never freed. (`src/main.zig:469`, `527-548`)

For debugging, it prints every instruction and dumps the page to `jit.bin`. `notes.md` also recommends Console.app for bus errors, since it reports details such as a misaligned `sp`.

## Where the notes and the code differ

`notes.md` describes a larger design than what was built:

- **Emission:** the notes propose appending raw `u32`s directly. The code keeps structured instructions and encodes them last.
- **Jumps:** the notes describe block IDs with a second patching pass. The code can create and mark blocks, but has no branches and no patching.
- **Register split:** the notes say 8 scratch and 15 value registers. The code has 5 and 21.
- **Operators:** the notes sketch push-based pipelines, where each operator passes its child a callback that generates the consumer's code. None of this was implemented.

## Open questions

- Is a `MOVZ`/`MOVK` sequence faster than a literal pool on Apple Silicon?
- `notes.md` says ARM prohibits unaligned atomics entirely. This machine (M4) reports `hw.optional.arm.FEAT_LSE2: 1`, an extension that relaxes atomic alignment rules, so the claim looks too strong. The FireARM paper (section 4.2) says the same about ARM in general. The exact rules still need checking.
- The performance claims in `notes.md` (about 4 cycles for an L1 load, negligible prologue cost, 2-3x slowdowns from wrong memory ordering) have no measurements behind them in the project. The last one matches the worst case in the [FireARM paper](../research/papers/bringing-compiling-databases-to-risc-architectures.pdf) (table 2): TPC-H Q1 ran 2.4x slower on an M1 and 2.7x slower on a Thunder X2. Most other queries there lost much less.
