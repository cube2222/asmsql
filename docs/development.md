# Working on this project

How to test, measure and set up a machine. The rules are in [AGENTS.md](../AGENTS.md).

## Commands

```sh
ALONE=1 scripts/heavy.sh scripts/test.sh                           # the whole suite, about 12 minutes
scripts/heavy.sh cargo test --workspace --test queries -- joins::  # some tests
BY_HAND=lists cargo test --workspace --test queries -- by_hand     # one file of the end-to-end suite. All of them take 30 s
scripts/compare/compare.py main                                    # our speed against an earlier version, in turns
scripts/quick_check.py <before> <after>                            # whether a change makes any of 21 common queries slower, half a minute on one core
ALONE=1 scripts/heavy.sh cargo bench -p cli -- tpch                # queries with "tpch" in their name, against the others
ALONE=1 scripts/heavy.sh cargo bench -p cli -- all                 # all queries, about 15 minutes
scripts/semantics/compare.py                                       # small queries in PostgreSQL, DuckDB, DataFusion and ours
scripts/semantics/differences.py [syntax] [--seed=2 --random=9999] # 51,000 small questions, and where all three others agree and we don't. A minute or two
scripts/semantics/typical.py [--write]                             # queries as people write them, in all four engines. `--write` stores the results for the test
scripts/semantics/accuracy.py                                      # how far sin, ln, power and so on are away from the exact results
scripts/growth.py                                                  # which queries of TPC-H and TPC-DS get slower than their data grows, about a minute
scripts/standard/run.py --scale 100 --hits 100                     # ClickBench, TPC-H, TPC-DS and JOB at any size, also in ClickHouse. See benchmarks-large.md
scripts/new_process.py                                             # what a new process does before its query runs, by timing single functions
scripts/scaling.py local/data/growth/tpcds "tpcds 59"                 # how well a query uses many cores, and when each of its steps is done
scripts/sqlstorm.py                                                # random queries of SQLStorm. Needs 10 GB
scripts/add_workspace.sh <name>                                    # a copy of the repository for a subagent, in local/workspaces
```

- **Always test with `--workspace`.** With `-p`, cargo may choose other features, and compiles nearly everything again.
- **After a change to `runtime`,** run `scripts/heavy.sh cargo build --workspace` before the tests are compiled. Otherwise, cargo compiles its library with and without the tests at the same time, which needs more memory than a job may have. `heavy.sh` then starts again with one crate at a time, which takes longer.
- **What makes builds slow:** if the parts of a crate are optimized together, one changed line compiles most of it again, and a second time for its unit tests. So `Cargo.toml` turns that off, and a line in `compiler` takes 44 s of CPU time instead of 308. Fewer parts for `runtime` and `opt-level = 1` [weren't worth it](research/20261228-generating-code.md#faster-builds).
- **To measure builds again,** change a line and run `scripts/heavy.sh cargo test --workspace --no-run --timings`. It writes a page with the time of each crate to `target/cargo-timings/`. Other settings can be tried without changing a file, such as `CARGO_PROFILE_DEV_CODEGEN_UNITS=16`, but each needs a full build, so use another `--target-dir`. With other jobs around, compare CPU time and not the clock: `journalctl --user -u 'heavy-*'` has it for each job.
- **`cargo bench -p cli -- all --others`** also measures DuckDB and DataFusion again, over an hour. That's only needed if their version, the data or the machine changes. `scripts/duckdb.sh` compiles DuckDB for the local CPU.
- **Your own `~/.config/asmsql/init.sql` doesn't change tests and benchmarks.** `.cargo/config.toml` and our scripts set `XDG_CONFIG_HOME` to a folder that isn't there, so `cargo run` leaves it out as well.
- **DuckDB's answers for the end-to-end suite** are stored in `/tmp/asmsql-duckdb-results`. If a query, a file or DuckDB's version changes, it runs again.
- **If `heavy.sh` stops a group for lack of memory,** it prints no result, and a pipe such as `| tail` hides the exit code. So use `set -o pipefail`, or check that each group has its `test result`. `by_hand`, `joins::` and `recursion::` together are too much for one job, but fit as three at the same time.
- **Random tests** get other numbers with `RANDOM_SEED=7`. `LONG=1 scripts/heavy.sh scripts/random_tests.py 45` runs all of them with new ones for 45 minutes, a few at a time, and prints how to repeat each failure. With `ALONE=1`, more of them run at once.
- **To look at one random query with subqueries,** run `subqueries::try_queries` with `--ignored --nocapture`. `SUBQUERY_SEED` is the seed that's printed next to the query, and `SUBQUERY_SQL` has one or more queries, one per line. `SUBQUERY_WAY` is the number of the way to run it, where 0 is the usual one. If a test crashes or never ends, `SUBQUERY_PRINT=1` prints each query before it runs.
- **Vortex files for the tests** are written by `scripts/vortex_files.py <folder for packages>`, with three versions of the official library. It needs `uv`, and compiling a small Rust program takes a few minutes the first time.
- **After larger changes to what goes to disk,** `scripts/on_disk.py` runs all queries that we have with tables, groups and sorted rows on disk, and compares the results with those from memory. That's the Join Order Benchmark, TPC-DS, TPC-H, `by_hand` and an eighth of the open part of SQLStorm, or all of it with `ALL=1`. It puts jobs of up to 5 minutes into the queue of `heavy.sh`.
- **After changes to how Vortex files are read,** `BROKEN_ALL=1 scripts/heavy.sh cargo test --workspace --release --test broken -- every_number` changes each number of all of these files to up to 19 others, which takes 13 minutes. Usually, it's only one in 23 of these changes.
- **New instructions** take one entry in `crates/backend/src/inst.rs`. The tests cover them automatically.

## Releasing a version

People install asmsql with `brew install cube2222/asmsql/asmsql`, which builds the newest version from source. The formula is in [homebrew-asmsql](https://github.com/cube2222/homebrew-asmsql), and a clone of that in `local/homebrew-asmsql`. Its settings let it use the login for this repository. For a new version, which only Kuba decides about:

1. Run `scripts/first_functions/remake.py target/release/asmsql`, so that [cold starts](#starting-without-anything-in-memory) stay fast. Set the `version` in `Cargo.toml`, run the whole suite, and push `main`.
2. `jj tag set v0.2.0 -r main` and `jj git push --tag v0.2.0`.
3. Download `https://github.com/cube2222/asmsql/archive/refs/tags/v0.2.0.tar.gz`, and put its name and `sha256sum` into `Formula/asmsql.rb`. Push that with `git`.

Before the first version, we built the archive with exactly the settings of the formula: `CARGO_PROFILE_RELEASE_DEBUG=0 cargo install --locked --root=<folder> --path=crates/cli`. That's worth doing again if something about the build has changed.

## Starting without anything in memory

A query needs 2 to 3 MB of the program's 36 MB. So release builds put the functions of typical queries at its start, which takes the first run of `SELECT 1` from 224 to 36 ms on a disk with 125 MB/s, and saves [about 150 ms for other queries](research/20270102-cold-runs.md#loading-the-program). Without that, they're all over the program, and the system reads nearly all of it in 240 pieces, one after the other.

- **`scripts/first_functions/list.txt`** says which ones these are, and `scripts/lld-cc.sh` tells the linker. It's only a hint. A function that isn't in there works as well, but is read on its own. So the list can be older than the code: after a day with very many changes, 6% of its functions were gone.
- **`scripts/first_functions/remake.py <program>`** makes it again in a few seconds, on Linux. With `--check`, it only says how many functions are missing. It runs 15 queries over tables of a shop that it makes itself. They are about what people do with any data, and never come from a benchmark, so that benchmarks stay a fair test.
- **It also works on the Mac:** on a MacBook Air with an M4, a cold start takes 45 instead of 73 ms (medians of 10 rounds in turns, with `sudo purge` before each), and a warm one as long as before. 90% of the functions in the list are within 8.8 MB there, instead of 32.7. Nobody has looked into why the others are still spread out.
- **To measure it,** take the program out of memory with `posix_fadvise(DONTNEED)` after `fdatasync`, and look at the page faults and the bytes read (`getrusage`), not only at the time. That doesn't work while the program is running, or for a file that was just written.

## Measuring

- **Run `scripts/quick_check.py` before you hand in a change to what every batch goes through,** also if it's a fix. It takes two programs from `cargo build --release -p cli --bin asmsql`: one from before the change, and one with it. A copy of row numbers with `extend(rows.into_iter().flatten())` in place of `extend_from_slice` once made TPC-H Q1 80% slower, because such an iterator goes through them one by one.
- Only compare versions in turns, never with numbers from another time. Below about 3%, `compare.py` can't show a difference.
- Two builds of the same code can differ by up to 12% in CPU time for queries that spend their time on the footers of Parquet files, and they do so in every run. So compare with a second build before looking for a reason in the change. Even the same program can be 3% slower in every run than a copy of it that `cp` made, so copy both before comparing them.
- **Queries over many small files** depend on which thread gets which file. The best of 100 runs still differed by up to 4% between two measurements of the same programs. Pinned to a single core, such as with `taskset -c 5`, the medians of 60 runs of four versions were within 0.5%.
- **Compare the results as well,** and not only the times. A version with a mistake can be just as fast, and the files of the benchmarks don't have everything. For example, their pages never end within a batch.
- Short queries need a warm-up of about 0.1 s, and the first run of a query can take several times as long.
- On Linux, how a file got into the page cache [matters a lot](research/20261228-reading-files.md#how-a-file-got-into-the-page-cache). `cargo bench` takes care of that, other scripts don't.
- **That also goes for the programs themselves.** A program that was built an hour ago can take 0.7 ms longer to start than a fresh copy of the same file, which is 3 to 5% of a short query. So copy all versions right before you compare them.
- The MacBook Air gets up to 40% slower under sustained load. `cargo bench` waits until macOS doesn't slow down the CPU anymore, and says which queries got too hot anyway. Measure all engines in the same run there.
- **A new process shouldn't make anything that few statements need,** such as a list of all characters with another case. `cargo bench` hides that, because it runs each query many times. `scripts/new_process.py` finds it: each function should take at most about 0.5 ms longer than `SELECT 1`.
- Rust 1.95.0 crashes when it compiles `runtime` on the Mac. 1.101.0 works, such as with `cargo +1.101.0 bench`.
- Evenly spaced numbers, such as `i * 7919 % 1000`, compress to almost nothing. DuckDB's `hash(i)` doesn't.
- `perf stat` and `perf record` work on the remote machine since Kuba has set `kernel.perf_event_paranoid=1` on 2027-01-01, also with cycles, instructions, wrong guesses of branches and cache misses. After a restart, only Kuba can allow that again. `perf` doesn't know the names of our kernels. Without it, `local/experiments/optimizer/profile.rs` samples itself, and only its main thread. For all threads, and with a name for each kernel, there's the parked commit `9a703458`: [how it works](research/20261228-generating-code.md#which-share-unpacking-takes).

## Data and tools

They're in `local/`, which isn't checked in. `scripts/data.sh` makes the data, and `scripts/linux_setup.sh` prepares a whole Ubuntu machine.

- `data/tpch`, `data/tpcds`, `data/job`, `data/hits`: the benchmarks. `data/periods` has sessions and trades for joins by time, `data/bench` has synthetic columns, and `data/reviews` and `data/csv` are for JSON and CSV.
- `sqlstorm`: only `open` may be read.
- `tools`: DataFusion, PostgreSQL, and a DuckDB for the local CPU. Pass `-no-agent` to DuckDB.

## Machines

- **The remote machine,** `asm-compiler-claude-remote`, is where development happens. It's an `m9g.2xlarge` with 8 cores, 32 GB of memory and a disk of 200 GB. (Until 2026-12-28, it was an `m9g.xlarge` with half of that, so older times can't be compared) If memory runs out, it hangs completely, which is what `scripts/heavy.sh` prevents. There are no AWS credentials on it, but it can [read files on S3](#machines).
- **The benchmark machine** is an `m9g.2xlarge` in `eu-north-1`, and only a session on Kuba's laptop can start it: `local/aws/start.sh`, `stop.sh`, `sync.sh`, and `run.sh <command>`. It stops by itself after an hour. Everything in AWS is listed in `local/aws_resources.md`.
- **Files on S3** can be read from both machines, because the bucket lets their IP addresses in. No credentials are needed, and writing isn't possible. Its name and what's in it are in `local/s3_bucket.md`, and `scripts/s3_data.sh` made the files.
  - A single query: `AWS_REGION=eu-north-1 asmsql "SELECT count(*) FROM 's3://<bucket>/hits/*.parquet'"`
  - The benchmark: `S3_BUCKET=<bucket> AWS_REGION=eu-north-1 cargo bench -p cli --bench s3 -- <part of a name>`
  - **Requests cost money,** and the queries over 10,000 files need at least one for each file, for each of six contenders and five rounds. So run single queries, or only a part of the benchmark, and all of it only when Kuba asks.
