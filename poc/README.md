# Hand-written prototype

Hand-written Rust and NEON versions of a few queries, and a Snappy decompressor, to estimate how fast generated code could be before we build a compiler. Results are in the [prototype results](../docs/research/20261223-prototype-results.md).

It only covers what these queries need: no nulls, no overflow checks, Snappy or uncompressed Parquet, and delta widths up to 25 bits. Anything else panics.

`src/loops.rs` is a separate experiment. It describes pipelines as lists of loops and runs them in a slow interpreter, to check that awkward queries fit the [planned design](../docs/research/20261223-compiling-queries.md#lists-of-loops). To see the lists:

```sh
cargo test --release --test loops -- --nocapture --test-threads 1
```

## Setup

Needs `duckdb` in the `PATH`, and Google's Snappy from Homebrew (`brew install snappy`) as a baseline. Data goes to `local/data`, which isn't checked in.

```sh
# From the repo root
./poc/gen_data.sh local/data 20000000

mkdir -p local/data/hits
for i in 0 10 20 30 40 50 60 70 80 90; do
  curl -o local/data/hits/hits_$i.parquet https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_$i.parquet
done
duckdb local/data/hits.db -c "CREATE TABLE hits AS SELECT URL, SearchPhrase FROM read_parquet('local/data/hits/*.parquet', binary_as_string = true)"
```

The Snappy benchmarks also use TPC-H data, written by DuckDB and by PyArrow:

```sh
mkdir -p local/data/tpch
duckdb -c "INSTALL tpch; LOAD tpch; CALL dbgen(sf = 1);
  COPY lineitem TO 'local/data/tpch/lineitem_duckdb.parquet' (FORMAT parquet, COMPRESSION snappy);
  COPY orders TO 'local/data/tpch/orders_duckdb.parquet' (FORMAT parquet, COMPRESSION snappy)"
uv run --no-project --with pyarrow python poc/pyarrow_tpch.py local/data/tpch
```

The benchmarks also compare with DataFusion. This builds its CLI for the local CPU, which takes a few minutes:

```sh
RUSTFLAGS="-C target-cpu=native" cargo install --locked --root local/tools datafusion-cli
```

The engine's own benchmarks also need DuckDB compiled for the local CPU, because the official version has to run on every ARM64 CPU. `scripts/duckdb.sh` builds it into `local/tools/bin`. The tests and the prototype use the one in the `PATH`.

## Running

```sh
cd poc
cargo test --release               # compares every variant with DuckDB
cargo run --release -- compare     # against DuckDB and DataFusion, takes about 100 seconds
cargo run --release -- filter      # our variants only. Also: filter-kernels, decompress, snappy, group, probe, strings
```

Run one benchmark at a time on an otherwise idle machine. Laptops without a fan slow down under sustained load, so `compare` pauses between measurements and repeats a control query at the end. If its two times differ much, let the machine cool down and run it again.
