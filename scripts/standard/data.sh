#!/bin/bash
# Makes the data for `run.py` in local/data/standard: `SCALE=100 HITS=100 scripts/standard/data.sh`. It skips what's there already.
#
# SCALE is the scale factor of TPC-H and TPC-DS, and HITS is how many of ClickBench's 100 files to download. The Join Order Benchmark only has one size, and comes from
# `scripts/data.sh`. With 100 for both, it needs about 250 GB of disk while it runs, and leaves about 80.
#
# Needs `duckdb` and `curl`.
set -euo pipefail
cd "$(dirname "$0")/../.."
scale=${SCALE:-1} files=${HITS:-10}
out=local/data/standard
mkdir -p "$out"

# The generators keep everything in a database first, which doesn't fit into memory. So that's a file, which is deleted again.
generate() {
  local name=$1 call=$2 folder=$out/$1-$scale
  [ -d "$folder" ] && return
  rm -rf "$folder.part" "$folder.db" "$folder.db.wal"
  duckdb -no-agent "$folder.db" -c "INSTALL $name; LOAD $name; CALL $call(sf = $scale)" > /dev/null
  duckdb -no-agent -readonly "$folder.db" -c "EXPORT DATABASE '$folder.part' (FORMAT parquet)" > /dev/null
  rm -f "$folder.db"
  mv "$folder.part" "$folder"
}

mkdir -p "$out/hits-$files"
seq 0 $((files - 1)) | while read -r i; do [ -f "$out/hits-$files/hits_$i.parquet" ] || echo "$i"; done | xargs -P 16 -I{} sh -c \
  "curl -fsS --retry 5 -o $out/hits-$files/hits_{}.part https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_{}.parquet && mv $out/hits-$files/hits_{}.part $out/hits-$files/hits_{}.parquet"
scripts/data.sh job
generate tpch dbgen
generate tpcds dsdgen
du -sh "$out"/* local/data/job
