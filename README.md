## asmsql (WIP)

asmsql is a command-line SQL query engine, which you can use to query data across files (parquet, json, csv) both locally and from S3, as well as databases (PostgreSQL).

* JIT-compilation of the hot path into ARM64 machine code
  * a typical TPC-DS query uses ~56 machine code kernels, all compiled in around 2 ms
* adaptive query plan adjustments based on live metrics
* comparable or better performance than other similar engines (DuckDB, DataFusion, clickhouse-local), see [benchmarks](#benchmarks)

Semantics-wise, it has a decent coverage of SQL syntax, including some less common constructs - subqueries, window functions, recursive queries, joins with ASOF, JSON, time zones, even lambdas. See the full feature-set in [features](docs/features.md).

## Why?

Ever since I built [OctoSQL](https://github.com/cube2222/octosql), I wanted to build a query engine that compiles the vast majority of its hot path to machine code - not just expressions, but also file decoding, grouping, hash table operations, functions, regexp matching, decompression, and so on. This was largely impossible as a single-person side-project while maintaining wide SQL coverage, without spending way too much side-project time on it.

AI agents change that, and asmsql is purely agent-written, in a very hands-off way. However, don't be too discouraged by this - there's a lot of tests, including random ones, existing popular suites (TPC-H, TPC-DS, ClickBench, Join Order Benchmark, SQLStorm), and a lot of equivalence testing with other engines. Still, this is as of now a work in progress. If you want to use it, better do some randomized testing on your own queries.

Most of all, asmsql is an experiment in what is achievable these days with a couple weeks of agent time. The project gets inspiration and learns from the wider ecosystem, and you can see the myriad things it learns from (and how it adapts them) in the [references](docs/references.md).

## Benchmarks

On a 32 core 128 GB Graviton 5 instance ([details](docs/benchmarks-large.md))

| Queries | DuckDB | DataFusion | ClickHouse | **asmsql** | vs next best |
| --- | --- | --- | --- | --- | --- |
| ClickBench (hot)\*\* | 9.86 s | 10.02 s | 4.06 s | **3.03 s** | 1.3x |
| ClickBench (cold)\*\* | 123.96 s | 182.84 s | **122.23 s** | 125.26 s | 0.98x |
| ClickBench score\*\* | 2.20 | 1.94 | 1.26 | **1.05** | |
| TPC-H, SF100\*\*\* | 16.81 s | 32.96 s | - | **5.98 s** | 2.8x |
| TPC-H, SF100, without Q5* | 15.94 s | 31.20 s | 20.48 s | **5.60 s** | 2.8x |
| TPC-DS, SF100\*\*\* | 46.56 s | - | 166.77 s | **14.70 s** | 3.2x |
| TPC-DS, SF100, without Q72* | 45.84 s | 103.63 s | 156.26 s | **14.25 s** | 3.2x |
| Join Order Benchmark | 4.64 s | 24.08 s | 7.77 s | **2.06 s** | 2.3x |

On a MacBook Air M4 16GB 512GB ([details](docs/benchmarks-m4.md))

| Queries | DuckDB | DataFusion | ClickHouse | **asmsql** | vs next best |
| --- | --- | --- | --- | --- | --- |
| ClickBench (hot)\*\* | 23.94 s | 32.96 s | 11.35 s | **8.36 s** | 1.4x |
| ClickBench (cold)\*\* | 27.80 s | 38.98 s | **17.28 s** | 17.97 s | 0.96x |
| ClickBench score\*\* | 2.08 | 2.42 | 1.41 | **1.06** | |
| TPC-H, SF1\*\*\* | 0.45 s | 0.67 s | not measured | **0.27 s** | 1.7x |
| TPC-DS, SF1\*\*\* | 1.81 s | 3.53 s | not measured | **1.23 s** | 1.5x |
| Join Order Benchmark | 5.33 s | 56.12 s | not measured | **2.64 s** | 2.0x |

These are totals, and we don't win every single query. With cold files, another engine is faster in most of ClickBench's.

\* Without the query that one of the engines doesn't finish in a reasonable time.

\*\* All 100M rows, with [ClickBench](https://github.com/ClickHouse/ClickBench)'s own scripts ([details](docs/clickbench.md)). Its score combines hot and cold times and the start of each engine, and lower is better.

\*\*\* Derived from TPC-H and TPC-DS, and not comparable to their official results. As with the Join Order Benchmark, queries are repeated in one process, with files in memory.

While the project tries to avoid benchmaxxing, and there's many heavily optimized patterns that appear nowhere in the above benchmarks, the above **were** used to guide optimization work.

## Usage Examples

```
~> asmsql "SELECT year(o_orderdate) AS year, count(*) AS orders, median(o_totalprice) AS median_price
FROM orders.parquet
WHERE o_orderpriority = '1-URGENT'
GROUP BY ALL ORDER BY year LIMIT 5"
year	orders	median_price
1992	45330	144195.885
1993	45363	144947.94
1994	45877	144406.49
1995	45445	143963.12
1996	46014	144277.615
```

Without a statement, it starts a session, where views, temporary tables, and what it knows about files stay until the end. The tab key completes names of columns, tables and files:

```
~> asmsql
asmsql 0.1.0. Type .help for help.
> CREATE VIEW urgent AS FROM 'orders.parquet' WHERE o_orderpriority = '1-URGENT';
> SELECT year(o_orderdate) AS year, count(*) AS orders, median(o_totalprice) AS median_price
FROM urgent GROUP BY ALL ORDER BY year LIMIT 3;
   year │ orders │ median_price
 BIGINT │ BIGINT │       DOUBLE
────────┼────────┼──────────────
   1992 │  45330 │   144195.885
   1993 │  45363 │    144947.94
   1994 │  45877 │    144406.49
3 rows, 5.43 ms
>
```

Statements can also come from a file, with `asmsql -f report.sql` or `asmsql < report.sql`.

Queries are planned further while they run. `EXPLAIN ANALYZE` shows the plan, and then the steps that ran:

```
~> asmsql "EXPLAIN ANALYZE
SELECT n_name AS nation, count(*) AS orders, sum(o_totalprice) AS total
FROM orders.parquet
JOIN customer.parquet ON o_custkey = c_custkey
JOIN nation.parquet ON c_nationkey = n_nationkey
WHERE o_orderdate >= DATE '1998-01-01' AND c_mktsegment = 'BUILDING'
GROUP BY nation ORDER BY total DESC LIMIT 5"
plan
top 5 by sum(o_totalprice) DESC
└─ group by n_name: count(*), sum(o_totalprice)
   └─ join (order picked at runtime) on o_custkey = c_custkey AND c_nationkey = n_nationkey
      ├─ scan orders     1,500,000 rows, 3/9 columns
      │    where o_orderdate >= '1998-01-01'
      ├─ scan customer   150,000 rows, 3/8 columns
      │    where c_mktsegment = 'BUILDING'
      └─ scan nation     25 rows, 2/4 columns

   step                                                        rows      time     start
   plan                                                                2.3 ms    0.0 ms
1  scan nation → build                                           25    0.8 ms    2.3 ms
     1/1 row groups, 2/4 columns, 0.0 MB
     max 1 row per key
2  scan customer → filter → probe nation → build             30,142    7.0 ms    3.2 ms
     2/2 row groups, 3/8 columns, 0.8 MB
     skipped 0/2 row groups by Bloom filter, 0/4 by dictionary
     max 1 row per key
3  scan orders → filter → probe customer → group by nation       25   14.2 ms   11.2 ms
     13/13 row groups, 3/9 columns, 17.7 MB
     1,500,000 probes, 1.8 ns each
     0 rows pre-aggregated (not measured)
4  sort → limit 5                                                 5    2.4 ms   25.3 ms

total 27.8 ms, compile 2.0 ms CPU (35 kernels)
```

## Installation

### With Homebrew

```sh
brew install cube2222/asmsql/asmsql
```

This builds it from source, which takes a few minutes, so that it's compiled for exactly your processor. `brew install --HEAD cube2222/asmsql/asmsql` builds the newest state instead of the last version.

### Requirements

* **A 64-bit ARM processor.** There's no x86 support. It needs ARMv8.2 with the instructions for dot products, AES and SHA-2, which every Mac with Apple silicon has, and AWS Graviton from the second generation on. `sha384` and `sha512` also need the instructions for SHA-512. It's only tested on an Apple M4 and on Graviton5 so far.
* **macOS or Linux**
* **To build it without Homebrew:** a recent stable [Rust](https://rustup.rs) (1.100 and 1.101 work, 1.95 crashes on macOS), and a C compiler, such as from `build-essential` or Xcode's command line tools

### Build from source

```sh
git clone https://github.com/cube2222/asmsql
cd asmsql
cargo build --release
cp target/release/asmsql ~/.local/bin/asmsql   # or anywhere else in your PATH
```

The binary is compiled for exactly the processor that builds it, so it may not run on an older one.

## License

[MIT](LICENSE)
