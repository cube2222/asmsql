#!/bin/bash
# Runs all tests, with the slow ones at the same time as the others, and prints what failed.
cd "$(dirname "$0")/.."
cargo test --workspace --no-run --quiet || exit 1
logs=target/test-logs
rm -rf $logs; mkdir -p $logs
run() { name=$1; shift; cargo test "$@" --no-fail-fast > $logs/$name.txt 2>&1 || touch $logs/failed; }
run small -p backend -p compiler -p cli & run lib -p runtime --lib & run queries -p runtime --test queries & wait
grep -h "^test result: " $logs/*.txt | grep -v " 0 passed"
[ ! -e $logs/failed ] && exit
grep -h -A12 "^---- " $logs/*.txt | cut -c1-900
echo "The whole output is in $logs."
exit 1
