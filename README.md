## asmsql (WIP)

asmsql is a command-line SQL query engine, which you can use to query data across files (parquet, json, csv) both locally and from S3.

* JIT-compilation of the hot path into ARM64 machine code
  * a typical TPC-DS query uses ~56 machine code kernels, all compiled in around 2 ms
* adaptive query plan adjustments based on live metrics
* much better performance than other similar engines (DuckDB, DataFusion, clickhouse-local), see [benchmarks](#Benchmarks)

Semantics-wise, it has a decent coverage of SQL syntax, including some less common constructs - subqueries, window functions, recursive queries, joins with ASOF, JSON, time zones, even lambdas. See the full feature-set in [features](docs/features.md).

## Why?

Ever since I built [OctoSQL](https://github.com/cube2222/octosql), I had a dream of building a query engine that compiles the vast majority of its hot path to machine code - not just expressions, but also file decoding, grouping, hash table operations, functions, regexp matching, decompression, and so on. This was largely impossible as a single-person side-project while maintaining wide SQL coverage, without spending way too much side-project time on it.

AI agents change that, and asmsql is purely agent-written, in a very hands-off way. However, don't be too discouraged by this - there's a lot of tests, including random ones, existing popular suites (TPC-H, TPC-DS, ClickBench, Join Order Benchmark, SQLStorm), and a lot of equivalence testing with other engines. Still, this is as of now a work in progress. If you want to use it, better do some randomized testing on your own queries.

Most of all, asmsql is an experiment in what is achievable these days with a couple weeks of agent time. The project gets inspiration and learns from the wider ecosystem, and you can see the myriad things it learns from (and how it adapts them) in the [references](docs/references.md).

## Benchmarks

On a 32 core 128 GB Graviton 5 instance ([details](docs/benchmarks-large.md))

TODO: add last column "vs next best" with stuff like 2.1x (as in 2.1x faster)
| Queries | DuckDB | DataFusion | ClickHouse | **asmsql** |
| --- | --- | --- | --- | --- |
| ClickBench | 8.14 s | 9.86 s | 4.67 s | 2.54 s |
| TPC-H | 16.81 s | 32.96 s | - | 6.03 s |
| TPC-H, without Q5* | 15.94 s | 31.20 s | 20.48 s | 5.65 s |
| TPC-DS | 46.56 s | - | 166.77 s | 15.80 s |
| TPC-DS, without Q72* | 45.84 s | 103.63 s | 156.26 s | 15.31 s |
| Join Order Benchmark | 4.64 s | 24.08 s | 7.77 s | 2.16 s |

On an Macbook Air M4 16GB 512GB ([details](docs/benchmarks-m4.md))

TODO: add last column "vs next best" with stuff like 2.1x (as in 2.1x faster)
| Queries | DuckDB | DataFusion | Ours |
| --- | --- | --- | --- |
| ClickBench | 2.87 s | 2.77 s | 0.89 s |
| TPC-H | 0.45 s | 0.67 s | 0.27 s |
| TPC-DS | 1.81 s | 3.53 s | 1.23 s |
| Join Order Benchmark | 5.33 s | 56.12 s | 2.64 s |

\* Some queries don't finish in reasonable times on some engines, so full results are shown without the respective engine, and partial results exclude the time from all engines.

While the project tries to avoid benchmaxxing, and there's many heavily optimized patterns that appear nowhere in the above benchmarks, the above **were** used to guide optimization work.

## Usage Examples

TODO: sample query, with result
TODO: sample explain analyze of moderately complex join

style it like

```
~> command
result
```

## Installation

TODO: Requirements (cpu architecture / mention processors modern enough to have all instructions that we use)

TODO: Build from source instructions.
