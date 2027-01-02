#!/bin/bash
# An entry for ClickBench, with the same scripts as all others there. `scripts/clickbench/run.sh` runs it.
export BENCH_DOWNLOAD_SCRIPT="download-hits-parquet-partitioned"
export BENCH_RESTARTABLE=no
# Each query is a process of its own, so there's no server for many queries at once.
export BENCH_CONCURRENT_DURATION="${BENCH_CONCURRENT_DURATION:-0}"
exec ../lib/benchmark-common.sh
