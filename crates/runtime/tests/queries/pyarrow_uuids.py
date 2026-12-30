"""Writes Parquet files with UUIDs in several ways: <output directory>. The values are the same every time."""

import random
import sys
import uuid
from itertools import accumulate

import pyarrow as pa
import pyarrow.parquet as pq

ROWS = 20_000
random.seed(7)
of_row = [uuid.UUID(int=random.getrandbits(128)).bytes for _ in range(ROWS)]
few = [None] + of_row[:6]


def uuids(values):
    return pa.array(values, type=pa.uuid())


lists = [[of_row[i - j] for j in range(i % 4)] for i in range(ROWS)]
table = pa.table(
    {
        "id": pa.array(range(ROWS)),
        "u": uuids([value if i % 11 else None for i, value in enumerate(of_row)]),
        "sorted": uuids(sorted(of_row)),
        "few": uuids([random.choice(few) for _ in range(ROWS)]),
        "s": pa.StructArray.from_arrays([uuids(of_row[::-1])], names=["u"]),
        "l": pa.ListArray.from_arrays(
            pa.array(accumulate((len(values) for values in lists), initial=0), type=pa.int32()),
            uuids([value for values in lists for value in values]),
        ),
    }
)
columns = ["u", "sorted", "few"]
variants = {
    "default": dict(),
    "index": dict(write_page_index=True, data_page_size=2000, write_batch_size=100, row_group_size=7000, bloom_filter_options={"u": True}, use_dictionary=["few"]),
    "split": dict(use_dictionary=False, column_encoding={name: "BYTE_STREAM_SPLIT" for name in columns}, data_page_size=900, write_batch_size=77),
    "delta": dict(use_dictionary=False, column_encoding={name: "DELTA_BYTE_ARRAY" for name in columns}, data_page_version="2.0", row_group_size=3000),
    "nothing_known": dict(use_dictionary=False, write_statistics=False, compression="none"),
}
for name, options in variants.items():
    pq.write_table(table, f"{sys.argv[1]}/{name}.parquet", **options)
