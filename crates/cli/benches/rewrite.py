"""Rewrites a Parquet file with PyArrow's default settings: <input> <output>"""

import sys

import pyarrow.parquet as pq

pq.write_table(pq.read_table(sys.argv[1]), sys.argv[2])
