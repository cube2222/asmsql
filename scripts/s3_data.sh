#!/bin/bash
# Fills a bucket with the files for `cargo bench -p cli --bench s3`: about 8 GB of public benchmark data and
# generated numbers. Run it from the root of the repository, with credentials that can write to it:
#
#   AWS_PROFILE=... scripts/s3_data.sh <bucket>
set -euo pipefail
bucket=s3://$1
data=local/data
small=$(mktemp -d)
trap 'rm -rf "$small"' EXIT

# Many small files: <directory> <number of files> <rows in each>
ints() {
  mkdir "$small/$1"
  for ((i = 0; i < $2; i++)); do
    echo "COPY (SELECT (hash(i, 3) % 1000000)::INTEGER AS a, (hash(i) % 1000000000)::BIGINT AS v,
      (hash(i, 1) % 100000)::INTEGER AS k, (i * 3 + hash(i, 2) % 3)::BIGINT AS s
      FROM range($((i * $3)), $(((i + 1) * $3))) t(i)) TO '$small/$1/part-$(printf %05d "$i").parquet' (FORMAT parquet);"
  done
}
clickbench() {
  mkdir "$small/hits-1k"
  for file in "$data"/hits/*.parquet; do
    echo "CREATE OR REPLACE TABLE hits AS SELECT * FROM '$file';"
    for ((i = 0; i < 100; i++)); do
      name="$(basename "$file" .parquet)_$(printf %02d "$i").parquet"
      echo "COPY (SELECT * FROM hits LIMIT 10000 OFFSET $((i * 10000))) TO '$small/hits-1k/$name' (FORMAT parquet);"
    done
  done
}
{ ints 10k-10kb 10000 500; ints 10k-100kb 10000 5000; ints 1k-1mb 1000 50000; clickbench; } | duckdb -no-agent -batch > /dev/null

copy() { aws s3 cp --only-show-errors "$@"; }
copy --recursive "$small" "$bucket/small/"
copy --recursive $data/hits "$bucket/hits/"
copy --recursive --exclude '*duckdb_v2*' $data/bench "$bucket/bench/"
copy $data/ints_plain.parquet "$bucket/ints/ints_plain.parquet"
for i in 0 1 2 3; do copy "$bucket/ints/ints_plain.parquet" "$bucket/large/ints_$i.parquet"; done
