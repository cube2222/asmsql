#!/bin/bash
# Gets a fresh Ubuntu machine on ARM64 ready for tests and benchmarks: tools, data, DuckDB and
# DataFusion. Run it from the root of the repository. It skips what's there already.
set -euo pipefail

duckdb_version=2.0.1
datafusion_version=56.0.0

sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential clang lld llvm curl rsync linux-tools-common
mkdir -p ~/.local/bin local/tools local/data/hits local/data/tpch
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

command -v cargo || curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile default
command -v uv || curl -fsSL https://astral.sh/uv/install.sh | sh
if ! command -v duckdb; then
  url="https://github.com/duckdb/duckdb/releases/download/v$duckdb_version/duckdb-cli-linux-arm64.tar.gz"
  mkdir -p /tmp/duckdb && curl -fsSL "$url" | tar -xz -C /tmp/duckdb
  install "$(find /tmp/duckdb -type f -name duckdb)" ~/.local/bin/duckdb
fi

# Downloads files from S3, for the benchmark that compares with doing that first.
if [ ! -x local/tools/bin/s5cmd ]; then
  mkdir -p local/tools/bin
  curl -fsSL "https://github.com/peak/s5cmd/releases/download/v2.3.0/s5cmd_2.3.0_Linux-arm64.tar.gz" | tar -xz -C local/tools/bin s5cmd
fi

# Only for benchmarks on JSON and CSV. It sends usage data, unless OCTOSQL_NO_TELEMETRY=1 is set.
if [ ! -x local/tools/bin/octosql ]; then
  curl -fsSL "https://github.com/cube2222/octosql/releases/download/v0.13.0/octosql_0.13.0_linux_arm64.tar.gz" | tar -xz -C local/tools/bin octosql
fi

# Takes a few minutes, so the data is made at the same time.
if [ ! -x local/tools/bin/datafusion-cli ]; then
  RUSTFLAGS="-C target-cpu=native" cargo install --quiet --locked --root local/tools --version "$datafusion_version" datafusion-cli &
fi

# The official DuckDB is for tests, and this one for benchmarks. It takes several minutes and all cores.
[ -x local/tools/bin/duckdb ] || scripts/duckdb.sh

[ -f local/data/keys.parquet ] || ./poc/gen_data.sh local/data 20000000
for i in 0 10 20 30 40 50 60 70 80 90; do
  file=local/data/hits/hits_$i.parquet
  [ -f "$file" ] || { curl -fsS -o "$file.part" "https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_$i.parquet"; mv "$file.part" "$file"; }
done
if [ ! -f local/data/tpch/orders_pyarrow.parquet ]; then
  duckdb -no-agent -c "INSTALL tpch; LOAD tpch; CALL dbgen(sf = 1);
    COPY lineitem TO 'local/data/tpch/lineitem_duckdb.parquet' (FORMAT parquet, COMPRESSION snappy);
    COPY orders TO 'local/data/tpch/orders_duckdb.parquet' (FORMAT parquet, COMPRESSION snappy)"
  uv run --no-project --with pyarrow python poc/pyarrow_tpch.py local/data/tpch
fi
wait
duckdb -no-agent --version
local/tools/bin/datafusion-cli --version
