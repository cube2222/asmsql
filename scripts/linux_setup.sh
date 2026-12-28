#!/bin/bash
# Gets a fresh Ubuntu machine on ARM64 ready for tests and benchmarks: tools, data, DuckDB and
# DataFusion. Run it from the root of the repository. It skips what's there already.
set -euo pipefail

duckdb_version=2.0.1
datafusion_version=56.0.0

sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential clang lld llvm curl rsync linux-tools-common
mkdir -p ~/.local/bin local/tools local/data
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

# Takes a few minutes, so the data is made at the same time.
if [ ! -x local/tools/bin/datafusion-cli ]; then
  RUSTFLAGS="-C target-cpu=native" cargo install --quiet --locked --root local/tools --version "$datafusion_version" datafusion-cli &
fi

# The official DuckDB is for tests, and this one for benchmarks. It takes several minutes and all cores.
[ -x local/tools/bin/duckdb ] || scripts/duckdb.sh

# Only for scripts/standard/run.py. It's the official one, because compiling it takes over an hour.
if [ ! -x local/tools/bin/clickhouse ]; then
  mkdir -p /tmp/clickhouse && (cd /tmp/clickhouse && curl -fsSL https://clickhouse.com/ | sh)
  install /tmp/clickhouse/clickhouse local/tools/bin/clickhouse
fi

[ "${DATA_FOR:-all}" = none ] || scripts/data.sh
wait
duckdb -no-agent --version
local/tools/bin/datafusion-cli --version
