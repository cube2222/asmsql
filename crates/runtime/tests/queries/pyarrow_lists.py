"""Rewrites a Parquet file with lists in several ways, to test files from another writer: <input> <output directory>"""

import sys

import pyarrow as pa
import pyarrow.parquet as pq

source, directory = sys.argv[1:]
table = pq.read_table(source)


def required(type):
    """The same type, without any nulls in lists."""
    return pa.list_(pa.field("item", required(type.value_type), nullable=False)) if pa.types.is_list(type) else type


# Columns whose lists and values are never null are declared that way.
fields = [pa.field(f.name, required(f.type), nullable=False) if f.name.endswith("_never") else f for f in table.schema]
table = pa.Table.from_arrays([column.cast(f.type) for column, f in zip(table.columns, fields)], schema=pa.schema(fields))
large = pa.schema([pa.field(f.name, pa.large_list(f.type.value_field), f.nullable) if pa.types.is_list(f.type) else f for f in fields])

variants = {
    "default": dict(),
    "small_pages": dict(data_page_size=700, write_batch_size=50, dictionary_pagesize_limit=3000, row_group_size=7001),
    "small_pages_v2": dict(data_page_size=700, write_batch_size=50, data_page_version="2.0", row_group_size=1234),
    "plain": dict(use_dictionary=False, compression="none"),
    "older_names": dict(use_compliant_nested_type=False, compression="zstd"),
    "no_statistics": dict(row_group_size=501, write_statistics=False),
}
for name, options in variants.items():
    pq.write_table(table, f"{directory}/pyarrow_{name}.parquet", **{"compression": "snappy", **options})
pq.write_table(table.cast(large), f"{directory}/pyarrow_large_lists.parquet")
