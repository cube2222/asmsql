#!/bin/bash
# Makes a copy of the repository for one agent: `scripts/add_workspace.sh parquet [revision]`. It has its own
# `target`, and shares the data and tools with the main one.
set -euo pipefail
cd "$(dirname "$0")/.."
path=local/workspaces/$1
mkdir -p local/workspaces
jj workspace add "$path" --name "$1" --revision "${2:-@-}"
mkdir "$path/local"
for shared in data tools aws octosql; do
  if [ -e "local/$shared" ]; then ln -s "$PWD/local/$shared" "$path/local/$shared"; fi
done
echo "$PWD/$path"
