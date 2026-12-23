#!/bin/sh
# Generates the integer dataset: ./gen_data.sh <out-dir> <rows>
# Same rows three ways: a DuckDB table, Parquet with plain values, Parquet with delta-packed values.
set -eu
dir=$1; rows=$2
mkdir -p "$dir"; rm -f "$dir/ints.db"
duckdb "$dir/ints.db" <<SQL
set threads=1; select setseed(0.42);
create table ints as select
  (random()*1000000)::int  as a,
  (random()*1000000)::int  as b,
  (random()*10000000)::bigint as v,
  (random()*2000000)::int  as k
from range($rows);
set threads=10; set preserve_insertion_order=true;
-- The same keys in four distributions: few groups, many, half of the rows in one group, all distinct.
create table keys as select k % 1000 as low, k as high, case when v % 2 = 0 then 7 else k end as hot,
  (rowid * 48271 % $rows)::int as uniq, v from ints;
copy ints to '$dir/ints_plain.parquet' (format parquet, compression snappy);
copy ints to '$dir/ints_delta.parquet' (format parquet, compression snappy, parquet_version v2);
copy keys to '$dir/keys.parquet' (format parquet, compression snappy);
SQL
