#!/bin/bash
# Runs ClickBench by its own rules, with its own scripts: `scripts/clickbench/run.sh <folder with hits_*.parquet> [<entry>...]`
#
# For each query, they empty the page cache, and then run it three times. The first one is the cold result, and the better one of the others is the hot one. Engines without a server get a new
# process for each run. All results are really printed. DuckDB and ClickHouse are the official programs, and DataFusion is compiled as ClickBench does it, but in the version that we compare with.
#
# Other entries than the usual four: `duckdb-parquet`, `datafusion`, `clickhouse-parquet` and `asmsql-parquet` for the single Parquet file, which has to be in the folder as `hits.parquet`, and
# `duckdb-vortex`, `datafusion-vortex`, `clickhouse-vortex` and `asmsql-vortex`, each also with `-partitioned`. For Vortex, each engine reads the files that it has written itself, as in ClickBench. We
# don't write any, so we read DuckDB's, and `duckdb-vortex` has to run first. These others only work on Linux.
#
# It works in ~/ClickBench, and leaves a log for each entry in ~/clickbench-results, which `report.py` reads.
#
# On a Mac, it asks for a password, because only `sudo purge` empties the page cache there. It needs Homebrew's `coreutils` and `wget`, and takes DuckDB and DataFusion from `local/tools/bin`.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd) data=$(realpath "$1")
shift
[ $# -gt 0 ] || set -- duckdb-parquet-partitioned datafusion-partitioned clickhouse-parquet-partitioned asmsql-partitioned
[ -d ~/ClickBench ] || git clone --depth 1 https://github.com/ClickHouse/ClickBench ~/ClickBench
[ "$(uname)" = Darwin ] || sed -i.bak 's/git checkout [0-9.]*$/git checkout 56.0.0/' ~/ClickBench/datafusion-partitioned/install
rsync -a "$here/asmsql-partitioned" ~/ClickBench/
# Our other entries only differ in the files that they read.
variant() {
  local to=~/ClickBench/$1 files=$2 download=$3
  rsync -a --delete --exclude '*.parquet' --exclude '*.vortex' "$here/asmsql-partitioned/" "$to/"
  sed -i.bak "s/hits_\*\.parquet/$files/" "$to/query" "$to/data-size"
  sed -i.bak "s/parquet-partitioned/$download/" "$to/benchmark.sh"
}
variant asmsql-parquet 'hits.parquet' parquet-single
variant asmsql-vortex 'hits.vortex' parquet-single
variant asmsql-vortex-partitioned 'hits_*.vortex' parquet-partitioned
sed -i.bak "s|/total\$/|END|" ~/ClickBench/asmsql-{parquet,vortex}/data-size
# As in DuckDB's entry, both columns already have their types in these files.
sed -i.bak 's/SELECT \* REPLACE (.*) FROM/SELECT * FROM/' ~/ClickBench/asmsql-vortex-partitioned/query
sed -i.bak 's/make_timestamp(EventTime \* 1000000)/EventTime/g' ~/ClickBench/asmsql-vortex-partitioned/queries.sql
for entry in asmsql-vortex asmsql-vortex-partitioned; do
  printf '#!/bin/bash\n# The files that DuckDB has written.\nset -e\nln -f ../%s/hits*.vortex .\nrm -f hits*.parquet\nsync\n' "${entry/asmsql/duckdb}" > ~/ClickBench/$entry/load
done
if [ "$(uname)" = Darwin ]; then
  # Their scripts are for Linux. So they get its tools under their usual names, and another way to empty the page cache.
  root=$(cd "$here/../.." && pwd) tools=~/ClickBench/mac-tools
  mkdir -p "$tools" ~/ClickBench/datafusion-partitioned/arrow-datafusion/target/release
  for tool in date du mktemp; do ln -sf "$(command -v g$tool)" "$tools/$tool"; done
  ln -sf "$root/local/tools/bin/duckdb" "$root/target/release/asmsql" "$tools/"
  ln -sf "$root/local/tools/bin/datafusion-cli" ~/ClickBench/datafusion-partitioned/arrow-datafusion/target/release/
  printf '#!/bin/bash\nexec "$@"\n' > "$tools/setsid"
  chmod +x "$tools/setsid"
  export PATH="$tools:$PATH"
  sed -i.bak 's|echo 3 . sudo tee /proc/sys/vm/drop_caches >/dev/null|sudo -n purge|' ~/ClickBench/lib/benchmark-common.sh
  # Only newer versions of bash know the time. It takes one more process here, so the time of a start has an error of a few ms.
  grep -q 'for macOS' ~/ClickBench/lib/benchmark-common.sh || sed -i.bak 's|^bench_now_us() {$|&\
    EPOCHREALTIME=$(date +%s.%6N) # for macOS|; s|mapfile -t \([a-z]*\) < <(\(.*\))$|\1=($(\2))|' ~/ClickBench/lib/benchmark-common.sh
  grep -q 'sudo -n purge' ~/ClickBench/lib/benchmark-common.sh && grep -q 'for macOS' ~/ClickBench/lib/benchmark-common.sh
  sudo -v
fi
mkdir -p ~/clickbench-results
for entry in "$@"; do
  cd ~/ClickBench/"$entry"
  # ClickHouse keeps its table from the last time.
  ./stop > /dev/null 2>&1 || true
  rm -rf server-data
  # So that nothing is downloaded or compiled again. `load` deletes the Parquet files of some entries, which are only links.
  case $entry in
  *-vortex*) ln -sfn ~/ClickBench/duckdb-vortex/duckdb-vortex ~/ClickBench/duckdb-vortex-partitioned/
    ln -sfn ~/ClickBench/datafusion-vortex/vortex-datafusion-cli ~/ClickBench/datafusion-vortex-partitioned/
    [ ! -f ~/ClickBench/clickhouse-vortex/clickhouse ] || ln -f ~/ClickBench/clickhouse-vortex/clickhouse ~/ClickBench/clickhouse-vortex-partitioned/ ;;
  datafusion) ln -sfn ~/ClickBench/datafusion-partitioned/arrow-datafusion . ;;
  clickhouse-parquet) ln -f ../clickhouse-parquet-partitioned/clickhouse . ;;
  esac
  if grep -q parquet-single benchmark.sh; then ln -f "$data"/hits.parquet .; else ln -f "$data"/hits_*.parquet .; fi
  BENCH_CONCURRENT_DURATION=0 ./benchmark.sh > ~/clickbench-results/"$entry.log" 2> ~/clickbench-results/"$entry.err" && echo "$entry finished" || echo "$entry FAILED"
done
