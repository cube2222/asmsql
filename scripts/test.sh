#!/bin/bash
# Runs all tests, with the slow ones at the same time as the others, and prints what failed.
#
# To run only some of them, always use `--workspace` as well, such as `cargo test --workspace --test queries -- joins::`. With `-p`, cargo
# may choose other features for some packages, and then it compiles nearly everything again.
cd "$(dirname "$0")/.."
logs=$PWD/target/test-logs
rm -rf "$logs"; mkdir -p "$logs"
# Each line is the folder of a crate, the name of a test program, and its path. The arguments are for cargo.
programs() {
  cargo test --workspace --no-run --quiet --message-format=json-render-diagnostics "$@" | python3 -c '
import json, os, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("executable") and message["profile"]["test"]:
        print(os.path.dirname(message["manifest_path"]), message["target"]["name"], message["executable"])
'
}
# Broken files are read without debug assertions and checks for overflow, because these would hide the worst mistakes.
broken=$(programs --release --test broken)
programs=$(programs | grep -v " broken ")
[ -n "$programs" ] && [ -n "$broken" ] || exit 1
run() {
  log=$logs/$1.txt; shift
  while read -r folder name program; do
    (cd "$folder" && "$program" "$@") >> "$log" 2>&1 || touch "$logs/failed"
  done
}
grep " queries " <<< "$programs" | run queries --skip by_hand:: &
grep "/runtime runtime " <<< "$programs" | run lib &
(grep -v " queries \|/runtime runtime " <<< "$programs"; echo "$broken") | run small &
wait
# Together with DuckDB, these take almost 5 GB, so they run alone.
grep " queries " <<< "$programs" | run by_hand by_hand::
grep -h "^test result: " "$logs"/*.txt | grep -v " 0 passed"
[ ! -e "$logs/failed" ] && exit
grep -h -A12 "^---- " "$logs"/*.txt | cut -c1-900
echo "The whole output is in $logs."
exit 1
