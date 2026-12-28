# Review of the codebase: what's worth cleaning up

Kuba asked on 2026-12-25 whether cleanups are worth it before the [optimizer](20261225-optimizer-plan.md), if they make later work a lot faster. An agent read and measured for that, without changing anything.

**Status:** Kuba agreed on 2026-12-25 to build items 1 to 3 right away, and items 4 to 6 as a part of the optimizer's first step. The others are open. All suggestions are from Claude. "Measured" is CPU time on a busy Graviton5, once for each case.

**In short: the code is in good shape,** and the time goes into builds. Three small changes should cut that to about a third.

## What a change costs today

One changed line in `front_end/`, until all tests can run:

| | CPU time | Memory |
|---|---|---|
| `compiler`, the library | 144 s | 3.3 GB |
| `compiler`, again with its unit tests | 140 s | 2.8 GB |
| `runtime`, the library | 101 s | 1.8 GB |
| `runtime`, again with its unit tests | 113 s | 1.9 GB |
| The tests with whole queries | 59 s | 1.1 GB |
| 12 test programs of `compiler` | 64 s | 0.6 GB each |
| **All,** with the command line tool | **626 s** | |

A change only in the runtime costs 272 s. After that, a full test run compiles most of it once more, see the first item.

## Worth it now

### 1. The test script compiles nearly everything twice

`scripts/test.sh` first builds with `--workspace`, and then runs `cargo test -p runtime`. Cargo picks other features of `regex-syntax` for that, and builds `compiler` and `runtime` again: 394 s of CPU time for nothing, after 604 for the first step. Agents have the same problem when they switch between the two.

**To do:** use `--workspace` everywhere, and take the default features of `regex-syntax`. About 10 lines. It wasn't tried yet.

### 2. Less debug info

Test programs have full debug info, which nobody can use, because there's no debugger here. With `debug = "line-tables-only"`, backtraces still have line numbers. With 4 instead of 16 or more parts for each crate (`codegen-units`), a single build has less to do in parallel, but takes less CPU time.

### 3. The walk over the syntax tree is compiled seven times

63% of the machine code in the `compiler` library are copies of the SQL parser's code, because each of our visitors compiles the whole walk again. **To do:** let all of them go through two functions with `&mut dyn Visitor`. About 50 lines in 4 files.

**Measured for the `compiler` library:**

| | CPU time | Memory | Size |
|---|---|---|---|
| Today | 139 s | 3.5 GB | 371 MB |
| Only 2, without fewer parts | 106 s | 2.2 GB | 143 MB |
| Only 3 | 109 s | 2.4 GB | 284 MB |
| 2 and 3 | 84 s | 1.7 GB | 111 MB |
| 2 and 3, with 4 parts | **65 s** | 2.1 GB | 83 MB |

### As built

**All three are built** since 2026-12-25, and they do what was estimated. CPU time after one changed line in `front_end/`, on a busy machine:

| | Before | Now |
|---|---|---|
| Building all tests | 626 s | 336 s |
| What the test script then built again | 394 s | 0 s |
| **Together** | **1,020 s** | **336 s** |

- **The build folder** of the tests takes 2.8 GB after a full build.
- **`-p compiler` still compiles the SQL parser and a few others again,** which costs 223 s, because the runtime turns on a feature of a package that they use. So `--workspace` is the way to go: `cargo test --workspace --test queries -- joins::`.
- **`front_end/walk.rs`** has the two functions that all visitors go through.
- **`scripts/test.sh`** starts the test programs directly.

## As a part of the optimizer's first step

4. **One toolbox for changing plans.** Columns are positions in a plan, so each change has to renumber them. The tools for that exist two to five times, in `plan.rs`, `program.rs`, `joins/separate.rs`, `joins/tree.rs`, `joins/running.rs` and `front_end/tables.rs`. Every rule of the optimizer needs them.
5. **The runtime makes decisions of an optimizer, too.** `runtime/src/program.rs` decides which tables filter a subquery or a side of `INTERSECT`, and moves conditions into subqueries. And there are two ways to store a result, `Origin::Plan` and `Origin::Query`, of which only the second one can be filtered by other tables.
6. **One type for what's known about rows.** `Schema` and `Facts` have the same content, and are converted back and forth in three places.

## Any time

7. **Three tests take a quarter of the measured test time,** without a good reason: `json::broken_lines` starts about 30,000 engines, and `functions::medians` and `spreads` try every combination of everything.
8. **One test program for `compiler`** instead of 12.

## Later

9. **Running a program is recursive,** so independent parts can't start together, and there's no moment at which everything that's left can be planned again. That's the first part of the optimizer's step 4.

## Splitting the `compiler` crate

**Not now, according to the review.** It looked at where the machine code comes from:

| Part | Lines | Share of the machine code |
|---|---|---|
| Kernels for text, JSON, CSV, sorting and decompression | 16,600 | 10% |
| Plans and joins | 4,800 | 11% |
| Building and generating pipelines | 10,300 | 8% |
| Front end | 5,500 | 4%, plus 63% copies of the parser |

- **Kernels aren't what's expensive,** although they're nearly half of the lines. The front end is, because of the parser, and item 3 already removes much of that.
- **A split that helps needs six crates instead of four:** plans and kernels at the bottom, the front end and the planning side by side above them, and the runtime on top. Some code would have to change for that, because Rust only allows methods in the crate of a type.
- **Two numbers decide whether it's worth it,** both after items 1 to 3 and on a quiet machine: how long an incremental build takes, and a change in `joins/`. If that still costs more than about 40 s of CPU time for each build of `compiler`, it's worth asking again.
- **It's slightly above that,** measured on 2026-12-26 on a quiet Graviton5 with 4 cores, after changing a constant in `joins/`:

  | | `compiler` alone | All tests |
  |---|---|---|
  | With cargo's incremental builds | 44 s of CPU time, 19 s in total | 60 s, 23 s in total |
  | Without them | 70 s, 27 s in total | 378 s, 106 s in total |

- **So it's a question for Kuba,** but not an urgent one. A split would only come after the optimizer, which moves much of this code anyway. Incremental builds gain far more: agents had turned them off to save space on the disk, because each workspace needs several GB more with them. That doesn't matter if only one or two of them work.
- **The first step of the optimizer keeps it possible:** the front end returns a program that isn't optimized yet, and never calls the optimizer.

## What's fine

- **A new step in a pipeline touches five files,** but each one says something different, and the interpreters are what the tests compare with. The Rust compiler finds places that were forgotten.
- **Hardly any dead or copied code,** and no wrong `== Type::Text` anymore.
- **Conflicts in merges:** of 103 places in 50 merges, 36 were only imports.
- **The front end decides how subqueries become joins** while it looks up names. That's not nice, but well tested, and moving it would be a project of its own.

**What it read:** plans, pipelines, programs and the central files closely, the rest of planning and generating code more quickly, and only sizes and names for most kernels, S3, sorting, zstd and the backend. Incremental builds and 87 of 228 tests weren't measured.
