#!/bin/bash
# Runs ClickBench by its own rules, with its own scripts: `scripts/clickbench/run.sh <folder with hits_*.parquet> [<entry>...]`
#
# For each query, they empty the page cache, and then run it three times. The first one is the cold result, and the better one of the others is the hot one. Engines without a server get a new
# process for each run. All results are really printed. DuckDB and ClickHouse are the official programs, and DataFusion is compiled as ClickBench does it, but in the version that we compare with.
#
# It works in ~/ClickBench, and leaves a log for each entry in ~/clickbench-results, which `report.py` reads.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd) data=$(realpath "$1")
shift
[ $# -gt 0 ] || set -- duckdb-parquet-partitioned datafusion-partitioned clickhouse-parquet-partitioned asmsql-partitioned
[ -d ~/ClickBench ] || git clone --depth 1 https://github.com/ClickHouse/ClickBench ~/ClickBench
sed -i 's/git checkout [0-9.]*$/git checkout 56.0.0/' ~/ClickBench/datafusion-partitioned/install
rsync -a "$here/asmsql-partitioned" ~/ClickBench/
mkdir -p ~/clickbench-results
for entry in "$@"; do
  cd ~/ClickBench/"$entry"
  # So that nothing is downloaded again.
  ln -f "$data"/hits_*.parquet .
  BENCH_CONCURRENT_DURATION=0 ./benchmark.sh > ~/clickbench-results/"$entry.log" 2> ~/clickbench-results/"$entry.err" && echo "$entry finished" || echo "$entry FAILED"
done
