"""Rewrites the TPC-H files with PyArrow, to test files from another writer: pyarrow_tpch.py <dir>"""

import sys

import pyarrow.parquet as pq

for table in ["lineitem", "orders"]:
    rows = pq.read_table(f"{sys.argv[1]}/{table}_duckdb.parquet")
    pq.write_table(rows, f"{sys.argv[1]}/{table}_pyarrow.parquet", compression="snappy")
