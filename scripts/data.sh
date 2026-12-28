#!/bin/bash
# Makes all data for tests and benchmarks in local/data, about 17 GB: `scripts/data.sh`, or only some of it, such as `scripts/data.sh tpch hits`. It skips what's
# there already. The benchmarks write their synthetic columns themselves, into local/data/bench.
#
# Needs `duckdb`, `curl` and `uv`.
set -euo pipefail
cd "$(dirname "$0")/.."
data=${DATA:-local/data}
mkdir -p "$data"

# 20M rows of random integers, as a table of DuckDB, and in Parquet with plain and with delta-packed values. The keys have four distributions: few groups, many, half
# of the rows in one group, and all different.
ints() {
  [ -f "$data/keys.parquet" ] && return
  local rows=${ROWS:-20000000}
  rm -f "$data/ints.db"
  duckdb -no-agent "$data/ints.db" > /dev/null <<SQL
    SET threads = 1; SELECT setseed(0.42);
    CREATE TABLE ints AS SELECT (random() * 1000000)::INT AS a, (random() * 1000000)::INT AS b, (random() * 10000000)::BIGINT AS v, (random() * 2000000)::INT AS k FROM range($rows);
    SET threads = 10; SET preserve_insertion_order = true;
    CREATE TABLE keys AS SELECT k % 1000 AS low, k AS high, CASE WHEN v % 2 = 0 THEN 7 ELSE k END AS hot, (rowid * 48271 % $rows)::INT AS uniq, v FROM ints;
    COPY ints TO '$data/ints_plain.parquet' (COMPRESSION snappy);
    COPY ints TO '$data/ints_delta.parquet' (COMPRESSION snappy, PARQUET_VERSION v2);
    COPY keys TO '$data/keys.parquet' (COMPRESSION snappy);
SQL
}

# 10 of ClickBench's 100 files.
hits() {
  mkdir -p "$data/hits"
  for i in 0 10 20 30 40 50 60 70 80 90; do
    download "https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_$i.parquet" "$data/hits/hits_$i.parquet"
  done
}

# All tables of TPC-H. Two of them come from PyArrow as well, to test files from another writer, and one as CSV.
tpch() {
  local tables="customer lineitem nation orders part partsupp region supplier"
  if [ ! -f "$data/tpch/orders_pyarrow.parquet" ] || [ ! -f "$data/csv/lineitem.csv" ]; then
    mkdir -p "$data/tpch/tables" "$data/csv"
    duckdb -no-agent -c "INSTALL tpch; LOAD tpch; CALL dbgen(sf = ${SCALE:-1});
      $(for table in $tables; do echo "COPY $table TO '$data/tpch/tables/$table.parquet';"; done)
      COPY lineitem TO '$data/tpch/lineitem_duckdb.parquet'; COPY orders TO '$data/tpch/orders_duckdb.parquet'; COPY lineitem TO '$data/csv/lineitem.csv'"
    uv run --no-project --with pyarrow python - "$data/tpch" <<'PYTHON'
import sys
import pyarrow.parquet as pq

for table in ["lineitem", "orders"]:
    pq.write_table(pq.read_table(f"{sys.argv[1]}/{table}_duckdb.parquet"), f"{sys.argv[1]}/{table}_pyarrow.parquet", compression="snappy")
PYTHON
  fi
}

tpcds() {
  [ -f "$data/tpcds/export/load.sql" ] && return
  mkdir -p "$data/tpcds"
  duckdb -no-agent -c "INSTALL tpcds; LOAD tpcds; CALL dsdgen(sf = ${SCALE:-1}); EXPORT DATABASE '$data/tpcds/export' (FORMAT parquet)"
}

# The Join Order Benchmark: the films of IMDb, and 113 queries.
job() {
  [ -f "$data/job/title.parquet" ] && return
  mkdir -p "$data/job/queries" "$data/job/csv"
  curl -fsSL https://github.com/gregrahn/join-order-benchmark/archive/refs/heads/master.tar.gz | tar -xz -C "$data/job/queries" --strip-components 1
  download https://event.cwi.nl/da/job/imdb.tgz "$data/job/imdb.tgz"
  tar -xzf "$data/job/imdb.tgz" -C "$data/job/csv" --wildcards '*.csv'
  # The files have no names of columns, so these come from the schema. Without the keys, it takes less memory.
  {
    sed 's/ PRIMARY KEY//' "$data/job/queries/schema.sql"
    for file in "$data"/job/csv/*.csv; do echo "COPY $(basename "$file" .csv) FROM '$file' (HEADER false, QUOTE '\"', ESCAPE '\\');"; done
    for file in "$data"/job/csv/*.csv; do echo "COPY $(basename "$file" .csv) TO '$data/job/$(basename "$file" .csv).parquet';"; done
  } | duckdb -no-agent -bail "$data/job/all.db"
  rm -r "$data/job/csv" "$data/job/all.db"
}

# The first 1 GB of Amazon's book reviews from 2014. The download ends early, which is an error for `curl` and `gunzip`.
reviews() {
  local file=$data/reviews/books.json lines=852170
  [ -f "$file" ] && return
  mkdir -p "$data/reviews"
  { curl -fsSL https://snap.stanford.edu/data/amazon/productGraph/categoryFiles/reviews_Books_5.json.gz | gunzip | head -n $lines > "$file.part"; } 2> /dev/null || true
  [ "$(wc -l < "$file.part")" -eq $lines ] || { echo "the reviews couldn't be downloaded" >&2; return 1; }
  mv "$file.part" "$file"
}

# Nobody sees half of a file if this is stopped.
download() { [ -f "$2" ] || { curl -fsSL -o "$2.part" "$1"; mv "$2.part" "$2"; }; }

for name in ${@:-ints hits tpch tpcds job reviews}; do "$name"; done
