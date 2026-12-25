"""Rewrites a Parquet file in several ways, to test files from another writer: <input> <output directory>"""

import sys

import pyarrow as pa
import pyarrow.parquet as pq

source, directory = sys.argv[1:]
table = pq.read_table(source)
# Columns that are never null are declared that way, so they have no definition levels.
fields = [f.with_nullable(not f.name.endswith("_never")) for f in table.schema]
table = pa.Table.from_arrays(table.columns, schema=pa.schema(fields))
delta = {
    f.name: "RLE" if pa.types.is_boolean(f.type) else "DELTA_BINARY_PACKED" if pa.types.is_integer(f.type) else "DELTA_LENGTH_BYTE_ARRAY" if pa.types.is_string(f.type) else "BYTE_STREAM_SPLIT"
    for f in table.schema
}
shared_starts = {f.name: "DELTA_BYTE_ARRAY" if pa.types.is_string(f.type) else delta[f.name] for f in table.schema}

variants = {
    "default": dict(),
    "small_pages": dict(data_page_size=700, write_batch_size=50, dictionary_pagesize_limit=3000, row_group_size=7001),
    "small_pages_v2": dict(data_page_size=700, write_batch_size=50, data_page_version="2.0", row_group_size=12345),
    "plain": dict(use_dictionary=False, compression="none"),
    "delta": dict(use_dictionary=False, column_encoding=delta, compression="none"),
    "delta_small_pages_v2": dict(
        use_dictionary=False, column_encoding=shared_starts, data_page_version="2.0", data_page_size=900, write_batch_size=77
    ),
    "tiny_row_groups": dict(row_group_size=501),
    "zstd": dict(compression="zstd"),
    "zstd_small_pages": dict(compression="zstd", compression_level=15, data_page_size=700, write_batch_size=50, row_group_size=7001),
    "zstd_delta_v2": dict(
        compression="zstd", compression_level=-5, use_dictionary=False, column_encoding=shared_starts, data_page_version="2.0", row_group_size=12345
    ),
    "no_statistics": dict(row_group_size=501, write_statistics=False),
}
for name, options in variants.items():
    pq.write_table(table, f"{directory}/pyarrow_{name}.parquet", **{"compression": "snappy", **options})
