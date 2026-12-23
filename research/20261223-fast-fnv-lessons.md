# Lessons from the fast FNV hash

Kuba pointed us to an earlier agent-built project, `~/dev/2026/go-performance-experiment`, as an example of what hand-shaped ARM64 code can do beyond a compiler. It computes FNV-1a, a hash that handles one byte at a time, for Go. Everything here comes from its `log.md` and source, and was measured there. We haven't rerun anything.

**How to read this:** the first two sections are facts. *Loose ideas* are things we might try, with no commitment.

## What happened

On an Apple M4 performance core, 1 MiB inputs:

| Version | GB/s | What changed |
|---|---|---|
| Plain Go | 1.1 | |
| Hand-written assembly, also unrolled 8x | 1.1 | Only better instructions |
| First bit-sliced version | 1.05 | New algorithm, but its parts still wait for each other |
| Two interleaved stages | 2.1 | Works on two chunks of input at once |
| Four interleaved stages, core on NEON | 5.0 | More overlap, `EOR3` and `PMULL` |
| Core split into two stages | 7.3 | Shorter dependency chain per iteration |
| Automatically tuned | 8.2 | Mostly instruction order and small variations |

- **Better instructions alone gained nothing.** Each byte depends on the previous one, which costs 4 cycles whatever the code looks like. The breakthrough was rewriting the math so that most of the work no longer depends on the previous byte.
- **Then overlap mattered most.** The CPU can only look ahead so far, so work from several iterations was interleaved by hand (software pipelining).
- **Exotic instructions mattered once the rest was right.** Replacing `PMULL` with ordinary instructions cost 40%, and replacing `EOR3` 7%.
- **Instruction order alone changed speed by up to 15%.** A small tuner tried 294 variants, checking each against the reference and timing it. It found the last step, from 7.3 to 8.2 GB/s.
- **Guessing the bottleneck often failed.** Removing a stage to see what it costs was misleading several times. Making a dependency artificially independent gave the right answer.
- **Short inputs gain little:** nothing up to 64 bytes, and about 1.5x at 128 bytes for the 7.3 GB/s version.

Source: `log.md`, stages 1, 3, 4, 5, 12, 13, 15 and 20

## What it already contains

- **A small compiler (`mc/`) in Go:** an IR of ARM64 instructions over virtual registers with a builder, an interpreter for testing without assembling, register allocation with spilling, and an M4 latency model. Values are either *variables*, which keep one register for the whole function, or *temporaries*, which are defined once and only live within one block.
- **Interleaving:** it can record a piece of straight-line code and merge several of them, optionally within a register limit. It doesn't support branches inside such a piece.
- **Measured M4 latencies and throughput,** in cycles: simple integer operations 1, `MUL` 3, `MADD` through its accumulator 1, most NEON operations 2, L1 loads 4-5. About 7.5 simple integer operations and 3.5-3.7 NEON operations per cycle.
- **Machine-checked proofs** in Lean that several of the kernels compute the right hash.

Source: `mc/`, `bench/`, `proof/`, `log.md` stages 1-3 and 23

### Limits of its compiler

It was built to generate a few hash kernels ahead of time, not to compile queries while they run:

- It writes Go assembly as text, and leaves encoding to the Go assembler. There's no encoder and no JIT memory.
- Adding an instruction means editing several places by hand: the opcode list, builder, emitter, interpreter, latency table and dead code elimination.
- It only spills general purpose registers. Running out of vector registers is an error.
- It has no vector compares, table lookups, widening multiplies or calls.
- Its comments mention a list scheduler, but only the flag for it exists.

Source: `mc/ir.go`, `emit.go`, `regalloc.go`, `spill.go`

## Loose ideas

- **Look for serial chains first.** This kind of win needs work that is limited by dependencies, not by memory. Snappy was the first case we tried: each element's position depends on the one before. Interleaving three pages helped, but changing the calculation, so that most of the work doesn't depend on the previous element, helped more. A single page is now about twice as fast as with Google's version. ([Results](20261223-snappy-experiments.md#1-a-faster-loop)) Memory-limited loops, like the simple filter, can't gain this way.
- **Interleave stages in generated loops.** Loop bodies without branches make this possible.
- **Use the tuner approach for our kernels,** as evidence that [searching offline](20261223-compiling-queries.md#loose-ideas) can work.
- **Borrow from `mc/` rather than port it:** the split into variables and temporaries, interleaving within a register limit, and the measured latencies.
