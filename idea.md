## Idea

The idea is generally a CLI SQL engine for querying files and other data sources. Kinda like OctoSQL, which I built a long time ago.

However, the main vision is that I would like it to be
- in Rust
- with well-structured async for IO (I had issues with DuckDB, described below)
- doing JIT compilation of queries to raw assembly code for almost all hot path operations - this includes operator routines (expressions, pipelines, inserting into hashtables, merging aggregates of different morsels, basically everything)
- We focus on ARM64 on Apple Sillicon, as the primary target. So you can treat this machine (Macbook Air M4) as the primary optimization target. We will likely want to also support amd64 at some point

Some extra notes / ideas, which are very loose and may not actually be the way to go:
- Embrace data parallelism, presumably do multiple loop iterations at once. Both for multiple instructions simultaneously and where possible, simd.
  - Possibly process tuples in batches of 4 in the loop, and then the tail in batches of 1? We can probably come up with something better.
- re OctoSQL, we can probably do much better, but e.g.
  - It used a parallelised jsonlines file parses, which distributed lines among multiple goroutines, and thus beat many other engines on json files due to this. The fastjson library also allowed only reading fields from the json lines that the optimizers kept in the plan (so effectively only fields that are used somewhere)
- Parquet decoding also via JIT, same for JSON
- Probably some file provider eg for blobs that will keep asynchronously downloading and providing files on a stream that the engine then starts morsels for
    - A while ago when I used duckdb this was a problem, and it was much faster by predownloading all files in go and running duckdb on the downloaded files. We have to make sure async IO that happens concurrenty to processing works well. With a good query engine, async IO (on e.g. S3) tends to become the bottleneck.
- Can have parallel “simple” and “optimized” variants of operators
    - First do an end-to-end working PoC of everything
    - Then optimize and go crazy
- Use egraphs for query optimization using https://github.com/egraphs-good/egg or https://github.com/egraphs-good/egglog? Or rules based? Or both?
- The ambitious goal is to be faster than clickhouse, duckdb, and datafusion.
- We’re doing this project agent-first, so
  - timelines are very different; a month's implementation work of complex stuff often takes minutes or hours
  - we can do stuff like raw asm emission everywhere quite easily, even though there's a lot of it to write out
- We can also have an optimization pass on the emitted asm itself
- Morsel driven parallelism
- Re architecture of the compiler, I do think that the how-to-architect-a-query-compiler-revisited.pdf paper is a decent approach, but again, you may be able to come up with something much better.
- With something like OctoSQL which doesn't do subquery decorellation (fwiw sometimes nested / lateral joins are valuable, esp. if joining with an external database that's too large and slow to scan and better handled using point queries), so a subplan may have to be run repeatedly. A subquery can also be in expression position (though ideally this we should be able to translate into something lateral join shaped I believe).
  - Nested scopes need to work well.
- My hope is that with direct query => assembly compilation (possibly without an IR even), while it's more work, we can take advantage of higher level structures and shapes to do stronger optimization of the asm code generated.
